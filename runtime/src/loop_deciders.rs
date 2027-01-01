//! The agent loop's rules, one pure decider each; the loop performs the effect a
//! decider names: #3136.

use super::*;

/// Every counter and flag the loop carries between calls; clocks, detectors and the
/// message thread are not here.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct LoopState {
    /// Logical turns started. A checkpoint continuation is the same turn and
    /// does not move it (#1221).
    pub(super) turns: u32,
    pub(super) total_completion_tokens: u32,
    /// Compactions that actually INSTALLED (#2792 merge-gate).
    pub(super) compactions: u32,
    /// The endpoint's prompt-token count for the last request that reported one.
    pub(super) latest_prompt_tokens: u32,
    // The endpoint's count paired with the characters it counted: #2792.
    pub(super) prompt_anchor: Option<PromptAnchor>,
    // When the endpoint's count sticks, a local estimate gates compaction: #854.
    pub(super) prev_prompt_tokens: Option<u32>,
    pub(super) frozen_prompt_turns: u32,
    // Intra-turn stall recoveries spent; an exhausted budget escalates: #414.
    pub(super) stall_recoveries_used: u32,
    // How many of them a silent stream took: #3999.
    pub(super) silent_stalls: u32,
    // Turns in a row that ran no valid call; deliberately not seeded on resume: #2169.
    pub(super) consecutive_malformed_turns: u32,
    // The turn that streak began on.
    pub(super) malformed_from: u32,
    // The turn the compactions that changed nothing began after: #3013.
    pub(super) rereads_from: u32,
    // The last turn with a reply the server broke off: #3999.
    pub(super) broken_reply_turn: Option<u32>,
    pub(super) checkpoints_used: u32,
    // Reset only when a fresh turn begins; counts generation-bound continuations: #2171.
    pub(super) generation_continuations_this_turn: u32,
    // Silent streams this turn continued after: #3999.
    pub(super) silent_cuts_this_turn: u32,
    // Compared with the context window, which every resent prefill must fit: #3074.
    pub(super) turn_completion_tokens: u32,
    // Set after a hand-back, so the resumed call is not a new turn: #1221, #2114.
    pub(super) resuming_after_checkpoint: bool,
    // Dispatch-scoped, not in `TurnAccum`, which a one-call turn never reaches: #2164.
    // Why resume seeding is conservative, not exact: #3894.
    pub(super) dispatch_has_reasoned: bool,
    // One-shot: records once why the reasoning bound stopped applying: #2164.
    pub(super) no_reasoning_region_logged: bool,
    /// (#466) Edge-trigger flag so the soft inactivity warning fires once per
    /// stuck window, not on every loop iteration.
    pub(super) soft_warning_fired: bool,
    /// (#465) The test-cadence drift detector's state: the most recently
    /// edited path and the same-file repetition counter.
    pub(super) last_edited_path: Option<String>,
    pub(super) consecutive_same_file_edits: u32,
}

impl LoopState {
    /// The counters a resume restores (#2114); detector state is never restored.
    pub(super) fn seeded(seed: Option<&checkpoint::RunCheckpoint>) -> Self {
        let hand_back = seed.and_then(|c| c.pending_hand_back.as_ref());
        Self {
            turns: seed.map(|c| c.turns).unwrap_or(0),
            total_completion_tokens: seed.map(|c| c.total_completion_tokens).unwrap_or(0),
            compactions: seed.map(|c| c.compactions).unwrap_or(0),
            resuming_after_checkpoint: hand_back.is_some(),
            dispatch_has_reasoned: hand_back.map(|hb| hb.is_reasoning).unwrap_or(false),
            ..Self::default()
        }
    }

    /// Returns whether it opened a new logical turn; a continuation consumes the latch: #1221.
    pub(super) fn begin_call(&mut self) -> bool {
        if self.resuming_after_checkpoint {
            self.resuming_after_checkpoint = false;
            return false;
        }
        self.turns += 1;
        self.generation_continuations_this_turn = 0;
        self.silent_cuts_this_turn = 0;
        self.turn_completion_tokens = 0;
        true
    }

    /// The model's reason, unless the server broke off a reply since `turn`: #3999.
    pub(super) fn blame_since(&self, turn: u32, models: EscalationReason) -> EscalationReason {
        stall_reason(u32::from(self.broken_reply_turn.is_some_and(|t| t >= turn)), models)
    }

    pub(super) fn count_malformed(&mut self, consecutive: u32) {
        if consecutive <= 1 {
            self.malformed_from = self.turns;
        }
        self.consecutive_malformed_turns = consecutive;
    }

    /// A silent stream is the server's, so it is counted apart from the budget it spends: #3999.
    pub(super) fn count_silence(&mut self, cut: CutSource, stalls: u32) {
        if cut == CutSource::RuntimeAbort(crate::stream_gate::AbortReason::Silent) {
            self.silent_stalls = self.silent_stalls.saturating_add(stalls);
            self.silent_cuts_this_turn = self.silent_cuts_this_turn.saturating_add(1);
        }
    }

    /// The endpoint's count, else the runtime's estimate of a cut call, else nothing.
    pub(super) fn fold_completion(&mut self, reported: Option<u32>, estimate: Option<u32>) {
        let spent = reported.or(estimate).unwrap_or(0);
        self.total_completion_tokens = self.total_completion_tokens.saturating_add(spent);
        self.turn_completion_tokens = self.turn_completion_tokens.saturating_add(spent);
    }

    /// (#854, #2792 round-4) Fold a prompt-token count the endpoint reported
    /// for a request that carried `request_chars` message characters.
    pub(super) fn fold_prompt_count(&mut self, prompt_tokens: u32, request_chars: usize) {
        self.frozen_prompt_turns =
            update_frozen_prompt_turns(self.prev_prompt_tokens, prompt_tokens, self.frozen_prompt_turns);
        self.prev_prompt_tokens = Some(prompt_tokens);
        self.latest_prompt_tokens = prompt_tokens;
        self.prompt_anchor = Some(PromptAnchor { chars: request_chars, tokens: prompt_tokens });
    }
}

/// The loop's knobs, each resolved once from its operator override or its
/// built-in default, so every use reads the same number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub(super) answer_max_tokens: u32,
    pub(super) reasoning_interval: u32,
    pub(super) generation_interval: u32,
    pub(super) stall_recovery_budget: u32,
    /// (#2171) How many generation-bound continuations one turn may spend;
    /// see `Limits::resolve` for why it is floored at 4.
    pub(super) max_generation_continuations: u32,
    pub(super) max_turns: Option<u32>,
    pub(super) max_cumulative_tokens: Option<u32>,
    pub(super) inactivity_budget_secs: u64,
    /// The post-clamp inter-turn rest (#2094).
    pub(super) turn_delay_ms: u64,
    pub(super) streaming: bool,
}

/// The operator's overrides, as `run_with_sleeper` receives them.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Knobs {
    pub(super) max_tokens_per_call: Option<u32>,
    pub(super) reasoning_checkpoint_interval: Option<u32>,
    pub(super) generation_checkpoint_interval: Option<u32>,
    pub(super) max_stall_recoveries: Option<u32>,
    pub(super) max_turns: Option<u32>,
    pub(super) max_cumulative_tokens: Option<u32>,
}

impl Limits {
    pub(super) fn resolve(k: Knobs, inactivity_budget_secs: u64, turn_delay_ms: u64, streaming: bool) -> Self {
        // The per-call cap is a checkpoint interval, not a ceiling, resolved once: #1221.
        let answer_max_tokens: u32 = k.max_tokens_per_call.unwrap_or(MAX_TOKENS_PER_CALL);
        // Applies only to a call without the reasoning bound, and only when tighter: #2171.
        let generation_interval: u32 =
            k.generation_checkpoint_interval.unwrap_or(GENERATION_CHECKPOINT_INTERVAL);
        // Why a generation-bound turn gets a continuation ceiling, floored at 4: #3894.
        let max_generation_continuations: u32 =
            (answer_max_tokens / generation_interval.max(1)).max(4);
        Self {
            answer_max_tokens,
            reasoning_interval: k.reasoning_checkpoint_interval.unwrap_or(REASONING_CHECKPOINT_INTERVAL),
            generation_interval,
            // Resolved once, so an override is consistent end to end: #2190.
            stall_recovery_budget: k.max_stall_recoveries.unwrap_or(MAX_STALL_RECOVERIES),
            max_generation_continuations,
            max_turns: k.max_turns,
            max_cumulative_tokens: k.max_cumulative_tokens,
            inactivity_budget_secs,
            turn_delay_ms,
            streaming,
        }
    }

    /// The per-call cap in bytes; `None` when it is `0`, no limit. Why: #3866.
    pub(super) fn one_call_bytes(&self) -> Option<usize> {
        let tokens = Some(self.answer_max_tokens as usize).filter(|&t| t > 0)?;
        Some(tokens.saturating_mul(crate::stream_gate::CHARS_PER_TOKEN))
    }
}


/// A jump past twice the budget with no soft warning is a suspected sleep/wake, not a
/// stall: #2114.
pub(super) fn reanchors_after_sleep(s: &LoopState, elapsed_secs: u64, budget_secs: u64) -> bool {
    s.turns > 0 && !s.soft_warning_fired && is_suspected_sleep_wake_jump(elapsed_secs, budget_secs)
}

/// (#466) Queue the soft inactivity warning, once per window.
pub(super) fn warns_of_inactivity(s: &LoopState, elapsed_secs: u64, budget_secs: u64) -> bool {
    !s.soft_warning_fired && elapsed_secs >= inactivity_soft_threshold_secs(budget_secs)
}


/// Where the soft warning would fire, ahead of the host's kill; never past the client's own
/// timeout: #474, #363.
pub(super) fn compactor_retry_limit(budget_secs: u64) -> std::time::Duration {
    let secs = inactivity_soft_threshold_secs(budget_secs).min(crate::lmstudio::REQUEST_READ_TIMEOUT_SECS);
    std::time::Duration::from_secs(secs)
}

/// An operator bound that ends the dispatch before the next call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BudgetStop {
    /// (#325, #457) `max_turns`, carrying the cap.
    MaxTurns(u32),
    /// (#423, #457) the cumulative completion-token cap.
    CumulativeTokens(u32),
}

/// Both caps are operator-opt-in; `None` never stops. The turn cap is
/// checked first.
pub(super) fn budget_stop(s: &LoopState, l: &Limits) -> Option<BudgetStop> {
    if let Some(cap) = l.max_turns.filter(|cap| s.turns >= *cap) {
        return Some(BudgetStop::MaxTurns(cap));
    }
    l.max_cumulative_tokens
        .filter(|cap| s.total_completion_tokens >= *cap)
        .map(BudgetStop::CumulativeTokens)
}

/// (#2094) The inter-turn rest: never before the first request, never inside
/// a checkpoint continuation (the same turn, not a boundary), never when off.
pub(super) fn rests_before_call(s: &LoopState, l: &Limits) -> bool {
    s.turns > 0 && !s.resuming_after_checkpoint && l.turn_delay_ms > 0
}

/// What the turn-boundary checkpoint writes (#2114 finding 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BoundaryCheckpoint {
    /// Before the first request there is nothing to resume.
    Skip,
    Write,
    /// Mid-continuation: the live accumulation rides along as the hand-back.
    WriteWithHandBack,
}

pub(super) fn boundary_checkpoint(s: &LoopState) -> BoundaryCheckpoint {
    match (s.turns, s.resuming_after_checkpoint) {
        (0, _) => BoundaryCheckpoint::Skip,
        (_, true) => BoundaryCheckpoint::WriteWithHandBack,
        (_, false) => BoundaryCheckpoint::Write,
    }
}

/// Honored at every turn boundary, never inside a continuation: #2114.
pub(super) fn honors_pace(s: &LoopState) -> bool {
    !s.resuming_after_checkpoint
}

/// The bound one request carries, decided before the request is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CallBound {
    /// The region's observation interval (#1221, #2171).
    pub(super) per_call_cap: u32,
    /// What the wire carries as `max_tokens` (#2836).
    pub(super) wire_max_tokens: u32,
    /// The call carried the reasoning check-in.
    pub(super) reasoning: bool,
    /// The call carried the generation check-in.
    pub(super) generation: bool,
}

impl CallBound {
    /// The bound that ACTUALLY ended this call, with its provenance.
    pub(super) fn cut_bound(&self, cut: CutSource) -> BoundRef {
        cut_bound(cut, self.reasoning, self.generation, self.per_call_cap, self.wire_max_tokens)
    }
}

/// Which bound a call carries: #1221, #2164, #2171, #2836.
pub(super) fn call_bound(in_answer_region: bool, dispatch_has_reasoned: bool, l: &Limits) -> CallBound {
    let reasoning = !in_answer_region && dispatch_has_reasoned;
    let generation = !reasoning && l.generation_interval < l.answer_max_tokens;
    let per_call_cap = match (reasoning, generation) {
        (true, _) => l.reasoning_interval,
        (false, true) => l.generation_interval,
        (false, false) => l.answer_max_tokens,
    };
    let wire_max_tokens = if l.streaming { l.answer_max_tokens } else { per_call_cap };
    CallBound { per_call_cap, wire_max_tokens, reasoning, generation }
}

/// (#1221, #2792 round-2) The sequence the NEXT request's records carry: a
/// fresh turn is `turns + 1`, a continuation is the turn it continues.
pub(super) fn request_seq(s: &LoopState) -> u32 {
    if s.resuming_after_checkpoint {
        s.turns
    } else {
        s.turns + 1
    }
}


/// A completed block, the separate field captured before its strip, or an inline block
/// this call opened and has not closed: #2164.
pub(super) fn call_reasoned(per_turn_reasoning: &str, separate_field: Option<&str>, content: Option<&str>) -> bool {
    if has_text(per_turn_reasoning) || separate_field.is_some_and(has_text) {
        return true;
    }
    content.is_some_and(opens_unclosed_thought)
}

fn has_text(s: &str) -> bool {
    !s.trim().is_empty()
}

/// An inline thought opened at the head of `content` and not closed, the
/// truncated-mid-first-call shape `extract_think_blocks` skips.
fn opens_unclosed_thought(content: &str) -> bool {
    let trimmed = content.trim_start();
    let opener = crate::budget_request::THINK_OPEN.trim();
    let closer = crate::budget_request::THINK_CLOSE.trim();
    trimmed.starts_with(opener) && trimmed.matches(opener).count() > trimmed.matches(closer).count()
}

/// (#2164) Real, dispatchable output: an answer or tool calls.
pub(super) fn has_dispatchable_output(m: &Message) -> bool {
    m.content.as_deref().is_some_and(has_text) || has_tool_calls(m)
}

pub(super) fn has_tool_calls(m: &Message) -> bool {
    m.tool_calls.as_ref().is_some_and(|t| !t.is_empty())
}

/// No text at all: absent, or only whitespace.
pub(super) fn has_no_text(m: &Message) -> bool {
    !m.content.as_deref().is_some_and(has_text)
}

/// (#1221) A wholly empty assistant message: no text and no calls.
pub(super) fn is_blank_assistant(m: &Message) -> bool {
    m.role == "assistant" && has_no_text(m) && !has_tool_calls(m)
}

/// (#2164) Record, once, that this model shows no reasoning region: it has
/// never reasoned, and this call produced real output without reasoning.
pub(super) fn reports_no_reasoning_region(s: &LoopState, per_turn_reasoning: &str, had_output: bool) -> bool {
    !s.no_reasoning_region_logged && !s.dispatch_has_reasoned && !has_text(per_turn_reasoning) && had_output
}

/// (#1959, #2171) A salvage tells the model to reduce its reasoning only when
/// the ANSWER budget ran out, never on a routine check-in.
pub(super) fn salvage_nudges(b: &CallBound) -> bool {
    !b.reasoning && !b.generation
}

/// What the just-landed message does to the turn's accumulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnEnd {
    /// (#1221) The turn is over: fold the accumulation into the message.
    Fold,
    /// (#1959) A salvage continues the turn: drop the prefill, keep the work.
    Supersede,
    /// A `length` finish is mid-turn; the length arm owns the prefill.
    Continue,
}

pub(super) fn turn_end(effective_finish: &str, salvaged: bool) -> TurnEnd {
    match (effective_finish != "length", salvaged) {
        (_, true) => TurnEnd::Supersede,
        (true, false) => TurnEnd::Fold,
        (false, false) => TurnEnd::Continue,
    }
}


/// (#2190, #2229) The stall-recovery budget is spent: both the empty
/// tool-calls arm and the length arm escalate instead of recovering again.
pub(super) fn stall_budget_exhausted(s: &LoopState, l: &Limits) -> bool {
    s.stall_recoveries_used >= l.stall_recovery_budget
}

/// The counters a tool-calls turn leaves behind, and whether it escalates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DispatchTally {
    pub(super) consecutive_malformed_turns: u32,
    pub(super) stall_recoveries_used: u32,
    /// (#2169) `MAX_CONSECUTIVE_MALFORMED_TURNS` turns ran nothing.
    pub(super) escalate: bool,
}

/// A turn that ran nothing counts toward the malformed bound; one that ran anything
/// resets it and, only on a new turn, pays the stall budget down: #2169, #2229.
pub(super) fn tally_dispatch(s: &LoopState, dispatched_any: bool, opened_a_new_turn: bool) -> DispatchTally {
    if !dispatched_any {
        let consecutive = s.consecutive_malformed_turns.saturating_add(1);
        return DispatchTally {
            consecutive_malformed_turns: consecutive,
            stall_recoveries_used: s.stall_recoveries_used,
            escalate: consecutive >= MAX_CONSECUTIVE_MALFORMED_TURNS,
        };
    }
    let stall = if opened_a_new_turn {
        s.stall_recoveries_used.saturating_sub(1)
    } else {
        s.stall_recoveries_used
    };
    DispatchTally { consecutive_malformed_turns: 0, stall_recoveries_used: stall, escalate: false }
}

/// The test-cadence drift detector's next state (#465).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Cadence {
    pub(super) last_edited_path: Option<String>,
    pub(super) consecutive_same_file_edits: u32,
    /// The path to name in the nudge, when this call crossed the threshold.
    pub(super) fired: Option<String>,
}

/// An edit or write steps the same-file counter; a bash call (verification)
/// clears it; any other tool leaves it alone.
pub(super) fn cadence_after_call(s: &LoopState, tool_name: &str, arguments: &str) -> Cadence {
    match tool_name {
        "edit" | "write" => {
            let path = extract_edit_target_path(arguments);
            let (last, count, fired) = cadence_drift_step(
                path.as_deref(),
                s.last_edited_path.clone(),
                s.consecutive_same_file_edits,
                TEST_CADENCE_DRIFT_THRESHOLD,
            );
            Cadence { last_edited_path: last, consecutive_same_file_edits: count, fired }
        }
        "bash" => Cadence { last_edited_path: None, consecutive_same_file_edits: 0, fired: None },
        _ => Cadence {
            last_edited_path: s.last_edited_path.clone(),
            consecutive_same_file_edits: s.consecutive_same_file_edits,
            fired: None,
        },
    }
}


/// (#854) The endpoint's count has just been frozen long enough to report.
pub(super) fn stale_count_crossed(s: &LoopState) -> bool {
    s.frozen_prompt_turns == STALE_PROMPT_TOKENS_TURNS
}

/// The turn the model has not answered is not the compactor's to shrink: #2805.
pub(super) fn compacted(messages: &[Message], tokens: u32) -> crate::unproductive_compactions::Compacted<'_> {
    let (answered, unanswered) = messages.split_at(compaction::unanswered_turn_start(messages));
    let (sys_chars, prompt_chars) = measure_request_context(answered);
    crate::unproductive_compactions::Compacted {
        tokens,
        answered_chars: sys_chars + prompt_chars,
        unanswered_calls: unanswered.first().and_then(|m| m.tool_calls.as_deref()).unwrap_or_default(),
    }
}

/// (#2805) Enough compactions in a row left the thread above its trigger.
pub(super) fn unproductive_compactions_escalate(consecutive: u32) -> bool {
    consecutive >= UNPRODUCTIVE_COMPACTION_TURNS
}

/// (#3013) Enough compactions in a row were followed by a re-read.
pub(super) fn reread_loop_escalates(consecutive: u32) -> bool {
    consecutive >= COMPACTION_REREAD_TURNS
}

/// (#377) The operator's `bail_after_compactions` bound has been reached.
pub(super) fn compaction_bound_reached(compactions: u32, bail_after: Option<u32>) -> bool {
    bail_after.is_some_and(|bail| compactions >= bail)
}


/// What a `length` finish leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LengthEffect {
    /// A cut BELOW our cap with partial output: the context overflowed, a
    /// configuration problem recovery cannot fix (hard error).
    Overflow,
    /// (#2229) The stall-recovery budget is spent.
    Escalate,
    /// (#1123/#1221) An empty completion: nothing to resume, so drop and nudge.
    RecoverStall,
    /// (#1221) Hand the turn back as a prefill and keep going.
    Checkpoint,
}

/// `cap_cliff`: our cap (or an unknown count) cut it. `produced_nothing`: no reasoning
/// and no content.
pub(super) fn length_effect(
    s: &LoopState,
    l: &Limits,
    useless_stall: bool,
    cap_cliff: bool,
    produced_nothing: bool,
) -> LengthEffect {
    if !useless_stall && !cap_cliff {
        LengthEffect::Overflow
    } else if stall_budget_exhausted(s, l) {
        LengthEffect::Escalate
    } else if produced_nothing {
        LengthEffect::RecoverStall
    } else {
        LengthEffect::Checkpoint
    }
}

/// Returns the new count and whether it exceeds the budget; stopping waits for the
/// degeneracy gate: #2171, #2633.
pub(super) fn draw_generation_budget(s: &LoopState, b: &CallBound, l: &Limits) -> (u32, bool) {
    if !b.generation {
        return (s.generation_continuations_this_turn, false);
    }
    let drawn = s.generation_continuations_this_turn.saturating_add(1);
    (drawn, drawn > l.max_generation_continuations)
}

/// The interval that sizes the degeneracy gate's tail: #2258, #2836.
pub(super) fn governing_interval(cut: CutSource, b: &CallBound) -> u32 {
    if matches!(cut, CutSource::RuntimeAbort(_)) || b.wire_max_tokens == b.per_call_cap {
        b.per_call_cap
    } else {
        b.wire_max_tokens
    }
}

/// What a checkpoint does once the gate has judged the slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Remedy {
    /// (#1221) A degenerate ANSWER with no thought left to close: hand off
    /// with everything banked attached.
    HandOff,
    /// (#2633, #3074) The turn ran out of continuations.
    StopAt(ContinuationLimit),
    /// (#1221) A degenerate THOUGHT: close it so the model answers.
    CloseThought,
    /// The thought is already closed; keep handing the answer back.
    ContinueClosed,
    /// The reasoning is not repeating; hand it back open.
    ContinueOpen,
}

/// The ordering is load-bearing (#2633): the repetition verdict outranks a
/// continuation limit, and both outrank the remedies that need another call.
pub(super) fn checkpoint_remedy(
    degenerate: bool,
    writing_thought: bool,
    limit: Option<ContinuationLimit>,
    think_closed: bool,
) -> Remedy {
    if degenerate && !writing_thought {
        return Remedy::HandOff;
    }
    if let Some(limit) = limit {
        return Remedy::StopAt(limit);
    }
    match (degenerate, think_closed) {
        (true, _) => Remedy::CloseThought,
        (false, true) => Remedy::ContinueClosed,
        (false, false) => Remedy::ContinueOpen,
    }
}

#[cfg(test)]
#[path = "loop_deciders_tests.rs"]
mod tests;
