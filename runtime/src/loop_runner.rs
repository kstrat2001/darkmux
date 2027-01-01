
use std::collections::HashSet;

use anyhow::{anyhow, Result};

use crate::bounds::{self, BoundKind, BoundRef};
use crate::checkpoint;
use crate::compaction;
use crate::cycle_detector::{CycleDetector, CycleSignal};
use crate::failure_rate::{FailureCascadeSignal, FailureRateDetector};
use crate::feedback::FeedbackInjector;
use crate::lmstudio::{ChatRequest, ChunkAccumulator, LmStudioClient, Message, ToolCall};
use crate::pace;
use crate::plain_text_tool_calls::promote_plain_text_tool_calls;
use crate::reasoning_loop::{ReasoningLoopDetector, ReasoningLoopSignal};
use crate::stream_gate::{AbortReason, CutSource, StreamGate, StreamOutcome};
use crate::tools::Tool;
#[cfg(not(test))]
use crate::tools::dispatch;
#[cfg(test)]
use observed_dispatch as dispatch;
use darkmux_trajectory::{FailedExec, MalformedReason};
use crate::trajectory::Trajectory;


/// Why 32,000, an absolute value enforced by the engine: #2836.
const MAX_TOKENS_PER_CALL: u32 = 32_000;

/// Why separate from MAX_TOKENS_PER_CALL, and small: #1221.
const REASONING_CHECKPOINT_INTERVAL: u32 = 1000;

/// Why non-reasoning calls get their own check-in: #2171.
const GENERATION_CHECKPOINT_INTERVAL: u32 = 4000;


/// Why 2: #414. Decays by one per new turn, so an exact 1:1 stall/work
/// alternation never escalates (a known, deferred gap): #2229.
const MAX_STALL_RECOVERIES: u32 = 2;

/// Why 3: #2169.
const MAX_CONSECUTIVE_MALFORMED_TURNS: u32 = 3;

/// Why: #854.
const STALE_PROMPT_TOKENS_TURNS: u32 = 3;

/// Why five: #2793.
const UNPRODUCTIVE_COMPACTION_TURNS: u32 = 5;

/// Why five: #3013.
const COMPACTION_REREAD_TURNS: u32 = 5;

/// Why same-file repetition, not edits since the last bash: #465.
const TEST_CADENCE_DRIFT_THRESHOLD: u32 = 3;

/// Why 512, far below the soft trim's 4,000: #2792.
const HARD_TRIM_MIN_BODY_BYTES: usize = 512;

fn update_frozen_prompt_turns(prev: Option<u32>, current: u32, frozen: u32) -> u32 {
    match prev {
        Some(p) if current == p => frozen.saturating_add(1),
        _ => 0,
    }
}

/// Why this wording: #2836.
const STALL_NUDGE_MESSAGE: &str = "[darkmux-runtime] Your previous response \
ended without a tool call and without a final answer. Please either invoke \
a tool to make progress, or provide a direct final answer.";

/// Why a typed terminal reason, not an `Err`: #325.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReason {
    Stop,
    MaxTurns,
    EscalationTriggered(EscalationReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationReason {
    CompactionLimitReached,
    CumulativeTokensExceeded,
    /// Why: #2805.
    CompactionUnproductive,
    /// Why: #3013.
    CompactionRereadLoop,
    /// `finish_reason=length` with no content and no tool calls: #414, #2190.
    IntraTurnStallExhausted,
    /// Why split from `IntraTurnStallExhausted`: #2190.
    EmptyToolCallsExhausted,
    /// Why bounded by a continuation count: #2171.
    GenerationCheckpointBudgetExhausted,
    /// Why bounded by the context window: #3074.
    TurnContinuationsExhausted,
    /// Why: #2169.
    MalformedToolCallsExhausted,
    /// Why: #3707.
    CycleUnbroken,
    /// A streak or budget that broken replies had a share in is not the model's to answer for: #3999.
    EndpointBrokeOff,
}

/// The model's reason, unless the server's broken replies had a share in it: #3999.
pub(crate) fn stall_reason(broken: u32, models: EscalationReason) -> EscalationReason {
    if broken > 0 { EscalationReason::EndpointBrokeOff } else { models }
}

pub fn escalation_reason_str(reason: EscalationReason) -> &'static str {
    ESCALATION_REASON_STRS.iter().find(|(r, _)| *r == reason).map_or(ESCALATION_UNLISTED, |(_, s)| s)
}

const ESCALATION_REASON_STRS: [(EscalationReason, &str); 11] = [
    (EscalationReason::CompactionLimitReached, "escalation_compaction_limit_reached"),
    (EscalationReason::CompactionUnproductive, "escalation_compaction_unproductive"),
    (EscalationReason::CompactionRereadLoop, "escalation_compaction_reread_loop"),
    (EscalationReason::CumulativeTokensExceeded, "escalation_cumulative_tokens_exceeded"),
    (EscalationReason::IntraTurnStallExhausted, "escalation_intra_turn_stall_exhausted"),
    (EscalationReason::EmptyToolCallsExhausted, "escalation_empty_tool_calls"),
    (EscalationReason::GenerationCheckpointBudgetExhausted, "escalation_generation_checkpoint_budget_exhausted"),
    (EscalationReason::TurnContinuationsExhausted, "escalation_turn_continuations_exhausted"),
    (EscalationReason::MalformedToolCallsExhausted, "escalation_malformed_tool_calls"),
    (EscalationReason::CycleUnbroken, "escalation_cycle_unbroken"),
    (EscalationReason::EndpointBrokeOff, "escalation_endpoint_broke_off"),
];

const ESCALATION_UNLISTED: &str = "escalation_unlisted";

/// Every brain call's. Recorded in the trajectory, so a change here shows there. Why: #3395.
const CALL_TEMPERATURE: f32 = 0.2;

/// What the loop will ask of every call, from the same `Limits` it runs on. Why: #3395.
pub fn request_settings(
    client: &LmStudioClient,
    max_tokens_per_call: Option<u32>,
    reasoning_checkpoint_interval: Option<u32>,
    generation_checkpoint_interval: Option<u32>,
    max_stall_recoveries: Option<u32>,
) -> darkmux_trajectory::RequestSettings {
    let knobs = loop_deciders::Knobs {
        max_tokens_per_call,
        reasoning_checkpoint_interval,
        generation_checkpoint_interval,
        max_stall_recoveries,
        ..Default::default()
    };
    let limits = loop_deciders::Limits::resolve(knobs, 0, 0, true);
    darkmux_trajectory::RequestSettings {
        max_tokens_per_call: limits.answer_max_tokens.into(),
        reasoning_checkpoint_interval: limits.reasoning_interval.into(),
        generation_checkpoint_interval: limits.generation_interval.into(),
        temperature: client.temperature_sent(CALL_TEMPERATURE),
        max_stall_recoveries: Some(limits.stall_recovery_budget.into()),
        assistant_prefill: client.cut_turn_handing().map(str::to_string),
    }
}

#[derive(Debug)]
pub struct LoopOutcome {
    pub terminal_reason: TerminalReason,
    pub messages: Vec<Message>,

    /// Why not the last assistant message: #1221.
    pub final_answer: Option<String>,
    /// The clamped value, not the configured one: #2094.
    pub turn_delay_effective_ms: u64,

    /// Why: #799.
    pub failed_to_run: Vec<FailedExec>,
}


pub trait TurnSleeper {
    fn sleep(&self, ms: u64);
}

pub struct RealSleeper;

impl TurnSleeper for RealSleeper {
    fn sleep(&self, ms: u64) {
        if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
}

/// Why clamp at half the timeout, and never against a zero budget: #2094.
fn resolve_turn_delay_ms(configured_ms: u64, budget_secs: u64) -> (u64, Option<String>) {
    let budget_ms = budget_secs.saturating_mul(1000);
    if budget_ms == 0 || configured_ms.saturating_mul(2) < budget_ms {
        return (configured_ms, None);
    }
    let clamped = budget_ms / 2;
    let warning = format!(
        "darkmux-runtime: ⚠ turn_delay_ms={configured_ms} is at or above half the inactivity \
         timeout ({budget_ms}ms) — clamping to {clamped}ms (half the timeout) so the \
         configured rest, plus the tailer's own polling overhead, can never approach the \
         watchdog's deadline. (#2094)"
    );
    (clamped, Some(warning))
}

fn saturating_u32(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn announce_cycle_unbroken(tool: &str, repeats: usize) {
    eprintln!(
        "darkmux-runtime: tool `{tool}` returned the same result on {repeats} turns in a row \
         with no other call in between, after the cycle warning was raised. \
         ESCALATING rather than repeating the loop. (#3707)"
    );
}

fn announce_reread_loop(repeats: u32) {
    eprintln!(
        "darkmux-runtime: {repeats} compactions in a row were followed by a turn that \
         re-read exactly what the turn before the compaction read. Each compaction \
         succeeds and each re-read refills the context, so the run cannot converge. \
         ESCALATING to the frontier rather than repeating the loop. (#3013)"
    );
}

fn completion_tokens_label(reported: Option<u32>, estimate: Option<u32>) -> String {
    match (reported, estimate) {
        (Some(n), _) => format!("{n} completion tokens"),
        (None, Some(n)) => format!("~{n} completion tokens (the runtime's estimate; the server reported none)"),
        (None, None) => "an unknown number of completion tokens (not reported by the server)".to_string(),
    }
}

fn extend_deadline_by_rest(deadline: std::time::Instant, rest_ms: u64) -> std::time::Instant {
    deadline + std::time::Duration::from_millis(rest_ms)
}

/// Why one function for both effects: #2094.
fn absorb_rest_into_soft_inactivity_clock(
    last_proof_of_work: std::time::Instant,
    rest_ms: u64,
) -> (std::time::Instant, bool) {
    (extend_deadline_by_rest(last_proof_of_work, rest_ms), false)
}

/// Staleness goes through `pause_is_expired` (future-stamp grace), never the
/// raw `PaceFile::is_expired`: #2774.
#[allow(clippy::too_many_arguments)]
fn apply_pace_duty_cycle_delay(
    pace_reader: &mut pace::PaceReader,
    out_dir: &std::path::Path,
    max_pause_ms: u64,
    inactivity_budget_secs: u64,
    sleeper: &dyn TurnSleeper,
    trajectory: &mut Trajectory,
    turns: u32,
    last_proof_of_work: &mut std::time::Instant,
    inactivity_soft_warning_fired_in_window: &mut bool,
) {
    let Some(pace) = pace_reader.read(out_dir) else { return };
    if pace.pause {
        return;
    }
    let Some(host_delay_ms) = pace.turn_delay_ms.filter(|&d| d > 0) else { return };
    if pace_reader.pause_is_expired(&pace, checkpoint::unix_ms(), max_pause_ms) {
        return;
    }
    let (delay_ms, warning) = resolve_turn_delay_ms(host_delay_ms, inactivity_budget_secs);
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    if delay_ms == 0 {
        return;
    }
    // Why recorded as the rest starts: #2877.
    trajectory.append_paced_rest(turns, delay_ms, "thermal-duty-cycle", pace.state.as_deref());
    sleeper.sleep(delay_ms);
    (*last_proof_of_work, *inactivity_soft_warning_fired_in_window) =
        absorb_rest_into_soft_inactivity_clock(*last_proof_of_work, delay_ms);
}

/// Why the resume pass calls it too: #2114. Why the prelude reads the pace
/// file again: #2774.
#[allow(clippy::too_many_arguments)]
fn honor_pace_pause(
    pace_reader: &mut pace::PaceReader,
    out_dir: &std::path::Path,
    max_pause_ms: u64,
    inactivity_budget_secs: u64,
    pace_expiry_warned: &mut bool,
    sleeper: &dyn TurnSleeper,
    trajectory: &mut Trajectory,
    turns: u32,
    last_proof_of_work: &mut std::time::Instant,
    inactivity_soft_warning_fired_in_window: &mut bool,
) {
    apply_pace_duty_cycle_delay(
        pace_reader,
        out_dir,
        max_pause_ms,
        inactivity_budget_secs,
        sleeper,
        trajectory,
        turns,
        last_proof_of_work,
        inactivity_soft_warning_fired_in_window,
    );

    const PACE_POLL_INCREMENT_MS: u64 = 2_000;
    while let Some(pace) = pace_reader.read(out_dir) {
        if !pace.pause {
            *pace_expiry_warned = false;
            break;
        }
        if pace_reader.pause_is_expired(&pace, checkpoint::unix_ms(), max_pause_ms) {
            if !*pace_expiry_warned {
                eprintln!(
                    "darkmux-runtime: ⚠ pace file at {} has been paused past \
                     max_pause_ms ({max_pause_ms}ms) — treating the pause as \
                     abandoned and continuing. (#2114)",
                    pace::pace_file_path(out_dir).display()
                );
                *pace_expiry_warned = true;
            }
            break;
        }
        let reason = pace.reason_or_default();
        trajectory.append_paced_rest(turns, PACE_POLL_INCREMENT_MS, &reason, pace.state.as_deref());
        sleeper.sleep(PACE_POLL_INCREMENT_MS);
        (*last_proof_of_work, *inactivity_soft_warning_fired_in_window) =
            absorb_rest_into_soft_inactivity_clock(*last_proof_of_work, PACE_POLL_INCREMENT_MS);
    }
}

/// Why 2x the full budget: #2114.
fn is_suspected_sleep_wake_jump(elapsed_secs: u64, inactivity_budget_secs: u64) -> bool {
    inactivity_budget_secs > 0 && elapsed_secs > inactivity_budget_secs.saturating_mul(2)
}

/// Why anchored to leading markup: #1221.
fn as_deliverable_text(s: &str) -> String {
    let t = s.trim_start();
    let leads_with_markup = t.starts_with(crate::budget_request::THINK_OPEN.trim());
    let unmatched_opener = t.matches(crate::budget_request::THINK_OPEN.trim()).count()
        > t.matches(crate::budget_request::THINK_CLOSE.trim()).count();
    if !leads_with_markup && !unmatched_opener {
        return s.to_string();
    }
    t.replace(crate::budget_request::THINK_OPEN, "")
        .replace(crate::budget_request::THINK_OPEN.trim_end(), "")
        .replace(crate::budget_request::THINK_CLOSE, "")
        .replace(crate::budget_request::THINK_CLOSE.trim(), "")
        .trim()
        .to_string()
}

/// Why one type owns the prefill and its regions: #1221, #3833.
#[derive(Clone, Default)]
struct TurnAccum {
    thought: String,
    answer: String,
    /// Stays closed once closed: #1221.
    think_closed: bool,
    is_reasoning: bool,
    carries_own_opener: bool,
    prefill_at: Option<usize>,
    superseded: bool,
    /// Why: #3833.
    continues_by_note: bool,
    /// Why one call's worth: #3866.
    note_tail_bytes: Option<usize>,
    /// Text banked as thought that nothing marked as thought: #3866, #3966.
    unmarked: String,
    rereads_in_a_row: u32,
    /// The endpoint's, so it outlives the turn: #3965.
    marks: Option<crate::cut_turn::ThinkMarks>,
    last_reply: ReplyShape,
    /// Where the answer holds a think block a reply reopened and has not closed: #3974.
    reopened_at: Option<usize>,
}

impl TurnAccum {
    /// Why this drops the previous turn's prefill: #1221.
    fn begin(&mut self, messages: &mut Vec<Message>) {
        self.abandon(messages);
    }

    /// Read before the reasoning field is stripped: #3965, #3966.
    fn hear_reply(&mut self, message: &Message) {
        let reasoning = message.reasoning_content.as_deref().unwrap_or("");
        let content = message.content.as_deref().unwrap_or("");
        self.learn_marks(reasoning, content);
        self.last_reply = match (reasoning.trim().is_empty(), content.trim().is_empty()) {
            (true, _) => ReplyShape::NoField,
            (false, true) => ReplyShape::OnlyReasoned,
            (false, false) => ReplyShape::ReasonedAndWrote,
        };
    }

    /// Why the first reply that shows it decides: #3965.
    fn learn_marks(&mut self, reasoning: &str, content: &str) {
        use crate::cut_turn::{closes_unopened_thought, leading_think, ThinkMarks};
        if self.marks.is_some() {
            return;
        }
        let nothing_opened = !self.is_reasoning && !self.think_closed;
        self.marks = if !reasoning.trim().is_empty() {
            Some(ThinkMarks::Field)
        } else if leading_think(content).is_some() {
            Some(ThinkMarks::Inline)
        } else if nothing_opened && closes_unopened_thought(&self.answer, content) {
            Some(ThinkMarks::Template)
        } else {
            None
        };
    }

    /// Why: #3833, #3866.
    fn absorb_reply(&mut self, reasoning: &str, content: &str) {
        self.absorb_ended(reasoning, content, ReplyEnd::Cut);
    }

    fn absorb_ended(&mut self, reasoning: &str, content: &str, end: ReplyEnd) {
        self.learn_marks(reasoning, content);
        let stitched = self.stitch(reasoning, content, end);
        if stitched.closes_thought {
            self.close_thought();
            self.bank_closing(&stitched.reasoning, &stitched.content);
            return;
        }
        if self.requotes_unmarked(content) {
            let new = self.unmarked_answer_text(content).to_string();
            self.unmarked.push_str(&new);
        }
        self.absorb(&stitched.reasoning, &stitched.content);
        if self.think_closed {
            self.unmarked.clear();
        }
    }

    /// Empty when the thought already held all of it: #3960.
    fn unmarked_answer_text<'a>(&self, content: &'a str) -> &'a str {
        let new = crate::cut_turn::trim_overlap(&self.thought, content);
        let said = new.trim();
        let too_short_to_tell = said.chars().count() < crate::cut_turn::MIN_OVERLAP_CHARS;
        match (self.unmarked.is_empty(), too_short_to_tell) {
            (true, true) => "",
            (_, false) if self.already_thought(said, new.len() < content.len()) => "",
            (true, false) => content,
            (false, _) => new,
        }
    }

    /// Why only past a trimmed seam: #3859, #3960.
    fn already_thought(&self, said: &str, past_a_seam: bool) -> bool {
        self.thought.contains(said) || (past_a_seam && crate::cut_turn::repeats_whole(self.bare_thought(), said))
    }

    fn requotes_unmarked(&self, content: &str) -> bool {
        self.replies_to_a_note()
            && crate::cut_turn::leading_think(content).is_none()
            && self.requotes_inline_thought(content)
    }

    fn bank_closing(&mut self, reasoning: &str, answer: &str) {
        self.is_reasoning = true;
        self.think_closed = true;
        self.thought.push_str(reasoning);
        self.answer.push_str(answer);
    }

    fn replies_to_a_note(&self) -> bool {
        self.continues_by_note && self.prefill_at.is_some()
    }

    fn stitch(&self, reasoning: &str, content: &str, end: ReplyEnd) -> Stitched {
        if !self.replies_to_a_note() {
            return Stitched {
                reasoning: reasoning.to_string(),
                content: content.to_string(),
                ..Stitched::default()
            };
        }
        let opened = self.leading_thought(content);
        let (inline, closed, rest) = opened.map_or(("", false, content), |t| (t.reasoning, t.closed, t.rest));
        let joined = crate::cut_turn::join_reasoning(reasoning, inline);
        let new_reasoning = crate::cut_turn::trim_overlap(&self.thought, &joined);
        let new_content = self.new_content(rest, end);
        Stitched {
            repeated: new_reasoning.len() < joined.len() || new_content.len() < rest.len(),
            closes_thought: closed || self.starts_answer(reasoning, rest),
            reasoning: new_reasoning.to_string(),
            content: new_content.to_string(),
        }
    }

    /// The thought a restarted reply opens with, unless its think block is the answer's own text: #3974.
    fn leading_thought<'a>(&self, content: &'a str) -> Option<crate::cut_turn::LeadingThink<'a>> {
        use crate::cut_turn::{in_code_block, leading_think, leading_unopened_thought, ThinkMarks};
        match self.marks {
            Some(ThinkMarks::Template) if self.think_closed => {
                leading_unopened_thought(content).or_else(|| leading_think(content))
            }
            Some(ThinkMarks::Field) if self.last_reply == ReplyShape::NoField && in_code_block(&self.answer) => None,
            _ => leading_think(content),
        }
    }

    /// Why only a cut reply can be all re-quote: the next note shows what was dropped: #3857.
    fn new_content<'a>(&self, rest: &'a str, end: ReplyEnd) -> &'a str {
        if self.requotes_inline_thought(rest) {
            return crate::cut_turn::trim_overlap(&self.thought, rest);
        }
        let new = crate::cut_turn::trim_overlap(&self.answer, rest);
        let nothing_trimmed = new.len() == rest.len();
        if end == ReplyEnd::Cut && nothing_trimmed && crate::cut_turn::requotes_earlier(&self.answer, rest) {
            return "";
        }
        new
    }

    /// Why text outside a think block is the answer once the turn marked its thought: #3866.
    fn starts_answer(&self, reasoning: &str, rest: &str) -> bool {
        let marked = !reasoning.trim().is_empty() || (self.writing_thought() && !self.goes_on_inline(rest));
        marked && !rest.trim().is_empty()
    }

    /// Why an inline thought can go on with no new opener: #3833.
    fn goes_on_inline(&self, rest: &str) -> bool {
        self.requotes_inline_thought(rest)
            || (self.carries_own_opener && self.closing_mark(rest).is_some())
    }

    fn requotes_inline_thought(&self, rest: &str) -> bool {
        self.writing_thought()
            && self.carries_own_opener
            && crate::cut_turn::requotes_tail(&self.thought, rest)
    }

    fn slice_kind(&self, reasoning: &str, content: &str, has_calls: bool) -> SliceKind {
        if self.adds_nothing(reasoning, content) {
            SliceKind::Nothing
        } else if !has_calls && self.only_rereads_the_note(reasoning, content) {
            SliceKind::Reread
        } else {
            SliceKind::Progress
        }
    }

    /// Why: #3866.
    fn only_rereads_the_note(&self, reasoning: &str, content: &str) -> bool {
        if !self.replies_to_a_note() {
            return false;
        }
        let mut after = self.clone();
        after.absorb_reply(reasoning, content);
        after.answer.trim() == self.answer.trim()
            && crate::cut_turn::mostly_repeats(self.handed_thought(), &format!("{reasoning} {content}"))
    }

    /// Why the operator's stall budget is also how many rereads close a thought: #3866.
    fn stalls(&self, slice: SliceKind, stall_recovery_budget: u32) -> bool {
        match slice {
            SliceKind::Nothing => true,
            SliceKind::Reread => self.rereads_in_a_row.saturating_add(1) >= stall_recovery_budget,
            SliceKind::Progress => false,
        }
    }

    fn count(&mut self, slice: SliceKind) {
        match slice {
            SliceKind::Nothing => {}
            SliceKind::Reread => self.rereads_in_a_row = self.rereads_in_a_row.saturating_add(1),
            SliceKind::Progress => self.rereads_in_a_row = 0,
        }
    }

    /// Why a repeat of the banked tail also adds nothing: #3833.
    fn adds_nothing(&self, reasoning: &str, content: &str) -> bool {
        let s = self.stitch(reasoning, content, ReplyEnd::Cut);
        let left = s.reasoning.trim().chars().count() + s.content.trim().chars().count();
        left == 0 || (s.repeated && left < crate::cut_turn::MIN_OVERLAP_CHARS)
    }

    /// The only place the regions grow: #3894.
    fn absorb(&mut self, reasoning: &str, content: &str) {
        if self.think_closed {
            self.absorb_after_close(reasoning, content);
        } else if let Some(opened) = crate::cut_turn::leading_think(content) {
            self.absorb_opened(reasoning, content, opened);
        } else if !reasoning.trim().is_empty() {
            self.is_reasoning = true;
            self.thought.push_str(reasoning);
            if !content.is_empty() {
                self.close_as_answered();
                self.answer.push_str(content);
            }
        } else {
            self.absorb_unmarked(content);
        }
    }

    /// Why reasoning after the close stays in the thought: #1221, #3965.
    fn absorb_after_close(&mut self, reasoning: &str, content: &str) {
        let from = self.reopened_at.take().unwrap_or(self.answer.len());
        let text = format!("{}{content}", &self.answer[from..]);
        let written = &self.answer[..from];
        let reopened = crate::cut_turn::reopened_think(written, &text).filter(|_| !self.continues_by_note);
        let Some(block) = reopened else {
            self.reopened_at = crate::cut_turn::reopens_think(written, &text).then_some(from);
            self.thought.push_str(reasoning);
            self.answer.push_str(content);
            return;
        };
        self.answer.truncate(from);
        self.bank_closing(&crate::cut_turn::join_reasoning(reasoning, block.reasoning), block.rest);
    }

    fn absorb_opened(&mut self, reasoning: &str, content: &str, opened: crate::cut_turn::LeadingThink<'_>) {
        let joined = crate::cut_turn::join_reasoning(reasoning, opened.reasoning);
        if opened.closed {
            self.bank_closing(&joined, opened.rest);
            return;
        }
        self.is_reasoning = true;
        if joined != opened.reasoning {
            self.thought.push_str(&joined);
            return;
        }
        // Only the first slice decides the opener: #1221.
        self.carries_own_opener |= self.thought.is_empty();
        self.thought.push_str(content);
    }

    /// Why a bare close ends a thought whose opener the template or the prefill wrote: #1221.
    fn absorb_unmarked(&mut self, content: &str) {
        if let Some(at) = self.end_of_thought(content) {
            // Why the earlier slices were thought too: the template opened it before them, #3974.
            if self.marks == Some(crate::cut_turn::ThinkMarks::Template) {
                self.thought.push_str(&std::mem::take(&mut self.answer));
            }
            self.bank_closing(&content[..at], &content[at + crate::budget_request::THINK_CLOSE.trim().len()..]);
        } else if self.is_reasoning {
            self.thought.push_str(content);
            // A noted turn banks its own in `absorb_reply`: #3866, #3966.
            if !self.continues_by_note {
                self.unmarked.push_str(content);
            }
        } else {
            self.answer.push_str(content);
        }
    }

    /// Why a close ends only a thought that something opened: #3965.
    fn end_of_thought(&self, content: &str) -> Option<usize> {
        let opened = self.is_reasoning || self.marks == Some(crate::cut_turn::ThinkMarks::Template);
        self.closing_mark(content).filter(|_| opened)
    }

    fn closing_mark(&self, content: &str) -> Option<usize> {
        crate::cut_turn::closing_mark_outside_code(&format!("{}{}", self.thought, self.answer), content)
    }

    /// Why a superseded turn reads as a new one: #3614. Whether the dispatch
    /// reasons at all is the caller's `dispatch_has_reasoned`: #2164.
    fn in_answer_region(&self) -> bool {
        !self.superseded && (self.think_closed || (!self.is_reasoning && !self.answer.is_empty()))
    }

    fn writing_thought(&self) -> bool {
        self.is_reasoning && !self.think_closed
    }

    /// Why fall back to the other region when the chosen one is empty: #2836.
    /// Why nothing for a superseded turn: #3614.
    fn carried(&self) -> &str {
        if self.superseded {
            return "";
        }
        let (primary, fallback) = if self.writing_thought() {
            (self.thought.trim(), self.answer.trim())
        } else {
            (self.answer.trim(), self.thought.trim())
        };
        if primary.is_empty() {
            fallback
        } else {
            primary
        }
    }

    /// Why a continuing endpoint's unmarked text stays thought here: #3966.
    fn close_thought(&mut self) {
        if self.continues_by_note {
            self.close_as_answered();
        }
        self.think_closed = true;
        self.unmarked.clear();
    }

    /// Why unmarked text is the answer when no close ever marked it as thought: #3866.
    fn close_as_answered(&mut self) {
        self.think_closed = true;
        self.answer.push_str(&std::mem::take(&mut self.unmarked));
    }

    fn prefill_body(&self) -> String {
        let mut body = String::new();
        // Why an empty closed thought is still written: #1221.
        if self.think_closed || !self.thought.is_empty() {
            body.push_str(&if self.carries_own_opener {
                let mut t = self.thought.clone();
                if self.think_closed {
                    t.push_str(crate::budget_request::THINK_CLOSE);
                }
                t
            } else if self.think_closed {
                crate::budget_request::conclude_now_prefill(&self.thought)
            } else {
                crate::budget_request::continue_thinking_prefill(&self.thought)
            });
        }
        body.push_str(&self.answer);
        body
    }

    /// Replaces the previous prefill, which must stay last: #1221.
    fn hand_back(&mut self, messages: &mut Vec<Message>) {
        let body = self.prefill_body();
        self.remove_prefill(messages);
        messages.push(Message::assistant_prefill(body));
        self.prefill_at = Some(messages.len() - 1);
    }

    /// Why: #3833, #3866.
    fn as_sent(&self, messages: &[Message]) -> Vec<Message> {
        let mut sent = messages.to_vec();
        let is_prefill = |i: usize| sent.get(i).is_some_and(|m| m.role == "assistant");
        let Some(i) = self.prefill_at.filter(|&i| self.continues_by_note && is_prefill(i)) else { return sent };
        let written = sent[i].content.clone().unwrap_or_default();
        if written.trim().is_empty() {
            sent.remove(i);
        } else {
            sent[i] = Message::system(self.note_carrying(&written));
        }
        sent
    }

    /// Why: #3866.
    fn note_carrying(&self, written: &str) -> String {
        let handed = self.handed_thought();
        if handed.len() == self.bare_thought().len() {
            return crate::cut_turn::note(written, self.think_closed);
        }
        let thought = if self.think_closed {
            crate::budget_request::conclude_now_prefill(handed)
        } else {
            crate::budget_request::continue_thinking_prefill(handed)
        };
        crate::cut_turn::tail_note(&format!("{thought}{}", self.answer), self.think_closed)
    }

    fn handed_thought(&self) -> &str {
        crate::cut_turn::tail(self.bare_thought(), self.note_tail_bytes.unwrap_or(usize::MAX))
    }

    fn bare_thought(&self) -> &str {
        let inline = self.carries_own_opener.then(|| crate::cut_turn::without_opener(&self.thought));
        inline.flatten().unwrap_or(&self.thought)
    }

    /// Why the size of what goes out, not of the thought held here: #3866.
    fn sent_chars(&self, messages: &[Message]) -> usize {
        let (system, prompt) = if self.replies_to_a_note() {
            measure_request_context(&self.as_sent(messages))
        } else {
            measure_request_context(messages)
        };
        system + prompt
    }

    /// Why ahead of the prefill: #3833.
    fn add_notes(&mut self, messages: &mut Vec<Message>, notes: Vec<Message>) {
        match self.prefill_at {
            Some(i) if i < messages.len() => {
                self.prefill_at = Some(i + notes.len());
                messages.splice(i..i, notes);
            }
            _ => messages.extend(notes),
        }
    }

    /// Why the deliverable is folded, not found by delimiter: #1221.
    fn fold(&mut self, messages: &mut Vec<Message>, message: &mut Message) {
        if self.prefill_at.is_none() {
            return;
        }
        let tail = message.content.clone().unwrap_or_default();
        if self.is_final_answer(&tail) || self.ends_on_unmarked_text(&tail) {
            self.close_as_answered();
        }
        self.absorb_ended("", &tail, ReplyEnd::Finished);
        if !message.tool_calls.as_ref().is_some_and(|t| !t.is_empty()) {
            self.say_if_unanswered();
        }
        message.content = Some(self.deliverable());
        self.remove_prefill(messages);
        self.clear();
    }

    /// Why a finished reply's unmarked text is the answer, not more thought: #3866, #3966.
    fn is_final_answer(&self, tail: &str) -> bool {
        if tail.trim().is_empty() || crate::cut_turn::leading_think(tail).is_some() {
            return false;
        }
        let closes = self.closing_mark(tail).is_some();
        if self.continues_by_note {
            let opened = self.carries_own_opener || self.marks == Some(crate::cut_turn::ThinkMarks::Template);
            return !(opened && closes);
        }
        // Why a promoted reply goes on with the thought here: #3966.
        self.writing_thought()
            && match self.last_reply {
                ReplyShape::ReasonedAndWrote => true,
                ReplyShape::OnlyReasoned => false,
                ReplyShape::NoField => !closes,
            }
    }

    fn ends_on_unmarked_text(&self, tail: &str) -> bool {
        tail.trim().is_empty() && self.writing_thought() && !self.unmarked.trim().is_empty()
    }

    /// Why a reasoning-only last reply is then not the answer: #3966.
    fn has_begun_answering(&self) -> bool {
        self.has_prefill() && !(self.answer.trim().is_empty() && self.unmarked.trim().is_empty())
    }

    fn holds_only_reasoning(&self) -> bool {
        self.writing_thought() && !self.thought.trim().is_empty() && self.answer.trim().is_empty()
    }

    /// Why said here and not in the text, which its readers parse: #3966.
    fn say_if_unanswered(&self) {
        if self.holds_only_reasoning() {
            eprintln!(
                "darkmux-runtime: ⚠ the turn ended with its reasoning still open; the text handed \
                 over is reasoning, not a finished answer. (#3966)"
            );
        }
    }

    /// Why the message goes and the regions stay: #1221, #3614.
    fn supersede(&mut self, messages: &mut Vec<Message>) {
        self.remove_prefill(messages);
        self.superseded = true;
    }

    fn abandon(&mut self, messages: &mut Vec<Message>) {
        self.remove_prefill(messages);
        self.clear();
    }

    /// Why it closes on unmarked text as `fold` does: #3966.
    fn pending_answer(&self) -> Option<String> {
        if self.prefill_at.is_none() && !self.superseded {
            return None;
        }
        let mut ended = self.clone();
        if ended.ends_on_unmarked_text("") {
            ended.close_as_answered();
        }
        let d = ended.deliverable();
        if d.trim().is_empty() {
            None
        } else {
            ended.say_if_unanswered();
            Some(d)
        }
    }

    /// Why the answer of a call never handed back counts too: #3866.
    fn answer_at_escalation(&self) -> Option<String> {
        self.pending_answer().or_else(|| Some(self.answer.clone()).filter(|a| !a.trim().is_empty()))
    }

    /// Why one rule for `fold` and `pending_answer`, and the whole thought when
    /// it never closed: #1221.
    fn deliverable(&self) -> String {
        let thought = if self.think_closed { String::new() } else { as_deliverable_text(&self.thought) };
        // Why only a reopened block is stripped here: an answer can name the tag, #3974.
        let (answer, reopened) = self.answer.split_at(self.reopened_at.unwrap_or(self.answer.len()));
        format!("{thought}{answer}{}", as_deliverable_text(reopened))
    }

    fn has_prefill(&self) -> bool {
        self.prefill_at.is_some()
    }

    /// The two halves that must never be done separately: #3894.
    fn remove_prefill(&mut self, messages: &mut Vec<Message>) {
        if let Some(i) = self.prefill_at.take() {
            if i < messages.len() {
                messages.remove(i);
            }
        }
    }

    fn clear(&mut self) {
        self.thought.clear();
        self.answer.clear();
        self.think_closed = false;
        self.is_reasoning = false;
        self.carries_own_opener = false;
        self.prefill_at = None;
        self.superseded = false;
        self.unmarked.clear();
        self.rereads_in_a_row = 0;
        self.last_reply = ReplyShape::NoField;
        self.reopened_at = None;
    }
}


/// What a reply held in its reasoning field and its content: #3966.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ReplyShape {
    #[default]
    NoField,
    OnlyReasoned,
    ReasonedAndWrote,
}

/// Why: #3833.
fn seat_resumed_prefill(messages: &mut [Message]) -> Option<usize> {
    let i = messages.iter().rposition(|m| m.role == "assistant" && m.tool_calls.is_none())?;
    if !messages[i + 1..].iter().all(|m| m.role == "system") {
        return None;
    }
    messages[i..].rotate_left(1);
    Some(messages.len() - 1)
}

/// What a cut-off call added to its turn: #3833, #3866.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SliceKind {
    Nothing,
    Reread,
    Progress,
}

/// How a reply ended: #3857.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyEnd {
    Cut,
    Finished,
}

#[derive(Default)]
struct Stitched {
    reasoning: String,
    content: String,
    repeated: bool,
    closes_thought: bool,
}

/// Why three bounds, checked in this order: #2171. Why it can differ from
/// the bound that cut the call: #2836.
fn active_bound(sent_reasoning_bound: bool, sent_generation_bound: bool, per_call_cap: u32) -> BoundRef {
    let sources = bounds::bound_sources();
    if sent_reasoning_bound {
        BoundRef::new(BoundKind::ReasoningCheckpointInterval, per_call_cap as u64, sources.reasoning_checkpoint_interval)
    } else if sent_generation_bound {
        BoundRef::new(BoundKind::GenerationCheckpointInterval, per_call_cap as u64, sources.generation_checkpoint_interval)
    } else {
        BoundRef::new(BoundKind::MaxTokensPerCall, per_call_cap as u64, sources.max_tokens_per_call)
    }
}

/// Why: #2836.
fn cut_bound(
    cut: CutSource,
    sent_reasoning_bound: bool,
    sent_generation_bound: bool,
    per_call_cap: u32,
    wire_max_tokens: u32,
) -> BoundRef {
    if matches!(cut, CutSource::RuntimeAbort(_)) {
        return active_bound(sent_reasoning_bound, sent_generation_bound, per_call_cap);
    }
    // On the non-streamed path the wire carries the check-in interval, so a
    // `length` finish there is the check-in: #2836.
    if wire_max_tokens == per_call_cap {
        return active_bound(sent_reasoning_bound, sent_generation_bound, per_call_cap);
    }
    BoundRef::new(
        BoundKind::MaxTokensPerCall,
        wire_max_tokens as u64,
        bounds::bound_sources().max_tokens_per_call,
    )
}

/// Why an empty completion keeps its prefill and a degenerate one does not:
/// #1221, #1123.
#[allow(clippy::too_many_arguments)]
fn recover_intra_turn_stall(
    messages: &mut Vec<Message>,
    trajectory: &mut Trajectory,
    turns: u32,
    completion_tokens: Option<u32>,
    stall_recoveries_used: u32,
    stall_recovery_budget: u32,
    bound: BoundRef,
) {
    messages.pop();
    trajectory.append_intra_turn_stall_recovered(
        turns,
        completion_tokens,
        stall_recoveries_used,
        stall_recovery_budget,
        bound,
    );
}

/// Why a test-only wrapper with its own temp out-dir: #2114.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn run(
    client: &LmStudioClient,
    compactor_client: &LmStudioClient,
    model: &str,
    initial_messages: Vec<Message>,
    tools: &[Tool],
    trajectory: &mut Trajectory,
    streaming: bool,
    compaction_cfg: &compaction::CompactionConfig,
    max_turns: Option<u32>,
    max_cumulative_tokens: Option<u32>,
    max_tokens_per_call: Option<u32>,
    reasoning_checkpoint_interval: Option<u32>,
    feedback_templates: std::collections::BTreeMap<String, String>,
    response_format: Option<serde_json::Value>,
) -> Result<LoopOutcome> {
    static TEST_OUT_DIR_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = TEST_OUT_DIR_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let out_dir = std::env::temp_dir().join(format!(
        "darkmux-runtime-test-out-{}-{nanos}-{n}",
        std::process::id()
    ));
    let result = run_with_sleeper(
        client,
        compactor_client,
        model,
        initial_messages,
        tools,
        trajectory,
        streaming,
        compaction_cfg,
        max_turns,
        max_cumulative_tokens,
        max_tokens_per_call,
        reasoning_checkpoint_interval,
        // Neutral: `min(answer_max_tokens, u32::MAX)` keeps the answer bound: #2171.
        Some(u32::MAX),
        None,
        feedback_templates,
        response_format,
        &out_dir,
        "test-role",
        None,
        &RealSleeper,
    );
    // Runs on Ok and Err; the dir holds a full transcript: #2114.
    let _ = std::fs::remove_dir_all(&out_dir);
    result
}

/// Why the marker is written first: #3074.
fn dispatch_marked(
    start: &checkpoint::ToolStart<'_>,
    call: &ToolCall,
    dispatcher: impl FnOnce(&str, &str) -> crate::tools::ToolRun,
) -> crate::tools::ToolRun {
    start.write();
    dispatcher(&call.function.name, &call.function.arguments)
}

/// Why an interrupted call is not a tool success: #3074.
struct CaughtUp {
    run: crate::tools::ToolRun,
    interrupted: bool,
}

const INTERRUPTED_NOT_RERUN: &str = "interrupted before the kill; not re-run on resume";

impl CaughtUp {
    fn outcome(&self, tool_name: &str) -> crate::failure_rate::ToolOutcome {
        if self.interrupted {
            crate::failure_rate::ToolOutcome::Failed { reason: INTERRUPTED_NOT_RERUN.to_string() }
        } else {
            crate::failure_rate::classify_outcome(tool_name, &self.run.result)
        }
    }
}

fn catch_up_dispatch(
    seed: Option<&checkpoint::RunCheckpoint>,
    idx: usize,
    start: &checkpoint::ToolStart<'_>,
    call: &ToolCall,
    dispatcher: impl FnOnce(&str, &str) -> crate::tools::ToolRun,
) -> CaughtUp {
    match seed.and_then(|c| checkpoint::interrupted_call_notice(c, idx, call)) {
        Some(notice) => CaughtUp { run: crate::tools::ToolRun::text(notice), interrupted: true },
        None => CaughtUp { run: dispatch_marked(start, call, dispatcher), interrupted: false },
    }
}

#[cfg(test)]
thread_local! {
    static DISPATCH_OBSERVER: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn observed_dispatch(name: &str, raw_args: &str) -> crate::tools::ToolRun {
    DISPATCH_OBSERVER.with(|o| {
        if let Some(observer) = o.borrow().as_ref() {
            observer();
        }
    });
    crate::tools::dispatch(name, raw_args)
}

#[allow(clippy::too_many_arguments)]
pub fn run_resumable(
    client: &LmStudioClient,
    compactor_client: &LmStudioClient,
    model: &str,
    initial_messages: Vec<Message>,
    tools: &[Tool],
    trajectory: &mut Trajectory,
    streaming: bool,
    compaction_cfg: &compaction::CompactionConfig,
    max_turns: Option<u32>,
    max_cumulative_tokens: Option<u32>,
    max_tokens_per_call: Option<u32>,
    reasoning_checkpoint_interval: Option<u32>,
    generation_checkpoint_interval: Option<u32>,
    max_stall_recoveries: Option<u32>,
    feedback_templates: std::collections::BTreeMap<String, String>,
    response_format: Option<serde_json::Value>,
    // Why not `/workspace`: #2114.
    out_dir: &std::path::Path,
    // Stamped into each checkpoint; the host refuses a resume under another
    // role: #3894.
    role_id: &str,
    // When `Some`, `initial_messages` is ignored: #2114.
    resume_from: Option<checkpoint::RunCheckpoint>,
) -> Result<LoopOutcome> {
    run_with_sleeper(
        client,
        compactor_client,
        model,
        initial_messages,
        tools,
        trajectory,
        streaming,
        compaction_cfg,
        max_turns,
        max_cumulative_tokens,
        max_tokens_per_call,
        reasoning_checkpoint_interval,
        generation_checkpoint_interval,
        max_stall_recoveries,
        feedback_templates,
        response_format,
        out_dir,
        role_id,
        resume_from,
        &RealSleeper,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_with_sleeper(
    client: &LmStudioClient,
    // Always local, never the remote brain's client: #1187.
    compactor_client: &LmStudioClient,
    model: &str,
    initial_messages: Vec<Message>,
    tools: &[Tool],
    trajectory: &mut Trajectory,
    streaming: bool,
    compaction_cfg: &compaction::CompactionConfig,
    max_turns: Option<u32>,
    max_cumulative_tokens: Option<u32>,
    max_tokens_per_call: Option<u32>,
    reasoning_checkpoint_interval: Option<u32>,
    generation_checkpoint_interval: Option<u32>,
    max_stall_recoveries: Option<u32>,
    feedback_templates: std::collections::BTreeMap<String, String>,
    response_format: Option<serde_json::Value>,
    out_dir: &std::path::Path,
    role_id: &str,
    resume_from: Option<checkpoint::RunCheckpoint>,
    sleeper: &dyn TurnSleeper,
) -> Result<LoopOutcome> {
    let mut agent = loop_phases::AgentLoop::new(
        loop_phases::Wiring {
            client,
            compactor_client,
            model,
            tools,
            trajectory,
            compaction_cfg,
            feedback_templates,
            response_format,
            out_dir,
            role_id,
            sleeper,
        },
        loop_deciders::Knobs {
            max_tokens_per_call,
            reasoning_checkpoint_interval,
            generation_checkpoint_interval,
            max_stall_recoveries,
            max_turns,
            max_cumulative_tokens,
        },
        streaming,
        initial_messages,
        resume_from.as_ref(),
    );
    // Detector state starts empty on a resume; the runaway bounds are
    // restored: #3894.
    if let Some(outcome) = agent.resume_catch_up(resume_from.as_ref()) {
        return Ok(outcome);
    }
    agent.run()
}

struct Watch<'a> {
    interval: u32,
    carried: &'a str,
    tick: std::time::Duration,
}

/// Why one second, under the host's heartbeat coalescing: #2889.
pub(crate) const STREAM_TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// Why a tick is not proof of work and advancing prefill progress is:
/// #2889, #3210.
fn between_chunks(
    event: &crate::lmstudio::StreamEvent,
    accumulator: &mut ChunkAccumulator,
    trajectory: &mut Trajectory,
    seq: u32,
    prompt_processed: &mut u64,
    last_proof_of_work: &mut std::time::Instant,
    inactivity_soft_warning_fired_in_window: &mut bool,
) {
    match event {
        crate::lmstudio::StreamEvent::Idle => {
            if let Some(name) = accumulator.writing_tool_name() {
                trajectory.append_tool_call_writing(
                    seq,
                    accumulator.partial_count(),
                    accumulator.content_bytes(),
                    accumulator.generated_bytes(),
                    name,
                );
            }
        }
        crate::lmstudio::StreamEvent::PromptProgress(p) => {
            trajectory.append_prompt_progress(seq, p.processed, p.total);
            if p.processed > *prompt_processed {
                *prompt_processed = p.processed;
                *last_proof_of_work = std::time::Instant::now();
                *inactivity_soft_warning_fired_in_window = false;
            }
        }
        crate::lmstudio::StreamEvent::Done => accumulator.mark_end(),
        crate::lmstudio::StreamEvent::Chunk(_) => {}
    }
}

/// Why a silent stream is `Ok` (#2836) and a refused tool call is `Err` (#3839).
fn stream_failure(
    e: anyhow::Error,
    trajectory: &mut Trajectory,
    seq: u32,
    accumulator: &mut ChunkAccumulator,
    observations: u32,
) -> Result<CutSource> {
    if e.downcast_ref::<crate::lmstudio::StreamWentSilent>().is_some() {
        eprintln!(
            "darkmux-runtime: ⏹ the endpoint went silent — ending this call \
             and handing back everything it produced, rather than failing the \
             dispatch. ({e}) (#2836)"
        );
        return Ok(CutSource::RuntimeAbort(AbortReason::Silent));
    }
    if e.downcast_ref::<crate::lmstudio::EndpointRefusedToolCall>().is_some() {
        close_refused_stream(trajectory, seq, accumulator, observations);
    }
    Err(e)
}

/// Why the stream is closed and its reasoning recorded: #3839.
fn close_refused_stream(trajectory: &mut Trajectory, seq: u32, accumulator: &mut ChunkAccumulator, observations: u32) {
    trajectory.append_model_streaming_end(
        seq,
        accumulator.partial_count(),
        accumulator.content_bytes(),
        0,
        observations,
        None,
    );
    if let Some(reasoning) = accumulator.take_reasoning_content() {
        trajectory.append_model_reasoning(seq, &reasoning, "separate-field");
    }
    for block in extract_think_blocks(accumulator.content()) {
        trajectory.append_model_reasoning(seq, &block, "inline-think-tags");
    }
}

fn run_streaming_turn(
    client: &LmStudioClient,
    request: &ChatRequest,
    seq: u32,
    trajectory: &mut Trajectory,
    // Why a chunk resets the runtime's own inactivity clock: #2114.
    last_proof_of_work: &mut std::time::Instant,
    inactivity_soft_warning_fired_in_window: &mut bool,
    watch: Watch<'_>,
) -> Result<StreamOutcome> {
    let (system_chars, prompt_chars) = measure_request_context(&request.messages);
    trajectory.append_model_streaming_start(seq, system_chars, prompt_chars);
    let mut accumulator = ChunkAccumulator::new();
    let mut last_content_bytes: usize = 0;
    // Read once, for the gate's bounds and every record it stamps: #2887.
    let policy = crate::detection::degeneracy_policy();
    let mut gate = StreamGate::new(
        crate::stream_gate::GateBounds { interval_tokens: watch.interval },
        crate::reasoning_loop::measure_and_judge,
        watch.carried,
        // Why: #2846.
        policy.measures(),
        policy.acts(),
    );
    let mut cut = CutSource::None;
    // A progress report proves work only when it moves past this: #3210.
    let mut prompt_processed: u64 = 0;
    let stream = client.chat_streaming_ticking(request, watch.tick)?;
    for chunk_result in stream {
        // Why a silent stream ends the turn instead of failing the dispatch: #2836.
        let chunk = match chunk_result {
            Ok(crate::lmstudio::StreamEvent::Chunk(c)) => c,
            Ok(event) => {
                between_chunks(
                    &event,
                    &mut accumulator,
                    trajectory,
                    seq,
                    &mut prompt_processed,
                    last_proof_of_work,
                    inactivity_soft_warning_fired_in_window,
                );
                continue;
            }
            Err(e) => {
                cut = stream_failure(e, trajectory, seq, &mut accumulator, gate.observations())?;
                break;
            }
        };
        let partial_index = accumulator.ingest(&chunk);
        let cumulative = accumulator.content_bytes();
        let delta_bytes = cumulative.saturating_sub(last_content_bytes);
        last_content_bytes = cumulative;
        // Why tool-call arguments count too: #2877.
        let generated_chars = accumulator.generated_bytes();
        trajectory.append_model_partial(
            seq,
            partial_index,
            delta_bytes,
            cumulative,
            accumulator.has_tool_calls(),
            generated_chars,
            accumulator.writing_tool_name(),
        );
        *last_proof_of_work = std::time::Instant::now();
        *inactivity_soft_warning_fired_in_window = false;

        // Why a clean verdict emits nothing: #2836.
        match gate.ingest(&chunk) {
            crate::stream_gate::GateAction::Continue => {}
            // Why clean observations are recorded: #2844.
            crate::stream_gate::GateAction::Observed { slice_chars, ratio, would_abort } => {
                // Why the suppressed finding is recorded: #2846.
                trajectory.append_gate_observation(
                    seq,
                    gate.observations(),
                    slice_chars,
                    ratio,
                    watch.interval,
                    would_abort,
                    policy.as_str(),
                    false,
                );
            }
            crate::stream_gate::GateAction::Degenerate { slice_chars, ratio, generated_chars } => {
                trajectory.append_gate_observation(
                    seq,
                    gate.observations(),
                    slice_chars,
                    ratio,
                    watch.interval,
                    true,
                    policy.as_str(),
                    true,
                );
                eprintln!(
                    "darkmux-runtime: ⏹ observation {} — the output is repeating \
                     (degeneracy gate) after {slice_chars} characters ({generated_chars} \
                     of them from this call); ending it at a safe boundary. No tool \
                     call was in flight. (#2836)",
                    gate.observations()
                );
                // Why the gate's own verdict is recorded: #2836.
                trajectory.append_gate_abort(
                    seq,
                    gate.observations(),
                    slice_chars,
                    generated_chars,
                    watch.interval,
                    gate.tool_call_in_flight(),
                    policy.as_str(),
                );
                cut = CutSource::RuntimeAbort(AbortReason::Degenerate);
                // Dropping the `TickingStream` shuts the socket at once: #2889.
                break;
            }
        }
    }
    let partial_count = accumulator.partial_count();
    let total_content = accumulator.content_bytes();
    let generated_bytes = accumulator.generated_bytes();
    let reasoning_content = accumulator.take_reasoning_content();
    let mut response = accumulator.into_response();
    let tool_calls_count = response
        .choices
        .first()
        .and_then(|c| c.message.tool_calls.as_ref())
        .map(|tc| tc.len())
        .unwrap_or(0);
    // An abort gets no final chunk, so its finish is synthesized as "length": #2836.
    if matches!(cut, CutSource::RuntimeAbort(_)) {
        if let Some(choice) = response.choices.first_mut() {
            choice.finish_reason = "length".to_string();
        }
        response.usage = None;
        response.stream_fault = (cut == CutSource::RuntimeAbort(AbortReason::Silent)).then_some(darkmux_trajectory::StreamFault::WentSilent);
    }
    let estimated_completion_tokens = matches!(cut, CutSource::RuntimeAbort(_))
        .then(|| estimated_tokens(generated_bytes));
    // Why only on a call with no tool calls: #2836.
    let chars_per_token = response
        .usage
        .as_ref()
        .and_then(|u| u.completion)
        .filter(|c| *c > 0 && tool_calls_count == 0)
        .map(|c| gate.generated_chars() as f32 / c as f32);
    trajectory.append_model_streaming_end(
        seq,
        partial_count,
        total_content,
        tool_calls_count,
        gate.observations(),
        chars_per_token,
    );
    if let Some(reasoning) = reasoning_content {
        trajectory.append_model_reasoning(seq, &reasoning, "separate-field");
        // Why reasoning stays on the message for the promoter: #406.
        if let Some(choice) = response.choices.first_mut() {
            choice.message.reasoning_content = Some(reasoning);
        }
    }
    Ok(StreamOutcome { response, cut, estimated_completion_tokens })
}

/// Tool calls present means "tool_calls" whatever the wire says (Google's
/// OpenAI-compat layer sends "stop"): #3894.
fn resolve_finish_reason(
    finish_reason: &str,
    has_tool_calls: bool,
    salvaged_per_turn_cap: bool,
) -> &str {
    if salvaged_per_turn_cap || (finish_reason == "stop" && has_tool_calls) {
        "tool_calls"
    } else {
        finish_reason
    }
}

fn estimated_tokens(generated_bytes: usize) -> u32 {
    saturating_u32(generated_bytes.div_ceil(crate::stream_gate::CHARS_PER_TOKEN) as u64)
}

/// Why a cut call with no reported count is counted from its text: #3018, #3074.
fn uncounted_cut_estimate(response: &crate::lmstudio::ChatResponse) -> Option<u32> {
    let cut = response.choices.first().filter(|c| c.finish_reason == "length")?;
    let counted = response.usage.as_ref().is_some_and(|u| u.completion.is_some());
    Some(estimated_tokens(generated_bytes(&cut.message))).filter(|&n| n > 0 && !counted)
}

/// Counts what `ChunkAccumulator::generated_bytes` does: #2877.
fn generated_bytes(m: &Message) -> usize {
    let text = |t: &Option<String>| t.as_ref().map_or(0, String::len);
    let calls = m.tool_calls.iter().flatten().map(|c| c.function.name.len() + c.function.arguments.len());
    text(&m.content) + text(&m.reasoning_content) + calls.sum::<usize>()
}

/// Returns the reasoning captured before stripping; read this, not the
/// message afterward: #2164.
fn promote_terminal_reasoning(msg: &mut Message, finish_reason: &str) -> Option<String> {
    let captured_before_strip = msg.reasoning_content.clone();
    let has_tools = msg.tool_calls.as_ref().is_some_and(|t| !t.is_empty());
    let content_empty = msg.content.as_deref().is_none_or(|c| c.trim().is_empty());
    if !has_tools && content_empty && finish_reason != "length" {
        if let Some(reasoning) = msg.reasoning_content.as_deref() {
            if !reasoning.trim().is_empty() {
                msg.content = Some(reasoning.to_string());
            }
        }
    }
    // Why a length finish keeps its reasoning, and why here: #1221.
    if finish_reason != "length" {
        msg.reasoning_content = None;
    }
    captured_before_strip
}

fn assistant_message_has_well_formed_tool_calls(msg: &Message) -> bool {
    msg.tool_calls
        .as_ref()
        .map(|tcs| {
            !tcs.is_empty()
                && tcs
                    .iter()
                    .any(|tc| serde_json::from_str::<serde_json::Value>(&tc.function.arguments).is_ok())
        })
        .unwrap_or(false)
}

/// Salvage path only; elsewhere a malformed call belongs in the transcript: #1959.
fn retain_well_formed_tool_calls(msg: &mut Message) {
    if let Some(tcs) = msg.tool_calls.as_mut() {
        tcs.retain(tool_call_is_well_formed);
        // `Some([])` would read as "has tool calls": #3894.
        if tcs.is_empty() {
            msg.tool_calls = None;
        }
    }
}

fn count_well_formed_tool_calls(msg: &Message) -> usize {
    msg.tool_calls
        .as_ref()
        .map(|tcs| {
            tcs.iter()
                .filter(|tc| {
                    serde_json::from_str::<serde_json::Value>(&tc.function.arguments).is_ok()
                })
                .count()
        })
        .unwrap_or(0)
}


/// One short body per invalid call's `tool_call_id`, which the protocol
/// requires; the one feedback message carries the explanation: #2169.
const MALFORMED_TOOL_CALL_RESULT_BODY: &str =
    "[darkmux-runtime] not executed — this call's name is not a real tool. \
     See the system note this turn for the full explanation and the list of \
     tools you can actually call.";

/// Model output is untrusted: printable ASCII only, 40 chars, before it
/// reaches any record or header: #2169, #2178.
fn sanitize_sample_name_prefix(raw: &str) -> String {
    const MAX_LEN: usize = 40;
    raw.chars()
        .map(|c| {
            let is_allowed = c.is_ascii() && {
                let b = c as u32;
                b == 0x09 || b == 0x20 || (0x21..=0x7E).contains(&b)
            };
            if is_allowed {
                c
            } else {
                '_'
            }
        })
        .take(MAX_LEN)
        .collect()
}

fn tool_call_is_well_formed(tc: &ToolCall) -> bool {
    serde_json::from_str::<serde_json::Value>(&tc.function.arguments).is_ok()
}

fn classify_invalid_tool_call(name: &str) -> MalformedReason {
    if crate::tools::Tool::from_name(name).is_some() {
        MalformedReason::RealToolNotGranted
    } else {
        MalformedReason::NotATool
    }
}

/// Why calls are partitioned before dispatch, by the turn's plan: #2169, #2963.
fn partition_by_plan(
    calls: Vec<ToolCall>,
    plan: &[CallFate],
) -> (Vec<ToolCall>, Vec<ToolCall>, Vec<ToolCall>) {
    let mut granted = Vec::new();
    let mut ungranted = Vec::new();
    let mut not_a_tool = Vec::new();
    for (call, fate) in calls.into_iter().zip(plan) {
        match fate {
            CallFate::Runs => granted.push(call),
            CallFate::NotGranted => ungranted.push(call),
            CallFate::NotATool => not_a_tool.push(call),
            CallFate::Discarded => {}
        }
    }
    (granted, ungranted, not_a_tool)
}

/// Why decided once, before `model.completed`: #2963.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallFate {
    Runs,
    NotGranted,
    NotATool,
    /// Cut off mid-arguments (#479), or on a turn that dispatches nothing.
    Discarded,
}

fn plan_tool_calls(
    calls: &[ToolCall],
    dispatches: bool,
    salvaged: bool,
    allowed_tool_names: &HashSet<String>,
) -> Vec<CallFate> {
    calls
        .iter()
        .map(|call| {
            if !dispatches || (salvaged && !tool_call_is_well_formed(call)) {
                CallFate::Discarded
            } else if allowed_tool_names.contains(&call.function.name) {
                CallFate::Runs
            } else {
                match classify_invalid_tool_call(&call.function.name) {
                    MalformedReason::RealToolNotGranted => CallFate::NotGranted,
                    // `Unknown` is a reader's value: #3035.
                    MalformedReason::NotATool | MalformedReason::Unknown => CallFate::NotATool,
                }
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn handle_invalid_tool_calls(
    calls: &[ToolCall],
    reason: MalformedReason,
    allowed_tool_names: &HashSet<String>,
    model: &str,
    turns: u32,
    trajectory: &mut Trajectory,
    feedback_injector: &mut FeedbackInjector,
    messages: &mut Vec<Message>,
) {
    if calls.is_empty() {
        return;
    }
    let count = calls.len() as u32;
    let sample_name_prefix = sanitize_sample_name_prefix(&calls[0].function.name);
    eprintln!(
        "darkmux-runtime: ⚠ {reason:?} — {count} structured tool call(s) this turn \
         (model={model}, sample=\"{sample_name_prefix}\"); none dispatched, coalesced \
         into one feedback message. (#2169)",
    );
    trajectory.append_malformed_tool_names(turns, count, model, &sample_name_prefix, reason);

    let mut tool_names: Vec<&str> = allowed_tool_names.iter().map(String::as_str).collect();
    tool_names.sort_unstable();
    let tools_str = tool_names.join(", ");

    match reason {
        MalformedReason::NotATool | MalformedReason::Unknown => {
            feedback_injector.queue_malformed_tool_names(count as usize, &tools_str);
        }
        MalformedReason::RealToolNotGranted => {
            let mut offending: Vec<&str> =
                calls.iter().map(|c| c.function.name.as_str()).collect();
            offending.sort_unstable();
            offending.dedup();
            feedback_injector.queue_tool_not_granted(
                count as usize,
                &offending.join(", "),
                &tools_str,
            );
        }
    }

    for call in calls {
        messages.push(Message::tool_result(
            call.id.clone(),
            call.function.name.clone(),
            MALFORMED_TOOL_CALL_RESULT_BODY,
        ));
    }
}

fn extract_edit_target_path(raw_args: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(raw_args)
        .ok()
        .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(String::from))
        .map(|p| {
            // Lexical only: the sandbox path may not exist on the host: #471.
            let n = normalize_path_lexical(&p);
            if n.is_empty() {
                p
            } else {
                n
            }
        })
}

fn turn_fills_window(context_window: Option<u32>, turn_tokens: u32) -> bool {
    context_window.is_some_and(|window| turn_tokens >= window)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContinuationLimit {
    GenerationBudget,
    ContextWindow,
}

impl ContinuationLimit {
    fn reached(generation_budget_exhausted: bool, window_filled: bool) -> Option<Self> {
        match (generation_budget_exhausted, window_filled) {
            (true, _) => Some(Self::GenerationBudget),
            (false, true) => Some(Self::ContextWindow),
            (false, false) => None,
        }
    }

    /// Only the budget counts a silent cut; the window counts tokens the model wrote: #3999.
    fn reason(self, silent_cuts: u32) -> EscalationReason {
        match self {
            Self::GenerationBudget => stall_reason(silent_cuts, EscalationReason::GenerationCheckpointBudgetExhausted),
            Self::ContextWindow => EscalationReason::TurnContinuationsExhausted,
        }
    }
}

struct ContinuationFacts<'a> {
    turns: u32,
    turn_tokens: u32,
    checkpoints: u32,
    model: &'a str,
    latest_prompt_tokens: u32,
    turn_delay_ms: u64,
    generation_interval: u32,
    generation_continuations: u32,
    max_generation_continuations: u32,
    answer_max_tokens: u32,
    silent_cuts: u32,
}

fn continuation_limit_outcome(
    trajectory: &mut Trajectory,
    limit: ContinuationLimit,
    f: ContinuationFacts<'_>,
    final_answer: Option<String>,
    messages: Vec<Message>,
    failed_to_run: Vec<FailedExec>,
) -> LoopOutcome {
    let detail = match limit {
        ContinuationLimit::GenerationBudget => format!(
            "hit the generation check-in ({} tokens) {} times, exceeding the budget of {} \
             continuations (answer_max_tokens {} / generation_checkpoint_interval_tokens {}). \
             (#2171)",
            f.generation_interval,
            f.generation_continuations,
            f.max_generation_continuations,
            f.answer_max_tokens,
            f.generation_interval
        ),
        ContinuationLimit::ContextWindow => format!(
            "generated {} tokens across {} checkpoints, as many as the context window holds, \
             so it cannot be resumed again. (#3074)",
            f.turn_tokens, f.checkpoints
        ),
    };
    eprintln!(
        "darkmux-runtime: escalation_triggered — turn {} {detail} Emitting EscalationTriggered \
         for frontier handoff with everything banked so far ATTACHED.",
        f.turns
    );
    trajectory.append_escalation_triggered(
        f.turns,
        escalation_reason_str(limit.reason(f.silent_cuts)),
        f.model,
        f.latest_prompt_tokens,
    );
    LoopOutcome {
        final_answer,
        terminal_reason: TerminalReason::EscalationTriggered(limit.reason(f.silent_cuts)),
        messages,
        turn_delay_effective_ms: f.turn_delay_ms,
        failed_to_run,
    }
}

/// Why 75% with no absolute minimum headroom: #474.
fn inactivity_soft_threshold_secs(budget_secs: u64) -> u64 {
    // 0 is unbounded: #3074.
    if budget_secs == 0 {
        return u64::MAX;
    }
    const RATIO: f64 = 0.75;
    let linear = ((budget_secs as f64) * RATIO) as u64;
    linear.clamp(1, budget_secs.saturating_sub(1).max(1))
}

/// A malformed or path-less edit holds state: #472.
fn cadence_drift_step(
    path: Option<&str>,
    last_edited_path: Option<String>,
    counter: u32,
    threshold: u32,
) -> (Option<String>, u32, Option<String>) {
    let (last, count) = match path {
        Some(p) if last_edited_path.as_deref() == Some(p) => {
            (Some(p.to_string()), counter.saturating_add(1))
        }
        Some(p) => (Some(p.to_string()), 1),
        None => (last_edited_path, counter), // #472: hold on malformed args
    };
    if count >= threshold {
        (None, 0, last) // edge-reset; surface the offending path to the caller
    } else {
        (last, count, None)
    }
}

fn normalize_path_lexical(p: &str) -> String {
    use std::path::{Component, Path, PathBuf};
    let mut out = PathBuf::new();
    for comp in Path::new(p).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::Normal(seg) => out.push(seg),
        }
    }
    out.to_string_lossy().into_owned()
}

/// BLAKE3 because the hash is persisted and compared across versions: #1001.
fn detector_code_hash(canonical_args: &str) -> Option<String> {
    const MAX_HASH_BYTES: u64 = 10 * 1024 * 1024;
    // Why resolved as the file tools resolve it: #3654.
    let path = serde_json::from_str::<serde_json::Value>(canonical_args)
        .ok()?
        .get("path")?
        .as_str()?
        .to_owned();
    // One open, never a named pipe or device, so the loop cannot block: #3894.
    let path = crate::tools::workspace::root().join(path);
    let bytes = crate::tools::workspace::read_whole_regular_bytes(&path, MAX_HASH_BYTES).ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}

/// Why the larger of the last report and the current thread's estimate, and
/// what that does not guarantee: #2792.
fn effective_prompt_occupancy(
    messages: &[Message],
    latest_prompt_tokens: u32,
    anchor: Option<PromptAnchor>,
) -> u32 {
    let (sys_chars, prompt_chars) = measure_request_context(messages);
    // The anchorless path keeps chars/4, not the 2.75 ruler: #2792.
    let message_chars = sys_chars + prompt_chars;
    let estimate = match anchor {
        Some(a) if message_chars >= a.chars => estimate_prompt_tokens(message_chars, 0, anchor),
        _ => (message_chars / 4) as u32,
    };
    estimate.max(latest_prompt_tokens)
}

/// Why 2.75: #2792.
const UNCOUNTED_CHARS_PER_TOKEN: f64 = 2.75;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PromptAnchor {
    /// Excludes the tools schema, which cancels in the delta: #2792.
    pub(crate) chars: usize,
    pub(crate) tokens: u32,
}

/// Why anchored, with chars/4 as a floor: #2792, #854.
pub(crate) fn estimate_prompt_tokens(
    message_chars: usize,
    tools_chars: usize,
    anchor: Option<PromptAnchor>,
) -> u32 {
    let total = message_chars + tools_chars;
    let anchored = match anchor {
        Some(a) if message_chars >= a.chars => {
            let added = (message_chars - a.chars) as f64 / UNCOUNTED_CHARS_PER_TOKEN;
            a.tokens.saturating_add(added as u32)
        }
        _ => (total as f64 / UNCOUNTED_CHARS_PER_TOKEN) as u32,
    };
    // The anchor may never lower an estimate (a frozen endpoint count): #854.
    let flat_floor = (total / 4) as u32;
    anchored.max(flat_floor)
}

pub(crate) fn unfit_reason(estimated: u32, window: u32) -> String {
    format!(
        "this request was estimated at ~{estimated} tokens against the {window}-token window this profile \
         declares, with nothing left to trim; if the endpoint refused it as too long, shrink what this role \
         puts in context (the brief, or the files it is given) or raise the profile's n_ctx (#3679)"
    )
}

pub(crate) fn with_unfit_reason(e: anyhow::Error, unfit: Option<&str>) -> anyhow::Error {
    match unfit {
        Some(reason) => e.context(reason.to_string()),
        None => e,
    }
}

/// Why each arm, and the last one's wording: #2792.
pub(crate) fn why_the_bound_could_not_fit(
    results_trimmed: usize,
    trimmable: usize,
    already_elided: usize,
) -> &'static str {
    if results_trimmed > 0 {
        "even after this trim, what remains does not fit"
    } else if trimmable == 0 {
        "no single tool result is large enough to trim, so the weight is \
         spread across many small ones"
    } else if already_elided == trimmable {
        "every trimmable tool result has already been elided"
    } else {
        "the trimmer could not reduce the remaining results any further"
    }
}

pub(crate) fn message_chars_budget(
    window: u32,
    tools_chars: usize,
    anchor: Option<PromptAnchor>,
) -> usize {
    let flat_budget =
        ((window as f64 * UNCOUNTED_CHARS_PER_TOKEN) as usize).saturating_sub(tools_chars);
    let floor_budget = (window as usize).saturating_mul(4).saturating_sub(tools_chars);
    let anchored = match anchor {
        Some(a) if window > a.tokens => {
            let headroom = (window - a.tokens) as f64 * UNCOUNTED_CHARS_PER_TOKEN;
            a.chars.saturating_add(headroom as usize)
        }
        // Must branch on the same region as the estimate, or the trim goes inert:
        // #2792.
        Some(a) => flat_budget.min(a.chars.saturating_sub(1)),
        None => flat_budget,
    };
    anchored.min(floor_budget)
}

pub(crate) fn measure_request_context(messages: &[Message]) -> (usize, usize) {
    let mut system_chars = 0usize;
    let mut prompt_chars = 0usize;
    for m in messages {
        let content_len = m.content.as_ref().map(|s| s.len()).unwrap_or(0);
        let tool_args_len: usize = m
            .tool_calls
            .as_ref()
            .map(|tcs| {
                tcs.iter()
                    .map(|tc| tc.function.name.len() + tc.function.arguments.len())
                    .sum()
            })
            .unwrap_or(0);
        let total = content_len + tool_args_len;
        if m.role == "system" {
            system_chars += total;
        } else {
            prompt_chars += total;
        }
    }
    (system_chars, prompt_chars)
}

/// Best effort: persistence is observability, not correctness: #372.
fn persist_structured_compaction_output(
    runtime_dir: &std::path::Path,
    generation: u32,
    output: &compaction::StructuredCompactionOutput,
) {
    if let Err(e) = std::fs::create_dir_all(runtime_dir) {
        eprintln!(
            "darkmux-runtime: persist compaction #{generation} — create dir failed: {e}"
        );
        return;
    }
    let path = runtime_dir.join(format!("compaction-{generation}.json"));
    let json = match serde_json::to_string_pretty(output) {
        Ok(j) => j,
        Err(e) => {
            eprintln!(
                "darkmux-runtime: persist compaction #{generation} — serialize failed: {e}"
            );
            return;
        }
    };
    if let Err(e) = std::fs::write(&path, json) {
        eprintln!(
            "darkmux-runtime: persist compaction #{generation} — write to {} failed: {e}",
            path.display()
        );
    }
}

/// First close wins; nested tags mis-segment: #905.
fn extract_think_blocks(content: &str) -> Vec<String> {
    const OPEN: &str = "<think>";
    const CLOSE: &str = "</think>";
    let mut blocks = Vec::new();
    let mut cursor = 0;
    while let Some(open_at) = content[cursor..].find(OPEN) {
        let start = cursor + open_at + OPEN.len();
        if let Some(close_offset) = content[start..].find(CLOSE) {
            blocks.push(content[start..start + close_offset].to_string());
            cursor = start + close_offset + CLOSE.len();
        } else {
            break;
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn resolve_turn_delay_ms_below_timeout_passes_through_unclamped() {
        let (ms, warning) = resolve_turn_delay_ms(3000, 600);
        assert_eq!(ms, 3000);
        assert!(warning.is_none());
    }

    #[test]
    fn resolve_turn_delay_ms_at_or_above_timeout_clamps_to_half_and_warns() {
        let (ms, warning) = resolve_turn_delay_ms(10_000, 10);
        assert_eq!(ms, 5_000, "clamped to half the timeout");
        let w = warning.expect("must warn when clamping");
        assert!(w.contains("10000"), "names the configured value: {w}");
        assert!(w.contains("5000"), "names the clamped value: {w}");

        let (ms, warning) = resolve_turn_delay_ms(999_999, 10);
        assert_eq!(ms, 5_000);
        assert!(warning.is_some());
    }

    #[test]
    fn resolve_turn_delay_ms_zero_budget_never_clamps() {
        let (ms, warning) = resolve_turn_delay_ms(5_000, 0);
        assert_eq!(ms, 5_000);
        assert!(warning.is_none());
    }


    #[test]
    fn resolve_turn_delay_ms_at_half_the_timeout_now_clamps_though_well_below_the_full_timeout() {
        let (ms, warning) = resolve_turn_delay_ms(6_000, 10);
        assert_eq!(ms, 5_000, "clamped to half the timeout");
        let w = warning.expect("must warn when clamping");
        assert!(w.contains("6000"), "names the configured value: {w}");
        assert!(w.contains("5000"), "names the clamped value: {w}");
    }

    #[test]
    fn resolve_turn_delay_ms_exactly_at_half_the_timeout_clamps() {
        let (ms, warning) = resolve_turn_delay_ms(5_000, 10);
        assert_eq!(ms, 5_000);
        assert!(warning.is_some());
    }

    #[test]
    fn resolve_turn_delay_ms_just_below_half_the_timeout_passes_through_unclamped() {
        let (ms, warning) = resolve_turn_delay_ms(4_999, 10);
        assert_eq!(ms, 4_999);
        assert!(warning.is_none());
    }

    #[test]
    fn extend_deadline_by_rest_moves_the_deadline_forward_by_exactly_the_rest() {
        let now = std::time::Instant::now();
        let extended = extend_deadline_by_rest(now, 500);
        assert_eq!(extended, now + std::time::Duration::from_millis(500));
        assert!(extended > now, "the deadline must move strictly forward");
    }

    #[test]
    fn extend_deadline_by_rest_zero_is_a_true_no_op() {
        let now = std::time::Instant::now();
        assert_eq!(extend_deadline_by_rest(now, 0), now);
    }

    #[test]
    fn sleep_wake_jump_fires_past_2x_budget() {
        assert!(is_suspected_sleep_wake_jump(1_201, 600), "just over 2x");
        assert!(is_suspected_sleep_wake_jump(3_600, 600), "well over 2x");
    }

    #[test]
    fn sleep_wake_jump_does_not_fire_at_or_below_2x_budget() {
        assert!(!is_suspected_sleep_wake_jump(1_200, 600), "exactly 2x is not a jump");
        assert!(!is_suspected_sleep_wake_jump(700, 600), "past the soft threshold, still not 2x");
        assert!(!is_suspected_sleep_wake_jump(0, 600), "no elapsed time at all");
    }

    #[test]
    fn sleep_wake_jump_never_fires_on_an_unbounded_budget() {
        assert!(
            !is_suspected_sleep_wake_jump(1_000_000, 0),
            "budget=0 (unbounded) has no 2x line to exceed"
        );
    }

    /// `elapsed()` on a future `Instant` saturates to zero, so a rest can never
    /// read as crossing the soft threshold: #2094.
    #[test]
    fn extending_the_deadline_into_the_future_makes_elapsed_read_as_zero_not_negative() {
        let now = std::time::Instant::now();
        let extended = extend_deadline_by_rest(now, 5_000);
        assert_eq!(
            extended.elapsed(),
            std::time::Duration::ZERO,
            "a deadline extended into the future must never report negative/underflowed elapsed time"
        );
    }


    #[derive(Default)]
    struct DutyCycleSleeper {
        calls: std::cell::RefCell<Vec<u64>>,
    }
    impl TurnSleeper for DutyCycleSleeper {
        fn sleep(&self, ms: u64) {
            self.calls.borrow_mut().push(ms);
        }
    }

    fn write_pace(dir: &std::path::Path, body: &str) {
        std::fs::write(pace::pace_file_path(dir), body).unwrap();
    }

    #[test]
    fn duty_cycle_delay_sleeps_once_for_the_host_set_value() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(
            tmp.path(),
            r#"{"pause": false, "reason": "thermal-duty-cycle", "state": "fair", "turn_delay_ms": 15000}"#,
        );
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        apply_pace_duty_cycle_delay(
            &mut reader,
            tmp.path(),
            900_000,
            600, // inactivity_budget_secs — well above the 15s delay, no clamp
            &sleeper,
            &mut traj,
            3,
            &mut last_pow,
            &mut soft_fired,
        );

        assert_eq!(sleeper.calls.borrow().as_slice(), &[15_000], "sleeps exactly the host-set duration");
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 15_000);
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 1);
    }

    /// Why a rest is recorded as it starts: #2877.
    struct RestVisibleAtSleepSleeper {
        traj_path: std::path::PathBuf,
        rests_seen_at_sleep: std::cell::RefCell<Vec<usize>>,
        flip_pause_off: Option<std::path::PathBuf>,
    }
    impl TurnSleeper for RestVisibleAtSleepSleeper {
        fn sleep(&self, _ms: u64) {
            let body = std::fs::read_to_string(&self.traj_path).unwrap_or_default();
            let n = body.lines().filter(|l| l.contains("\"type\":\"runtime.rest\"")).count();
            self.rests_seen_at_sleep.borrow_mut().push(n);
            if let Some(dir) = &self.flip_pause_off {
                write_pace(dir, r#"{"pause": false, "reason": "thermal", "state": "fair"}"#);
            }
        }
    }

    #[test]
    fn duty_cycle_rest_is_recorded_before_the_sleep_not_after() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(
            tmp.path(),
            r#"{"pause": false, "reason": "thermal-duty-cycle", "state": "fair", "turn_delay_ms": 15000}"#,
        );
        let mut reader = pace::PaceReader::new();
        let sleeper = RestVisibleAtSleepSleeper {
            traj_path: tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
            rests_seen_at_sleep: Default::default(),
            flip_pause_off: None,
        };
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;
        apply_pace_duty_cycle_delay(
            &mut reader, tmp.path(), 900_000, 600, &sleeper, &mut traj, 3,
            &mut last_pow, &mut soft_fired,
        );
        assert_eq!(sleeper.rests_seen_at_sleep.borrow().as_slice(), &[1], "the rest event exists when the sleep begins");
    }

    #[test]
    fn pause_poll_rest_is_recorded_before_each_sleep_not_after() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(tmp.path(), r#"{"pause": true, "reason": "thermal", "state": "serious"}"#);
        let mut reader = pace::PaceReader::new();
        let sleeper = RestVisibleAtSleepSleeper {
            traj_path: tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
            rests_seen_at_sleep: Default::default(),
            flip_pause_off: Some(tmp.path().to_path_buf()),
        };
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;
        let mut expiry_warned = false;
        honor_pace_pause(
            &mut reader, tmp.path(), 900_000, 600, &mut expiry_warned, &sleeper, &mut traj, 3,
            &mut last_pow, &mut soft_fired,
        );
        assert_eq!(sleeper.rests_seen_at_sleep.borrow().as_slice(), &[1], "the poll increment's rest event exists when its sleep begins");
    }

    /// Pins the production call site, not the function: #2774.
    #[test]
    fn honor_pace_pause_applies_the_host_set_duty_cycle_delay() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(
            tmp.path(),
            r#"{"pause": false, "reason": "thermal-duty-cycle", "state": "fair", "turn_delay_ms": 15000}"#,
        );
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;
        let mut expiry_warned = false;

        honor_pace_pause(
            &mut reader,
            tmp.path(),
            900_000,
            600,
            &mut expiry_warned,
            &sleeper,
            &mut traj,
            3,
            &mut last_pow,
            &mut soft_fired,
        );

        assert_eq!(
            sleeper.calls.borrow().as_slice(),
            &[15_000],
            "the turn boundary must actually rest for the host-set duty-cycle delay — \
             this is tier 2's only mechanism"
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 15_000);
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 1);
        assert_eq!(sleeper.calls.borrow().len(), 1, "no 2s pause-poll increments on a non-paused file");
    }

    #[test]
    fn honor_pace_pause_rests_for_nothing_when_the_file_carries_no_turn_delay() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(tmp.path(), r#"{"pause": false, "reason": "thermal", "state": "nominal"}"#);
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;
        let mut expiry_warned = false;

        honor_pace_pause(
            &mut reader,
            tmp.path(),
            900_000,
            600,
            &mut expiry_warned,
            &sleeper,
            &mut traj,
            3,
            &mut last_pow,
            &mut soft_fired,
        );

        assert!(sleeper.calls.borrow().is_empty(), "nothing to duty-cycle, nothing to wait for");
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 0);
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 0);
    }

    #[test]
    fn duty_cycle_delay_goes_through_the_same_budget_clamp_as_the_configured_delay() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(tmp.path(), r#"{"pause": false, "turn_delay_ms": 15000}"#);
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        apply_pace_duty_cycle_delay(
            &mut reader,
            tmp.path(),
            900_000,
            10,
            &sleeper,
            &mut traj,
            1,
            &mut last_pow,
            &mut soft_fired,
        );

        assert_eq!(sleeper.calls.borrow().as_slice(), &[5_000], "clamped to half the 10s budget");
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 5_000);
    }

    #[test]
    fn duty_cycle_delay_is_a_no_op_when_the_pace_file_is_paused() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(tmp.path(), r#"{"pause": true, "reason": "thermal", "turn_delay_ms": 15000}"#);
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        apply_pace_duty_cycle_delay(
            &mut reader,
            tmp.path(),
            900_000,
            600,
            &sleeper,
            &mut traj,
            1,
            &mut last_pow,
            &mut soft_fired,
        );

        assert!(sleeper.calls.borrow().is_empty(), "a paused pace file must never trigger a duty-cycle sleep");
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 0);
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 0);
    }

    #[test]
    fn duty_cycle_delay_is_a_no_op_with_no_turn_delay_field() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(tmp.path(), r#"{"pause": false}"#);
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        apply_pace_duty_cycle_delay(
            &mut reader,
            tmp.path(),
            900_000,
            600,
            &sleeper,
            &mut traj,
            1,
            &mut last_pow,
            &mut soft_fired,
        );

        assert!(sleeper.calls.borrow().is_empty());
    }

    #[test]
    fn duty_cycle_delay_is_a_no_op_when_zero() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(tmp.path(), r#"{"pause": false, "turn_delay_ms": 0}"#);
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        apply_pace_duty_cycle_delay(
            &mut reader,
            tmp.path(),
            900_000,
            600,
            &sleeper,
            &mut traj,
            1,
            &mut last_pow,
            &mut soft_fired,
        );

        assert!(sleeper.calls.borrow().is_empty());
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 0);
    }

    #[test]
    fn duty_cycle_delay_is_a_no_op_when_the_pace_file_has_expired() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(
            tmp.path(),
            r#"{"pause": false, "turn_delay_ms": 15000, "written_at_ms": 1}"#,
        );
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        apply_pace_duty_cycle_delay(
            &mut reader,
            tmp.path(),
            /* max_pause_ms */ 1_000,
            600,
            &sleeper,
            &mut traj,
            1,
            &mut last_pow,
            &mut soft_fired,
        );

        assert!(sleeper.calls.borrow().is_empty(), "an abandoned duty-cycle instruction must not be honored");
    }

    /// Regression: #2774 (a future-dated stamp held forever).
    #[test]
    fn a_future_dated_duty_cycle_stamp_decays_instead_of_holding_forever() {
        let tmp = tempfile::tempdir().unwrap();
        let far_future = checkpoint::unix_ms().saturating_add(10_000_000_000);
        write_pace(
            tmp.path(),
            &format!(
                r#"{{"pause": false, "turn_delay_ms": 15000, "written_at_ms": {far_future}}}"#
            ),
        );
        // One reader for every tick, as in production.
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        for turn in 0..5 {
            apply_pace_duty_cycle_delay(
                &mut reader,
                tmp.path(),
                900_000,
                600,
                &sleeper,
                &mut traj,
                turn,
                &mut last_pow,
                &mut soft_fired,
            );
        }

        assert_eq!(
            sleeper.calls.borrow().as_slice(),
            &[15_000],
            "one grace interval, then the same unchanged future-dated stamp is treated as an \
             abandoned instruction — not honored at every turn boundary for the rest of the \
             dispatch"
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 15_000);
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 1);
    }

    #[test]
    fn a_live_duty_cycle_instruction_is_honored_at_every_turn_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(
            tmp.path(),
            &format!(
                r#"{{"pause": false, "turn_delay_ms": 15000, "written_at_ms": {}}}"#,
                checkpoint::unix_ms()
            ),
        );
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        for turn in 0..5 {
            apply_pace_duty_cycle_delay(
                &mut reader,
                tmp.path(),
                900_000,
                600,
                &sleeper,
                &mut traj,
                turn,
                &mut last_pow,
                &mut soft_fired,
            );
        }

        assert_eq!(sleeper.calls.borrow().as_slice(), &[15_000; 5]);
    }

    #[test]
    fn duty_cycle_delay_records_a_distinguishable_trajectory_event() {
        let tmp = tempfile::tempdir().unwrap();
        write_pace(
            tmp.path(),
            r#"{"pause": false, "state": "fair", "turn_delay_ms": 15000}"#,
        );
        let mut reader = pace::PaceReader::new();
        let sleeper = DutyCycleSleeper::default();
        let mut traj = Trajectory::open(tmp.path());
        let mut last_pow = std::time::Instant::now();
        let mut soft_fired = false;

        apply_pace_duty_cycle_delay(
            &mut reader,
            tmp.path(),
            900_000,
            600,
            &sleeper,
            &mut traj,
            7,
            &mut last_pow,
            &mut soft_fired,
        );
        drop(traj);

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let body = std::fs::read_to_string(&traj_file).unwrap();
        let event: serde_json::Value =
            serde_json::from_str(body.lines().find(|l| !l.contains("trajectory.header")).unwrap()).unwrap();
        assert_eq!(event["reason"], "thermal-duty-cycle");
        assert_eq!(event["state"], "fair");
        assert_eq!(event["seq"], 7);
        assert_eq!(event["ms"], 15_000);
    }

    /// Regression: #2094.
    #[test]
    fn a_rest_consuming_over_75pct_of_budget_prevents_the_soft_warning_from_firing() {
        let budget_secs = 10u64;
        let soft_threshold_secs = inactivity_soft_threshold_secs(budget_secs);
        assert_eq!(soft_threshold_secs, 7, "sanity: 75% of a 10s budget floors to 7s");

        let last_proof_of_work = std::time::Instant::now() - std::time::Duration::from_secs(9);
        assert!(
            last_proof_of_work.elapsed().as_secs() >= soft_threshold_secs,
            "sanity: without the rest, the soft warning WOULD already be due to fire"
        );

        let (extended, warning_flag) =
            absorb_rest_into_soft_inactivity_clock(last_proof_of_work, 8_000);

        assert!(!warning_flag, "a rest must clear the edge-trigger warning flag");
        assert!(
            extended.elapsed().as_secs() < soft_threshold_secs,
            "the rest must buy back enough headroom that an immediate soft \
             check does not fire — the harness-owned idle time must not be \
             mistaken for a stall"
        );
    }

    #[test]
    fn absorb_rest_into_soft_inactivity_clock_extends_and_clears_the_flag() {
        let now = std::time::Instant::now();
        let (extended, warning_flag) = absorb_rest_into_soft_inactivity_clock(now, 500);
        assert_eq!(extended, now + std::time::Duration::from_millis(500));
        assert!(!warning_flag);
    }


    #[derive(Default)]
    struct RecordingSleeper {
        calls: std::cell::RefCell<Vec<u64>>,
    }
    impl TurnSleeper for RecordingSleeper {
        fn sleep(&self, ms: u64) {
            self.calls.borrow_mut().push(ms);
        }
    }

    /// `#[track_caller]` so an unhit mock names the calling test: #2599.
    #[track_caller]
    fn register_three_turn_tool_then_stop_script(server: &crate::test_support::GuardedMockServer) {
        use httpmock::prelude::*;
        let tool_calls = serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":1}" },
        }]);
        let tc1 = tool_calls.clone();
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(None, Some(tc1.clone()), "tool_calls", 100, 20));
        });
        let tc2 = tool_calls.clone();
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 1
            });
            then.status(200).json_body(chat_response_json(None, Some(tc2.clone()), "tool_calls", 120, 20));
        });
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() >= 2
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });
    }

    #[test]
    #[serial_test::serial]
    fn a_three_turn_dispatch_rests_exactly_twice_between_turns() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::set_var("DARKMUX_TURN_DELAY_MS", "500");

        let server = crate::test_support::GuardedMockServer::start();
        register_three_turn_tool_then_stop_script(&server);

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("turn-delay-3").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();
        let sleeper = RecordingSleeper::default();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &sleeper,
        )
        .expect("3-turn scripted dispatch returns Ok");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 3, "sanity: three logical turns");
        assert_eq!(
            sleeper.calls.borrow().as_slice(),
            [500, 500],
            "rests fire BETWEEN turns only — 2 rests for 3 turns, never before the first"
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 1000, "LoopOutcome carries the same sum the sleeper saw");
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 2);
        assert_eq!(
            outcome.turn_delay_effective_ms, 500,
            "(#2094 finding 8) the POST-CLAMP cadence actually applied, not the raw config"
        );

        drop(traj);
        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let body = std::fs::read_to_string(&traj_file).unwrap();
        let rest_events = body.lines().filter(|l| l.contains("\"type\":\"runtime.rest\"")).count();
        assert_eq!(rest_events, 2, "one runtime.rest trajectory event per rest");
    }

    /// Regression: #2877.
    #[test]
    #[serial_test::serial]
    fn turn_delay_rest_is_recorded_before_each_sleep_not_after() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::set_var("DARKMUX_TURN_DELAY_MS", "500");
        let server = crate::test_support::GuardedMockServer::start();
        register_three_turn_tool_then_stop_script(&server);
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("turn-delay-order").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();
        let sleeper = RestVisibleAtSleepSleeper {
            traj_path: tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
            rests_seen_at_sleep: Default::default(),
            flip_pause_off: None,
        };
        run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &sleeper,
        )
        .expect("3-turn scripted dispatch returns Ok");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 2);
        assert_eq!(
            sleeper.rests_seen_at_sleep.borrow().as_slice(),
            &[1, 2],
            "each turn-delay rest is on disk when its sleep begins"
        );
    }

    struct PaceFlippingSleeper {
        calls: std::cell::RefCell<Vec<u64>>,
        out_dir: std::path::PathBuf,
    }
    impl TurnSleeper for PaceFlippingSleeper {
        fn sleep(&self, ms: u64) {
            self.calls.borrow_mut().push(ms);
            std::fs::write(pace::pace_file_path(&self.out_dir), r#"{"pause": false}"#).unwrap();
        }
    }

    #[test]
    #[serial_test::serial]
    fn pace_file_pause_then_resume_mid_sleep_emits_rest_events_and_continues() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        register_three_turn_tool_then_stop_script(&server);

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("pace-flip").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        std::fs::write(
            pace::pace_file_path(tmp.path()),
            r#"{"pause": true, "reason": "thermal"}"#,
        )
        .unwrap();

        let sleeper = PaceFlippingSleeper {
            calls: std::cell::RefCell::new(Vec::new()),
            out_dir: tmp.path().to_path_buf(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &sleeper,
        )
        .expect("3-turn scripted dispatch returns Ok even though it paused mid-run");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 3,
            "the dispatch still completes normally once the pause lifts"
        );
        assert_eq!(
            sleeper.calls.borrow().as_slice(),
            [2_000],
            "one bounded ≤2s poll increment: pause was true on entry, the sleeper's own write \
             flips it to false MID-sleep, so the very next re-read breaks the poll loop \
             without a second increment"
        );

        drop(traj);
        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let body = std::fs::read_to_string(&traj_file).unwrap();
        let rest_events: Vec<serde_json::Value> = body
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|v: &serde_json::Value| v["type"] == "runtime.rest")
            .collect();
        assert_eq!(rest_events.len(), 1, "one paced-rest event for the one increment taken");
        assert_eq!(rest_events[0]["ms"], 2_000);
        assert_eq!(rest_events[0]["reason"], "thermal", "the pace file's reason is stamped on the event");
    }

    /// Regression: #2774.
    #[test]
    #[serial_test::serial]
    fn a_duty_cycle_instruction_paces_every_turn_and_the_dispatch_still_completes() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        register_three_turn_tool_then_stop_script(&server);

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("duty-cycle-e2e").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        std::fs::write(
            pace::pace_file_path(tmp.path()),
            format!(
                r#"{{"pause": false, "reason": "thermal-duty-cycle", "state": "fair", "turn_delay_ms": 15000, "written_at_ms": {}}}"#,
                checkpoint::unix_ms()
            ),
        )
        .unwrap();

        let sleeper = RecordingSleeper::default();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &sleeper,
        )
        .expect("a duty-cycled dispatch still completes");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 3,
            "a duty cycle is PACING, not a stop: every turn still runs, just slower"
        );
        let calls = sleeper.calls.borrow().clone();
        assert!(
            !calls.is_empty() && calls.iter().all(|&ms| ms == 15_000),
            "every rest this dispatch took is the host-set duty-cycle delay: {calls:?}"
        );

        drop(traj);
        let body =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl")).unwrap();
        let rest_events: Vec<serde_json::Value> = body
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|v: &serde_json::Value| v["type"] == "runtime.rest")
            .collect();
        assert_eq!(
            rest_events.len(),
            calls.len(),
            "one runtime.rest artifact event per rest actually taken"
        );
        assert!(
            rest_events.iter().all(|e| e["reason"] == "thermal-duty-cycle"),
            "the run's own artifact must say it was duty-cycled, not merely that it rested: \
             {rest_events:?}"
        );
        assert!(
            rest_events.iter().all(|e| e["state"] == "fair"),
            "…and the reading the governor decided on: {rest_events:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_battery_pause_parks_the_dispatch_and_it_resumes_with_nothing_lost() {
        // A battery pause is honored as a thermal one is, and the run completes: #2706.
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        register_three_turn_tool_then_stop_script(&server);

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("battery-pause").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        std::fs::write(
            pace::pace_file_path(tmp.path()),
            r#"{"pause": true, "reason": "battery", "state": "38%"}"#,
        )
        .unwrap();

        let sleeper = PaceFlippingSleeper {
            calls: std::cell::RefCell::new(Vec::new()),
            out_dir: tmp.path().to_path_buf(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &sleeper,
        )
        .expect("the dispatch completes once power returns");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 3,
            "a battery pause is a REST, not a stop: every turn the dispatch would have run still \
             runs once the pause lifts"
        );
        assert_eq!(
            sleeper.calls.borrow().as_slice(),
            [2_000],
            "the pause is honored in bounded ≤2s increments, so a flip back to `pause: false` is \
             picked up within one increment rather than after a long sleep"
        );

        drop(traj);
        let body =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl")).unwrap();
        let rest_events: Vec<serde_json::Value> = body
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|v: &serde_json::Value| v["type"] == "runtime.rest")
            .collect();
        assert_eq!(rest_events.len(), 1);
        assert_eq!(
            rest_events[0]["reason"], "battery",
            "the run's own artifact must say WHY it rested, not merely that it did"
        );
        assert_eq!(
            rest_events[0]["state"], "38%",
            "and how much charge was left — the governor stamps the reading its decision was \
             made on, and the runtime echoes it verbatim"
        );
    }

    /// The checkpoint must reflect this boundary while parked in the pace wait: #2114.
    struct AssertCheckpointFreshWhileParkedSleeper {
        calls: std::cell::RefCell<u32>,
        out_dir: std::path::PathBuf,
        expected_turns_while_parked: u32,
    }
    impl TurnSleeper for AssertCheckpointFreshWhileParkedSleeper {
        fn sleep(&self, _ms: u64) {
            let mut calls = self.calls.borrow_mut();
            *calls += 1;
            if *calls == 1 {
                let checkpoint = checkpoint::read_checkpoint(&checkpoint::checkpoint_file_path(
                    &self.out_dir,
                ))
                .expect(
                    "(#2114 finding 1) a checkpoint must already be on disk while parked at \
                     the pause boundary — a kill here must not lose a whole turn",
                );
                assert_eq!(
                    checkpoint.turns, self.expected_turns_while_parked,
                    "(#2114 finding 1) the on-disk checkpoint must reflect THIS boundary's \
                     turn count, not a stale one written before the pace wait"
                );
                std::fs::write(
                    pace::pace_file_path(&self.out_dir),
                    r#"{"pause": false}"#,
                )
                .unwrap();
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn checkpoint_is_fresh_while_parked_at_a_pause_boundary() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        let tool_calls = serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":1}" },
        }]);
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("pace-fresh-checkpoint").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: vec![
                Message::system("test"),
                Message::user("read x.txt"),
                Message {
                    role: "assistant".into(),
                    content: None,
                    tool_calls: Some(serde_json::from_value(tool_calls).unwrap()),
                    tool_call_id: None,
                    name: None,
                    reasoning_content: None,
                },
                Message::tool_result("call_1", "read", "<turn 1 file contents>"),
            ],
            turns: 1,
            total_completion_tokens: 20,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: None,
            pending_tool_calls_seq_base: 0,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        std::fs::write(
            pace::pace_file_path(tmp.path()),
            r#"{"pause": true, "reason": "thermal"}"#,
        )
        .unwrap();

        let sleeper = AssertCheckpointFreshWhileParkedSleeper {
            calls: std::cell::RefCell::new(0),
            out_dir: tmp.path().to_path_buf(),
            expected_turns_while_parked: 1,
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", vec![], &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &sleeper,
        )
        .expect("3-turn scripted dispatch returns Ok even though it paused mid-run");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(*sleeper.calls.borrow(), 1, "sanity: the sleeper's assertion actually ran");
    }

    #[test]
    #[serial_test::serial]
    fn checkpoint_written_after_turn_1_has_matching_message_count() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        let tool_calls = serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":1}" },
        }]);
        let tc1 = tool_calls.clone();
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(None, Some(tc1.clone()), "tool_calls", 100, 20));
        });
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() >= 1
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 120, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("checkpoint-turn1").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("2-turn scripted dispatch (tool call, then stop) returns Ok");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 2, "sanity: a tool-call turn followed by a stop turn");

        let ckpt = checkpoint::read_checkpoint(&checkpoint::checkpoint_file_path(tmp.path()))
            .expect("checkpoint written at the turn-1/turn-2 boundary, before turn 2's request");
        assert_eq!(ckpt.turns, 1, "captured right after turn 1 completed");
        assert_eq!(
            ckpt.messages.len(),
            4,
            "system + user + assistant(tool_calls) + tool result — matches the loop's own \
             `messages` at that boundary"
        );
        assert!(ckpt.pending_hand_back.is_none(), "a clean turn boundary, not a #1221 continuation");
    }

    #[test]
    #[serial_test::serial]
    fn resume_from_two_turn_checkpoint_begins_at_turn_three_without_rerunning_tool_calls() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        let tool_calls = serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":1}" },
        }]);
        let tc1 = tool_calls.clone();
        let turn1_mock = server.mock_expect_zero(
            "a resumed dispatch must NEVER hit turn 1 again — assert_hits(0) below already \
             pins this; this declares the zero legitimate to GuardedMockServer too",
            move |when, then| {
                when.method(POST).path("/v1/chat/completions").matches(|req| {
                    let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                    b.matches("\"role\":\"tool\"").count() == 0
                });
                then.status(200).json_body(chat_response_json(None, Some(tc1.clone()), "tool_calls", 100, 20));
            },
        );
        let tc2 = tool_calls.clone();
        let turn2_mock = server.mock_expect_zero(
            "a resumed dispatch must NEVER re-request turn 2 either — assert_hits(0) below \
             already pins this; this declares the zero legitimate to GuardedMockServer too",
            move |when, then| {
                when.method(POST).path("/v1/chat/completions").matches(|req| {
                    let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                    b.matches("\"role\":\"tool\"").count() == 1
                });
                then.status(200).json_body(chat_response_json(None, Some(tc2.clone()), "tool_calls", 120, 20));
            },
        );
        let turn3_mock = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() >= 2
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-test").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let assistant_tool_call = |tc: &serde_json::Value| Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(serde_json::from_value(tc.clone()).unwrap()),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: vec![
                Message::system("test"),
                Message::user("read x.txt"),
                assistant_tool_call(&tool_calls),
                Message::tool_result("call_1", "read", "<turn 1 file contents>"),
                assistant_tool_call(&tool_calls),
                Message::tool_result("call_1", "read", "<turn 2 file contents>"),
            ],
            turns: 2,
            total_completion_tokens: 40,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: None,
            pending_tool_calls_seq_base: 0,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", vec![], &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect("resumed dispatch returns Ok");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        turn1_mock.assert_hits(0);
        turn2_mock.assert_hits(0);
        turn3_mock.assert_hits(1);

        // Only this run's call and usage, never the checkpoint's: #2263.
        let this_run = crate::trajectory::recorded(tmp.path());
        assert_eq!(this_run.turns(), 1, "this invocation made exactly ONE call (turn 3)");
        assert_eq!(this_run.tokens.prompt, 140);
        assert_eq!(this_run.tokens.completion, 5);
        assert_eq!(this_run.compactions(), 0, "cfg is never_compact");
        assert_eq!(this_run.turn_detail.keys().copied().max(), Some(3));
    }

    /// Regression: #2263.
    #[test]
    #[serial_test::serial]
    fn a_hand_back_resume_continues_the_checkpoints_turn() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-hand-back").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: vec![Message::system("test"), Message::user("think it through")],
            turns: 3,
            total_completion_tokens: 60,
            compactions: 0,
            pending_hand_back: Some(checkpoint::PendingHandBack {
                thought: "working through the first half".to_string(),
                answer: String::new(),
                think_closed: false,
                is_reasoning: true,
                carries_own_opener: false,
                unmarked: String::new(),
            }),
            pending_tool_calls: None,
            pending_tool_calls_seq_base: 0,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", vec![], &[], &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect("a hand-back resume returns Ok");
        drop(traj);

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        let this_run = crate::trajectory::recorded(tmp.path());
        assert_eq!(this_run.turn_detail.keys().copied().collect::<Vec<_>>(), vec![3], "the continued turn keeps its seq");
    }

    #[test]
    #[serial_test::serial]
    fn a_never_resumed_dispatch_records_every_turn_and_its_usage() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        let tool_calls = serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":1}" },
        }]);
        let tc1 = tool_calls.clone();
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(None, Some(tc1.clone()), "tool_calls", 100, 20));
        });
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() >= 1
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 120, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("no-resume-parity").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("2-turn scripted dispatch (tool call, then stop) returns Ok");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        let recorded = crate::trajectory::recorded(tmp.path());
        assert_eq!(recorded.turns(), 2);
        assert_eq!(recorded.compactions(), 0);
        assert_eq!(recorded.tokens.prompt, 220, "100 (turn 1) + 120 (turn 2)");
        assert_eq!(recorded.tokens.completion, 25, "20 (turn 1) + 5 (turn 2)");
    }

    #[test]
    #[serial_test::serial]
    fn a_reply_without_a_prompt_count_counts_what_it_reported_and_calibrates_nothing() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(serde_json::json!({
                "id": "chatcmpl-1",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "done" }, "finish_reason": "stop" }],
                "usage": { "completion_tokens": 5 },
            }));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("usage-no-prompt").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("hi")];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &[], &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a short usage block does not fail the turn");
        drop(traj);

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        let recorded = crate::trajectory::recorded(tmp.path());
        assert_eq!(recorded.tokens.completion, 5);
        assert_eq!(recorded.tokens.prompt, 0);
        let raw = std::fs::read_to_string(darkmux_trajectory::trajectory_path(tmp.path())).unwrap();
        assert!(!raw.contains("\"dispatch.context\""), "no prompt count, no context-window event: {raw}");
    }

    #[test]
    #[serial_test::serial]
    fn resume_mid_turn_dispatches_only_the_undispatched_tool_calls() {
        // Regression: #2114 (a resume re-ran a finished tool).
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;
        use httpmock::prelude::*;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        let original_turn1_mock = server.mock_expect_zero(
            "the resume must never re-request turn 1 — assert_hits(0) below already pins \
             this; this declares the zero legitimate to GuardedMockServer too",
            |when, then| {
                when.method(POST).path("/v1/chat/completions").matches(|req| {
                    let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                    b.matches("\"role\":\"tool\"").count() == 0
                });
                then.status(200).json_body(chat_response_json(Some("should not be reached"), None, "stop", 100, 5));
            },
        );
        let turn2_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 3
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-mid-turn").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let make_call = |id: &str, offset: u32| ToolCall {
            id: id.to_string(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall {
                name: "read".into(),
                arguments: format!("{{\"path\":\"/workspace/x.txt\",\"offset\":{offset},\"limit\":1}}"),
            },
            extra_content: None,
        };
        let call1 = make_call("call_1", 1);
        let call2 = make_call("call_2", 2);
        let call3 = make_call("call_3", 3);
        let assistant_message = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![call1.clone(), call2.clone(), call3.clone()]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };

        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: vec![
                Message::system("test"),
                Message::user("read x.txt"),
                assistant_message,
                Message::tool_result("call_1", "read", "<call 1 result>"),
            ],
            turns: 1,
            total_completion_tokens: 20,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(vec![call2, call3]),
            pending_tool_calls_seq_base: 1,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", vec![], &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect("resumed dispatch returns Ok");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        original_turn1_mock.assert_hits(0);
        turn2_mock.assert_hits(1);

        let tool_results: Vec<&Message> =
            outcome.messages.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tool_results.len(), 3, "checkpoint's 1 + resumed 2 = 3, never 4");
        let call_1_results = tool_results
            .iter()
            .filter(|m| m.tool_call_id.as_deref() == Some("call_1"))
            .count();
        assert_eq!(call_1_results, 1, "call_1 must NOT be re-dispatched and re-appended");
        for id in ["call_2", "call_3"] {
            assert_eq!(
                tool_results.iter().filter(|m| m.tool_call_id.as_deref() == Some(id)).count(),
                1,
                "{id} must be dispatched exactly once during the resume catch-up pass"
            );
        }

        let final_mid_turn_checkpoint =
            checkpoint::read_checkpoint(&checkpoint::checkpoint_file_path(tmp.path())).unwrap();
        assert!(
            final_mid_turn_checkpoint.pending_tool_calls.is_none()
                || final_mid_turn_checkpoint.turns > 1,
            "either the last mid-turn checkpoint cleared pending_tool_calls, or a later \
             clean-boundary checkpoint (turns > 1) has already superseded it"
        );
    }

    /// The host has no `/workspace`, so a bash call that ran comes back as a
    /// spawn error, which is enough to tell "ran" from "surfaced": #3074.
    fn resume_with_pending_bash(tmp: &std::path::Path, head_started: bool) -> String {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;
        use httpmock::prelude::*;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");
        let server = crate::test_support::GuardedMockServer::start();
        let _next = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut traj = Trajectory::open(tmp);
        let call = ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall {
                name: "bash".into(),
                arguments: r#"{"command":"echo ran >> out.txt","timeout_seconds":5}"#.into(),
            },
            extra_content: None,
        };
        let assistant = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![call.clone()]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: vec![Message::system("test"), Message::user("append"), assistant],
            turns: 1,
            total_completion_tokens: 20,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(vec![call]),
            pending_tool_calls_seq_base: 0,
            pending_head_started: head_started,
            written_at_unix_ms: checkpoint::unix_ms(),
        };
        let outcome = run_with_sleeper(
            &client, &client, "test-model", vec![], &[Tool::Bash], &mut traj, false,
            &compaction::CompactionConfig::never_compact(),
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp, "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect("resumed dispatch returns Ok");
        outcome
            .messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("call_1"))
            .and_then(|m| m.content.clone())
            .expect("the model must get a tool result for call_1")
    }

    #[test]
    #[serial_test::serial]
    fn resume_surfaces_a_started_mutating_call_instead_of_replaying_it() {
        let tmp = tempfile::Builder::new().prefix("resume-started").tempdir().unwrap();
        let result = resume_with_pending_bash(tmp.path(), true);
        assert!(result.contains("interrupted") && result.contains("NOT re-run"), "{result}");
        assert!(!result.contains("spawning bash"), "the call must not have been executed: {result}");
    }

    #[test]
    #[serial_test::serial]
    fn resume_still_dispatches_a_pending_call_that_had_not_started() {
        let tmp = tempfile::Builder::new().prefix("resume-unstarted").tempdir().unwrap();
        let result = resume_with_pending_bash(tmp.path(), false);
        assert!(result.contains("spawning bash"), "an unstarted pending call runs on resume: {result}");
        assert!(!result.contains("interrupted"), "{result}");
    }

    /// Why the marker must be on disk before the tool runs: #3074.
    #[test]
    fn a_mutating_call_is_marked_started_before_it_is_dispatched() {
        let out_dir = tempfile::tempdir().unwrap();
        let call = ToolCall {
            id: "call_probe".into(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall { name: "bash".into(), arguments: "{}".into() },
            extra_content: None,
        };
        let pending = [call.clone()];
        let messages = [Message::system("test")];
        let start = checkpoint::ToolStart {
            out_dir: out_dir.path(),
            role_id: "test-role",
            messages: &messages,
            turns: 1,
            total_completion_tokens: 0,
            compactions: 0,
            pending: &pending,
            seq_base: 0,
        };
        let seen = std::cell::RefCell::new(None);
        let run = dispatch_marked(&start, &call, |name, _args| {
            *seen.borrow_mut() =
                checkpoint::read_checkpoint(&checkpoint::checkpoint_file_path(out_dir.path())).ok();
            crate::tools::ToolRun::text(format!("ran {name}"))
        });
        assert_eq!(run.result, "ran bash");
        let during = seen.into_inner().expect("a checkpoint existed while the tool ran");
        assert!(during.pending_head_started, "the marker must be set while the call runs");
        assert_eq!(during.pending_tool_calls.unwrap()[0].id, "call_probe");
    }

    /// Regression: #3074.
    #[test]
    #[serial_test::serial]
    fn a_surfaced_resume_call_is_recorded_as_not_run_not_as_success() {
        let tmp = tempfile::Builder::new().prefix("resume-outcome").tempdir().unwrap();
        let _ = resume_with_pending_bash(tmp.path(), true);
        let body = std::fs::read_to_string(darkmux_trajectory::trajectory_path(tmp.path())).unwrap();
        let completed: Vec<serde_json::Value> = body
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "tool.completed")
            .collect();
        assert_eq!(completed.len(), 1, "{body}");
        assert_eq!(completed[0]["ok"], serde_json::json!(false), "{}", completed[0]);
        assert_eq!(completed[0]["outcome"], "failed");
        assert!(
            completed[0]["failure_reason"].as_str().unwrap().contains("not re-run"),
            "{}",
            completed[0]
        );
    }

    /// Regression: #3074.
    #[test]
    #[serial_test::serial]
    fn the_live_loop_marks_a_mutating_call_started_before_it_runs() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;
        use httpmock::prelude::*;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");
        let server = crate::test_support::GuardedMockServer::start();
        let _turn2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").body_contains("\"role\":\"tool\"");
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 200, 10));
        });
        let _turn1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").body_contains("\"role\":\"user\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"true\"}" },
                }])),
                "tool_calls",
                100,
                10,
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("live-marker").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let seen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let observed = std::rc::Rc::clone(&seen);
        let out = tmp.path().to_path_buf();
        DISPATCH_OBSERVER.with(|o| {
            *o.borrow_mut() = Some(Box::new(move || {
                *observed.borrow_mut() =
                    checkpoint::read_checkpoint(&checkpoint::checkpoint_file_path(&out)).ok();
            }));
        });
        let outcome = run_with_sleeper(
            &client, &client, "test-model",
            vec![Message::system("test"), Message::user("run it")],
            &[Tool::Bash], &mut traj, false,
            &compaction::CompactionConfig::never_compact(),
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("two-turn dispatch returns Ok");
        DISPATCH_OBSERVER.with(|o| *o.borrow_mut() = None);
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        let during = seen.borrow_mut().take().expect("a checkpoint existed while the tool ran");
        assert!(during.pending_head_started, "the live site must mark the call started first");
        assert_eq!(during.pending_tool_calls.unwrap()[0].id, "call_1");
    }

    #[test]
    fn catch_up_dispatch_skips_a_started_head_and_marks_the_rest() {
        let out_dir = tempfile::tempdir().unwrap();
        let mk = |id: &str| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall { name: "bash".into(), arguments: "{}".into() },
            extra_content: None,
        };
        let pending = [mk("a"), mk("b")];
        let messages = [Message::system("test")];
        let start = |idx: usize| checkpoint::ToolStart {
            out_dir: out_dir.path(),
            role_id: "test-role",
            messages: &messages,
            turns: 1,
            total_completion_tokens: 0,
            compactions: 0,
            pending: &pending[idx..],
            seq_base: idx as u32,
        };
        let seed = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".into(),
            messages: messages.to_vec(),
            turns: 1,
            total_completion_tokens: 0,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(pending.to_vec()),
            pending_tool_calls_seq_base: 0,
            pending_head_started: true,
            written_at_unix_ms: 0,
        };
        let never = |_: &str, _: &str| -> crate::tools::ToolRun { panic!("a started head must not be dispatched") };
        let head = catch_up_dispatch(Some(&seed), 0, &start(0), &pending[0], never);
        assert!(head.interrupted);
        assert!(head.run.result.contains("NOT re-run"), "{}", head.run.result);
        assert!(
            !checkpoint::checkpoint_file_path(out_dir.path()).exists(),
            "a surfaced call is not dispatched, so it is not marked again"
        );
        let second = catch_up_dispatch(Some(&seed), 1, &start(1), &pending[1], |_, _| {
            let during =
                checkpoint::read_checkpoint(&checkpoint::checkpoint_file_path(out_dir.path())).unwrap();
            assert!(during.pending_head_started && during.pending_tool_calls_seq_base == 1);
            crate::tools::ToolRun::text("ran".into())
        });
        assert!(!second.interrupted);
        assert_eq!(second.run.result, "ran");
    }

    #[test]
    #[serial_test::serial]
    fn resume_catch_up_preserves_tool_seq_continuity_in_trajectory() {
        // Regression: #2114 (resumed `tool_seq` restarted at 0).
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;
        use httpmock::prelude::*;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        let _turn2_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 3
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-tool-seq").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let make_call = |id: &str, offset: u32| ToolCall {
            id: id.to_string(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall {
                name: "read".into(),
                arguments: format!("{{\"path\":\"/workspace/x.txt\",\"offset\":{offset},\"limit\":1}}"),
            },
            extra_content: None,
        };
        let call1 = make_call("call_1", 1);
        let call2 = make_call("call_2", 2);
        let call3 = make_call("call_3", 3);
        let assistant_message = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![call1.clone(), call2.clone(), call3.clone()]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };

        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: vec![
                Message::system("test"),
                Message::user("read x.txt"),
                assistant_message,
                Message::tool_result("call_1", "read", "<call 1 result>"),
            ],
            turns: 1,
            total_completion_tokens: 20,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(vec![call2, call3]),
            pending_tool_calls_seq_base: 1,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", vec![], &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect("resumed dispatch returns Ok");
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);

        drop(traj);
        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let body = std::fs::read_to_string(&traj_file).unwrap();
        let tool_completed_events: Vec<serde_json::Value> = body
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|v: &serde_json::Value| v["type"] == "tool.completed")
            .collect();
        assert_eq!(
            tool_completed_events.len(),
            2,
            "exactly the two catch-up-dispatched calls (call_1's tool.completed was logged \
             by the ORIGINAL process, not this resumed one)"
        );
        assert_eq!(
            tool_completed_events[0]["tool_seq"], 1,
            "call_2 (index 1 of the original 3-call turn) must log as tool_seq 1, not 0"
        );
        assert_eq!(
            tool_completed_events[1]["tool_seq"], 2,
            "call_3 (index 2 of the original 3-call turn) must log as tool_seq 2"
        );
    }

    /// Regression: #2114 (the catch-up pass dispatched before honoring a pause).
    struct AssertNoToolDispatchedWhileParkedSleeper {
        calls: std::cell::RefCell<u32>,
        out_dir: std::path::PathBuf,
    }
    impl TurnSleeper for AssertNoToolDispatchedWhileParkedSleeper {
        fn sleep(&self, _ms: u64) {
            let mut calls = self.calls.borrow_mut();
            *calls += 1;
            if *calls == 1 {
                let traj_path = self.out_dir.join(".darkmux-runtime").join("trajectory.jsonl");
                if let Ok(body) = std::fs::read_to_string(&traj_path) {
                    assert!(
                        !body.contains("\"type\":\"tool.completed\""),
                        "(#2114 finding N7) a tool was dispatched before the pace pause was \
                         honored: {body}"
                    );
                }
                std::fs::write(pace::pace_file_path(&self.out_dir), r#"{"pause": false}"#).unwrap();
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn resume_catch_up_honors_pace_before_dispatching_the_first_pending_call() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;
        use httpmock::prelude::*;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        let _turn2_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-pace-first").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let make_call = |id: &str, offset: u32| ToolCall {
            id: id.to_string(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall {
                name: "read".into(),
                arguments: format!("{{\"path\":\"/workspace/x.txt\",\"offset\":{offset},\"limit\":1}}"),
            },
            extra_content: None,
        };
        let call1 = make_call("call_1", 1);
        let call2 = make_call("call_2", 2);
        let assistant_message = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![call1.clone(), call2.clone()]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };

        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: vec![
                Message::system("test"),
                Message::user("read x.txt"),
                assistant_message,
                Message::tool_result("call_1", "read", "<call 1 result>"),
            ],
            turns: 1,
            total_completion_tokens: 20,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(vec![call2]),
            pending_tool_calls_seq_base: 1,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        std::fs::write(
            pace::pace_file_path(tmp.path()),
            r#"{"pause": true, "reason": "thermal"}"#,
        )
        .unwrap();

        let sleeper = AssertNoToolDispatchedWhileParkedSleeper {
            calls: std::cell::RefCell::new(0),
            out_dir: tmp.path().to_path_buf(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", vec![], &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &sleeper,
        )
        .expect("resumed dispatch returns Ok even though it paused before catch-up");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(*sleeper.calls.borrow(), 1, "sanity: the sleeper's assertion actually ran");
    }

    #[test]
    #[serial_test::serial]
    fn resume_catch_up_appends_an_oversized_result_whole() {
        // A resumed result enters whole, so every engine's prompt cache stays valid: #3202.
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;
        use httpmock::prelude::*;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let server = crate::test_support::GuardedMockServer::start();
        let expects_whole_body_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.contains(&"X".repeat(6_000)) && !b.contains(crate::tool_result_prune::TOOL_RESULT_TRIM_MARKER_SENTINEL)
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 100, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-trim").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Echo];
        let cfg = compaction::CompactionConfig::never_compact();

        let echo_call = |id: &str, text: &str| ToolCall {
            id: id.to_string(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall {
                name: "echo".into(),
                arguments: serde_json::json!({ "text": text }).to_string(),
            },
            extra_content: None,
        };
        let small = echo_call("call_small", "small");
        let big = echo_call("call_big", &"X".repeat(6_000));
        let assistant_turn = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![small.clone(), big.clone()]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };

        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: vec![
                Message::system("test"),
                Message::user("echo twice"),
                assistant_turn,
                Message::tool_result("call_small", "echo", "small"),
            ],
            turns: 1,
            total_completion_tokens: 20,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(vec![big]),
            pending_tool_calls_seq_base: 1,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", vec![], &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect("resumed dispatch returns Ok");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        expects_whole_body_mock.assert_hits(1);
    }

    #[test]
    #[serial_test::serial]
    fn a_three_turn_dispatch_never_rests_when_turn_delay_is_zero() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS"); // unset → 0 default

        let server = crate::test_support::GuardedMockServer::start();
        register_three_turn_tool_then_stop_script(&server);

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("turn-delay-0").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();
        let sleeper = RecordingSleeper::default();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &sleeper,
        )
        .expect("3-turn scripted dispatch returns Ok");

        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 3, "sanity: still three turns");
        assert!(sleeper.calls.borrow().is_empty(), "delay=0 must never sleep");
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 0);
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 0);
        assert_eq!(
            outcome.turn_delay_effective_ms, 0,
            "(#2094 finding 8) known and zero, even though this dispatch never rested"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_one_turn_dispatch_never_rests() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;
        use httpmock::prelude::*;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::set_var("DARKMUX_TURN_DELAY_MS", "500");

        let server = crate::test_support::GuardedMockServer::start();
        let _m = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 50, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("turn-delay-1turn").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("hi")];
        let tools: [Tool; 0] = [];
        let cfg = compaction::CompactionConfig::never_compact();
        let sleeper = RecordingSleeper::default();

        run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &sleeper,
        )
        .expect("single-turn dispatch returns Ok");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1);
        assert!(
            sleeper.calls.borrow().is_empty(),
            "a single turn has no prior turn to rest AFTER — never before the first request"
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 0);
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 0);
    }

    /// A checkpoint continuation is not a turn boundary and must not rest: #2094.
    #[test]
    #[serial_test::serial]
    fn a_checkpoint_continuation_does_not_rest_a_second_time() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;
        use httpmock::prelude::*;

        const CONTINUATION_MARKER: &str = "TURN2-CHECKPOINT-CONTINUATION-MARKER";

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::set_var("DARKMUX_TURN_DELAY_MS", "500");

        let server = crate::test_support::GuardedMockServer::start();
        let tool_calls = serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":1}" },
        }]);
        // A closed think block, so turn 2 carries the reasoning bound: #2164.
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                Some("<think>brief</think>"),
                Some(tool_calls.clone()),
                "tool_calls",
                100,
                20,
            ));
        });
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 1 && !b.contains(CONTINUATION_MARKER)
            });
            then.status(200).json_body(chat_response_json(Some(CONTINUATION_MARKER), None, "length", 120, 40));
        });
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.contains(CONTINUATION_MARKER)
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 140, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("turn-delay-ckpt").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();
        let sleeper = RecordingSleeper::default();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, Some(40), Some(u32::MAX), None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &sleeper,
        )
        .expect("checkpoint-continuation scripted dispatch returns Ok");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 2, "sanity: two logical turns (the continuation is NOT a third)");
        assert_eq!(
            sleeper.calls.borrow().as_slice(),
            [500],
            "exactly ONE rest — between turn 1 and turn 2 — never a second one before \
             the checkpoint continuation call"
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_ms(), 500);
        assert_eq!(crate::trajectory::recorded(tmp.path()).rest_count(), 1);
    }


    /// The mock matches only `"max_tokens":4000`, so `.expect` is the assertion: #2171.
    #[test]
    #[serial_test::serial]
    fn generation_bound_caps_the_request_below_the_answer_bound() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"max_tokens":4000}"#);
            then.status(200).json_body(chat_response_json(
                Some("a plain non-reasoning answer, well under the generation cap"),
                None,
                "stop",
                100,
                3000,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("gen-cap-request").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("say hi")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(3), None, Some(10_000), None, Some(4000),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect(
            "the request must carry max_tokens=4000 (the generation interval) — an Err \
             here means the mock never matched, i.e. some OTHER value was sent (#2171)",
        );
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    }

    /// Regression: #2171.
    #[test]
    #[serial_test::serial]
    fn generation_bound_salvage_sends_no_reasoning_nudge() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("mid-prose reasoning-free narration that ran right up to the cap"),
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "length",
                100,
                3999,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("gen-cap-salvage").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(3), None, Some(10_000), None, Some(4000),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("generation-bound salvage must drive the loop forward, not Err (#2171)");
        assert!(crate::trajectory::recorded(tmp.path()).turns() >= 1);

        for m in &outcome.messages {
            if let Some(c) = &m.content {
                assert!(
                    !c.contains("Reduce reasoning length"),
                    "a generation-bound salvage must never queue the reasoning-reduction \
                     nudge — the model was never reasoning (#2171). Message: {c}"
                );
            }
        }
        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let salvaged: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("dispatch.per_turn_cap.salvaged"))
            .collect();
        assert!(!salvaged.is_empty(), "salvage record must exist — got trajectory:\n{raw}");
        let bound = &salvaged[0]["bound"];
        assert_eq!(
            bound["kind"], serde_json::json!("generation_checkpoint_interval"),
            "the salvage record must name generation_checkpoint_interval as the bound, got {bound:?}"
        );
        assert_eq!(
            bound["value"], serde_json::json!(4000),
            "the bound's value must be the generation interval (4000), not max_tokens_per_call              (10000) — got {bound:?}"
        );
    }


    fn sse(pieces: &[&str], finish: &str, completion_tokens: u32) -> String {
        let mut out = String::new();
        for p in pieces {
            let delta = serde_json::json!({"content": p});
            out.push_str(&format!(
                "data: {}\n\n",
                serde_json::json!({"id":"c","choices":[{"index":0,"delta":delta}]})
            ));
        }
        out.push_str(&format!(
            "data: {}\n\n",
            serde_json::json!({
                "id":"c",
                "choices":[{"index":0,"delta":{},"finish_reason":finish}],
                "usage":{"prompt_tokens":100,"completion_tokens":completion_tokens,
                         "total_tokens":100+completion_tokens}
            })
        ));
        out.push_str("data: [DONE]\n\n");
        out
    }

    /// The mock 404s on the old interval, so reverting the wire change fails this: #2836.
    #[test]
    #[serial_test::serial]
    fn a_streamed_call_carries_the_ceiling_on_the_wire_not_the_check_in_interval() {
        let server = crate::test_support::GuardedMockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"max_tokens":9000}"#);
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse(&["done"], "stop", 5));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("wire-ceiling").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run_with_sleeper(
            &client, &client, "m",
            vec![Message::system("s"), Message::user("go")],
            &[Tool::Read], &mut traj, /* streaming */ true, &cfg,
            Some(3), None,
            /* max_tokens_per_call  */ Some(9_000),
            /* reasoning interval   */ Some(1_000),
            /* generation interval  */ Some(1_000),
            None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect(
            "a streamed request must carry max_tokens=9000 (the ceiling); an Err here \
             means the check-in interval is still being enforced server-side (#2836)",
        );
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    }

    #[test]
    #[serial_test::serial]
    fn a_long_clean_stream_runs_to_completion_and_is_observed_for_free() {
        let words: Vec<String> = (0..1600).map(|i| format!("w{i} ")).collect();
        let total: usize = words.iter().map(|w| w.len()).sum();
        assert!(total > 8_000, "fixture must cross several boundaries");
        let pieces: Vec<&str> = words.iter().map(|s| s.as_str()).collect();
        let body = sse(&pieces, "stop", 2_000);
        let server = crate::test_support::GuardedMockServer::start();
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(body.clone());
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("clean-stream").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run_with_sleeper(
            &client, &client, "m",
            vec![Message::system("s"), Message::user("go")],
            &[Tool::Read], &mut traj, true, &cfg,
            Some(3), None, Some(9_000), Some(1_000), Some(1_000),
            None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a clean stream must complete");
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1, "one turn — no continuations, because nothing was cut");

        let traj_text =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"))
                .unwrap();
        assert!(
            !traj_text.contains("dispatch.checkpoint"),
            "a healthy turn must produce no check-in cut at all; got:\n{traj_text}"
        );
        let end: serde_json::Value = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "model.streaming.end")
            .expect("a streaming.end record");
        assert!(
            end["observations"].as_u64().unwrap_or(0) >= 2,
            "the runtime must actually have LOOKED, repeatedly, and said nothing; got {end}"
        );
        assert!(
            end["chars_per_token"].as_f64().unwrap_or(0.0) > 0.0,
            "the measured ratio must be stamped; got {end}"
        );
    }

    fn sse_reasoning(pieces: &[&str], finish: &str, completion_tokens: u32) -> String {
        let mut out = String::new();
        for p in pieces {
            out.push_str(&format!(
                "data: {}\n\n",
                serde_json::json!({"id":"c","choices":[{"index":0,
                    "delta":{"reasoning_content": p}}]})
            ));
        }
        out.push_str(&format!(
            "data: {}\n\n",
            serde_json::json!({
                "id":"c",
                "choices":[{"index":0,"delta":{},"finish_reason":finish}],
                "usage":{"prompt_tokens":100,"completion_tokens":completion_tokens,
                         "total_tokens":100+completion_tokens}
            })
        ));
        out.push_str("data: [DONE]\n\n");
        out
    }

    /// Regression: #2839 (a vacuous pass left the existing remedy unreachable).
    #[test]
    #[serial_test::serial]
    fn a_model_that_keeps_repeating_after_the_conclude_is_handed_off_not_spun() {
        let looped: String = "the same thing over and over ".repeat(400);
        let pieces: Vec<&str> = looped.split_inclusive(' ').collect();
        let body = sse_reasoning(&pieces, "stop", 2_000);
        let server = crate::test_support::GuardedMockServer::start();
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(body.clone());
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("handoff").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run_with_sleeper(
            &client, &client, "m",
            vec![Message::system("s"), Message::user("go")],
            &[Tool::Read], &mut traj, true, &cfg,
            Some(20), None, Some(9_000), Some(1_000), Some(1_000),
            None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a non-converging turn is handed off, never fatal");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
            "the handoff must name the REPETITION, not a budget that ran out \
             downstream of it",
        );

        let traj_text =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"))
                .unwrap();
        let checkpoints: Vec<serde_json::Value> = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "dispatch.checkpoint")
            .collect();
        assert_eq!(
            checkpoints.len(),
            2,
            "exactly two: the conclude, then the handoff. More than that is the \
             spin this fixes; the live failure produced seven. Got:\n{}",
            checkpoints.iter().map(|c| c.to_string()).collect::<Vec<_>>().join("\n")
        );
        assert_eq!(checkpoints[0]["verdict"], "conclude");
        assert_eq!(checkpoints[1]["verdict"], "conclude");
        for c in &checkpoints {
            assert!(
                c["judged_chars"].as_u64().unwrap_or(0) > 0,
                "and neither verdict may be a pass over nothing: {c}"
            );
        }
    }

    /// Why the calibration figure is absent on a tool-calling call: #2836.
    #[test]
    #[serial_test::serial]
    fn the_cadence_calibration_is_omitted_on_a_tool_calling_call() {
        let server = crate::test_support::GuardedMockServer::start();
        let call = serde_json::json!([{
            "index": 0, "id": "call_1", "type": "function",
            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\"}" },
        }]);
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":call}}]}),
            serde_json::json!({
                "id":"c",
                "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":10,"completion_tokens":40,"total_tokens":50}
            }),
        );
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(body.clone());
        });
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(sse(&["done"], "stop", 5));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("calib-omit").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        run_with_sleeper(
            &client, &client, "m",
            vec![Message::system("s"), Message::user("read x")],
            &[Tool::Read], &mut traj, true, &cfg,
            Some(3), None, Some(9_000), Some(1_000), Some(1_000),
            None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("the dispatch must complete");

        let traj_text =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"))
                .unwrap();
        let ends: Vec<serde_json::Value> = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "model.streaming.end")
            .collect();
        let tool_call_turn = ends
            .iter()
            .find(|v| v["tool_calls_count"].as_u64().unwrap_or(0) > 0)
            .expect("a tool-calling streaming.end record");
        assert!(
            tool_call_turn["chars_per_token"].is_null(),
            "a tool-calling call must carry NO calibration figure; got {tool_call_turn}"
        );
        let text_turn = ends
            .iter()
            .find(|v| v["tool_calls_count"].as_u64().unwrap_or(0) == 0)
            .expect("a text-only streaming.end record");
        assert!(
            text_turn["chars_per_token"].as_f64().unwrap_or(0.0) > 0.0,
            "a text-only call must still carry one; got {text_turn}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_degenerate_stream_is_ended_by_the_runtime_not_the_endpoint() {
        let looped: String = "the same thing over and over ".repeat(400);
        assert!(looped.len() > 8_000);
        let server = crate::test_support::GuardedMockServer::start();
        let pieces: Vec<&str> = looped.split_inclusive(' ').collect();
        let body = sse(&pieces, "stop", 2_000);
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(body.clone());
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("degen-stream").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run_with_sleeper(
            &client, &client, "m",
            vec![Message::system("s"), Message::user("go")],
            &[Tool::Read], &mut traj, true, &cfg,
            Some(3), None, Some(9_000), Some(1_000), Some(1_000),
            None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a degenerate turn must never be fatal to the dispatch");
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
        );

        let traj_text =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"))
                .unwrap();
        assert!(
            traj_text.contains("dispatch.checkpoint"),
            "the gate must have intervened on repeating output; got:\n{traj_text}"
        );
        assert!(
            !traj_text.contains("dispatch.tool_call.discarded"),
            "and it must not have destroyed anything doing it"
        );
        // Parsed per record: `"acted":true` is on every abort record too: #2887.
        let observation = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "dispatch.gate.observation" && v["degenerate"] == true)
            .expect("a degenerate observation record must exist");
        assert_eq!(observation["policy"], "conclude", "got {observation}");
        assert_eq!(
            observation["acted"], true,
            "the degenerate observation that led to the abort must say it \
             acted — under conclude it is the SAME moment as the abort \
             below; got {observation}"
        );
        let abort = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "dispatch.gate.abort")
            .expect("the stream gate itself must have aborted the call");
        assert_eq!(abort["policy"], "conclude", "got {abort}");
        assert_eq!(abort["acted"], true, "got {abort}");
    }

    #[test]
    #[serial_test::serial]
    fn a_runtime_cut_turn_counts_toward_the_cumulative_cap_and_is_marked_an_estimate() {
        let looped: String = "the same thing over and over ".repeat(400);
        let server = crate::test_support::GuardedMockServer::start();
        let mut pieces: Vec<&str> = vec!["<think>"];
        pieces.extend(looped.split_inclusive(' '));
        let body = sse(&pieces, "stop", 2_000);
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).header("content-type", "text/event-stream").body(body.clone());
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("cut-accounting").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run_with_sleeper(
            &client, &client, "m",
            vec![Message::system("s"), Message::user("go")],
            &[Tool::Read], &mut traj, true, &cfg,
            Some(5), Some(100), Some(9_000), Some(1_000), Some(1_000),
            None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a cut turn must never be fatal to the dispatch");
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CumulativeTokensExceeded),
            "the cut turn's tokens must reach the cumulative cap"
        );
        let text = std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl")).unwrap();
        let completed = text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "model.completed")
            .expect("a model.completed record for the cut turn");
        assert!(completed["usage"].is_null(), "the cut call has no reported usage; got {completed}");
        assert!(
            completed["completion_estimate"].as_u64().unwrap_or(0) > 100,
            "the runtime's estimate is recorded apart from usage; got {completed}"
        );
    }

    #[test]
    fn the_per_call_budget_line_names_what_it_knows_about_a_turns_tokens() {
        assert_eq!(completion_tokens_label(Some(7), None), "7 completion tokens");
        assert_eq!(completion_tokens_label(Some(7), Some(9)), "7 completion tokens");
        assert!(completion_tokens_label(None, Some(9)).contains("~9"));
        assert!(completion_tokens_label(None, Some(9)).contains("estimate"));
        assert!(completion_tokens_label(None, None).contains("not reported by the server"));
        assert!(!completion_tokens_label(None, None).contains("<unknown>"));
    }

    /// Why `record` must change nothing but whether the verdict is obeyed: #2846.
    #[test]
    #[serial_test::serial]
    fn record_policy_records_the_would_be_conclusion_without_acting() {
        let looped: String = "the same thing over and over ".repeat(400);
        let server = crate::test_support::GuardedMockServer::start();
        let pieces: Vec<&str> = looped.split_inclusive(' ').collect();
        let body = sse(&pieces, "stop", 2_000);
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(body.clone());
        });
        std::env::set_var("DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY", "record");
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("degen-record").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run_with_sleeper(
            &client, &client, "m",
            vec![Message::system("s"), Message::user("go")],
            &[Tool::Read], &mut traj, true, &cfg,
            Some(3), None, Some(9_000), Some(1_000), Some(1_000),
            None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        );
        std::env::remove_var("DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY");
        let outcome = outcome.expect("record must not make a degenerate turn fatal");

        let traj_text =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"))
                .unwrap();

        assert!(
            traj_text.contains("dispatch.gate.observation"),
            "observe must still MEASURE; a policy that records nothing is \
             indistinguishable from `off`; got:\n{traj_text}"
        );
        assert!(
            traj_text.contains("\"degenerate\":true"),
            "observe must record that the output WAS repeating, or the \
             counterfactual it exists to provide is not in the artifact; \
             got:\n{traj_text}"
        );
        assert_ne!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
            "record must not escalate the dispatch the way conclude does"
        );
        // Two gates; suppressing only the checkpoint one still cuts: #2846.
        assert!(
            !traj_text.contains("dispatch.gate.abort"),
            "observe must not let the STREAM gate abort either; the claim is \
             that only the verdict's EFFECT changes, and an aborted stream is \
             an effect; got:\n{traj_text}"
        );
        let observation = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "dispatch.gate.observation" && v["degenerate"] == true)
            .expect("a degenerate observation record must exist");
        assert_eq!(observation["policy"], "record", "got {observation}");
        assert_eq!(
            observation["acted"], false,
            "a degenerate observation under observe must say it did NOT \
             act — that is the entire point of the policy; got {observation}"
        );
    }

    /// `warn` measures like `record` and stamps `policy:"warn"` for the host: #2947.
    #[test]
    #[serial_test::serial]
    fn warn_policy_never_cuts_and_stamps_warn_for_the_host() {
        let looped: String = "the same thing over and over ".repeat(400);
        let server = crate::test_support::GuardedMockServer::start();
        let pieces: Vec<&str> = looped.split_inclusive(' ').collect();
        let body = sse(&pieces, "stop", 2_000);
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(body.clone());
        });
        std::env::set_var("DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY", "warn");
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("degen-warn").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run_with_sleeper(
            &client, &client, "m",
            vec![Message::system("s"), Message::user("go")],
            &[Tool::Read], &mut traj, true, &cfg,
            Some(3), None, Some(9_000), Some(1_000), Some(1_000),
            None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", None, &RealSleeper,
        );
        std::env::remove_var("DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY");
        let outcome = outcome.expect("record must not make a degenerate turn fatal");

        let traj_text =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"))
                .unwrap();

        assert!(
            traj_text.contains("dispatch.gate.observation"),
            "observe must still MEASURE; a policy that records nothing is \
             indistinguishable from `off`; got:\n{traj_text}"
        );
        assert!(
            traj_text.contains("\"degenerate\":true"),
            "observe must record that the output WAS repeating, or the \
             counterfactual it exists to provide is not in the artifact; \
             got:\n{traj_text}"
        );
        assert_ne!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
            "record must not escalate the dispatch the way conclude does"
        );
        assert!(
            !traj_text.contains("dispatch.gate.abort"),
            "observe must not let the STREAM gate abort either; the claim is \
             that only the verdict's EFFECT changes, and an aborted stream is \
             an effect; got:\n{traj_text}"
        );
        let observation = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "dispatch.gate.observation" && v["degenerate"] == true)
            .expect("a degenerate observation record must exist");
        assert_eq!(observation["policy"], "warn", "got {observation}");
        assert_eq!(
            observation["acted"], false,
            "a degenerate observation under observe must say it did NOT \
             act — that is the entire point of the policy; got {observation}"
        );
    }

    /// The discarded call must be recorded; its survival is not asserted: #2836.
    #[test]
    #[serial_test::serial]
    fn a_tool_call_the_checkpoint_cut_in_half_is_recorded_as_discarded() {
        let server = crate::test_support::GuardedMockServer::start();
        let half_written = serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "edit", "arguments": "{\"path\":\"/workspace/te" },
        }]);
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                !b.contains("<think>rewrite the test file")
            });
            then.status(200).json_body(chat_response_json(
                Some("<think>rewrite the test file"),
                Some(half_written.clone()),
                "length",
                100,
                3999,
            ));
        });
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.contains("<think>rewrite the test file")
            });
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 120, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("discard-record").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("edit the test file")];
        let tools = [Tool::Read, Tool::Edit];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(3), None, None, None, None,
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("the dispatch itself must survive the discard");
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);

        let traj_text =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"))
                .unwrap();
        let discarded: Vec<serde_json::Value> = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "dispatch.tool_call.discarded")
            .collect();
        assert_eq!(
            discarded.len(),
            1,
            "the destroyed call must leave exactly one record; trajectory was:\n{traj_text}"
        );
        let rec = &discarded[0];
        assert_eq!(rec["name"], "edit", "the record must name the tool that was lost");
        assert_eq!(
            rec["arguments_chars"], 22,
            "the record must say how much of the call had been written when the cut landed"
        );
        assert_eq!(
            rec["cut"], "server_length",
            "and who cut it — the seam Stage 1 changes to a runtime abort"
        );
        // Why: #2963.
        let completed: Vec<serde_json::Value> = traj_text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "model.completed" && v["tool_calls"].is_array())
            .collect();
        assert_eq!(completed[0]["tool_calls"][0]["name"], "edit");
        assert_eq!(completed[0]["tool_calls"][0]["runs"], false, "a discarded call is marked not to run: {}", completed[0]);
        assert!(!traj_text.contains("\"type\":\"tool.completed\""), "and nothing ran");
    }

    /// Why: #2963.
    #[test]
    #[serial_test::serial]
    fn model_completed_marks_the_calls_that_will_not_run() {
        let server = crate::test_support::GuardedMockServer::start();
        let calls = serde_json::json!([
            { "id": "c1", "type": "function", "function": { "name": "write", "arguments": "{\"path\":\"/workspace/src/x.rs\",\"content\":\"x\"}" } },
            { "id": "c2", "type": "function", "function": { "name": "read", "arguments": "{\"path\":\"/workspace/src/y.rs\",\"offset\":1,\"limit\":1}" } },
            { "id": "c3", "type": "function", "function": { "name": "frobnicate", "arguments": "{}" } },
        ]);
        let _turn1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(None, Some(calls.clone()), "tool_calls", 100, 20));
        });
        let _turn2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() > 0
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 150, 10));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("runs-marks").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read-only task")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(5), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("refused calls must not error the dispatch");
        assert!(matches!(outcome.terminal_reason, TerminalReason::Stop));

        let raw = std::fs::read_to_string(tmp.path().join(".darkmux-runtime/trajectory.jsonl")).unwrap();
        let events: Vec<serde_json::Value> = raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let completed = events.iter().find(|v| v["type"] == "model.completed" && v["tool_calls"].is_array()).expect("turn 1's record");
        let marks: Vec<(String, Option<bool>)> = completed["tool_calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["name"].as_str().unwrap().to_string(), c.get("runs").map(|r| r.as_bool().unwrap())))
            .collect();
        assert_eq!(
            marks,
            vec![("write".into(), Some(false)), ("read".into(), None), ("frobnicate".into(), Some(false))],
            "only the granted call is left unmarked: {completed}"
        );
        let ran: Vec<&str> = events.iter().filter(|v| v["type"] == "tool.completed").map(|v| v["tool_name"].as_str().unwrap()).collect();
        assert_eq!(ran, vec!["read"], "the calls that run are exactly the unmarked ones");
    }

    /// Why: #2963.
    #[test]
    #[serial_test::serial]
    fn model_completed_marks_a_call_the_cut_left_malformed() {
        let server = crate::test_support::GuardedMockServer::start();
        let calls = serde_json::json!([
            { "id": "c1", "type": "function", "function": { "name": "read", "arguments": "{\"path\":\"/workspace/src/y.rs\",\"offset\":1,\"limit\":1}" } },
            { "id": "c2", "type": "function", "function": { "name": "edit", "arguments": "{\"path\":\"/workspace/te" } },
        ]);
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(None, Some(calls.clone()), "length", 100, 3999));
        });
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() > 0
            });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 150, 10));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("runs-salvage").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("edit it")];
        let tools = [Tool::Read, Tool::Edit];
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(3), None, None, None, None,
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("the salvage must drive the loop");
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);

        let raw = std::fs::read_to_string(tmp.path().join(".darkmux-runtime/trajectory.jsonl")).unwrap();
        let events: Vec<serde_json::Value> = raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert!(events.iter().any(|v| v["type"] == "dispatch.per_turn_cap.salvaged"), "the salvage fired: {raw}");
        let completed = events.iter().find(|v| v["type"] == "model.completed" && v["tool_calls"].is_array()).expect("the cut call's record");
        assert!(completed["tool_calls"][0].get("runs").is_none(), "the well-formed call runs: {completed}");
        assert_eq!(completed["tool_calls"][1]["runs"], false, "the call the cut left malformed does not: {completed}");
        let ran: Vec<&str> = events.iter().filter(|v| v["type"] == "tool.completed").map(|v| v["tool_name"].as_str().unwrap()).collect();
        assert_eq!(ran, vec!["read"]);
    }

    /// Regression: #2166 (bound priority: reasoning, generation, answer), #2171.
    #[test]
    #[serial_test::serial]
    fn reasoning_bound_still_wins_over_the_generation_default() {
        let server = crate::test_support::GuardedMockServer::start();
        let tool_calls = serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":1}" },
        }]);
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                Some("<think>brief</think>"),
                Some(tool_calls.clone()),
                "tool_calls",
                100,
                20,
            ));
        });
        server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"max_tokens":1000}"#)
                .matches(|req| {
                    let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                    b.matches("\"role\":\"tool\"").count() == 1
                });
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 120, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("reasoning-wins").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(3), None, None, None, None,
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect(
            "turn 2's first call must carry max_tokens=1000 (the reasoning interval) — an \
             Err here means it carried the generation default instead (#2171 regression)",
        );
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 2);
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn a_turn_whose_continuations_fill_the_context_window_escalates() {
        let block: String = (0..8100).map(|i| format!("w{i} ")).collect();
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(Some(&block), None, "length", 100, 999));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("turn-continuations").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("think forever")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig { context_window: Some(2500), ..compaction::CompactionConfig::never_compact() };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, Some(100_000), None, Some(1000),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("window exhaustion is a clean EscalationTriggered outcome, not an Err (#3074)");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::TurnContinuationsExhausted),
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1, "every hit continues the SAME turn");
    }

    #[test]
    #[serial_test::serial]
    fn a_turn_whose_continuations_stay_under_the_context_window_continues() {
        const MARK: &str = "PARTIAL-UNDER-WINDOW";
        let block: String = std::iter::once(format!("{MARK} ")).chain((0..8100).map(|i| format!("w{i} "))).collect();
        fn carries_mark(req: &httpmock::prelude::HttpMockRequest) -> bool {
            req.body.as_ref().is_some_and(|v| String::from_utf8_lossy(v).contains(MARK))
        }
        let server = crate::test_support::GuardedMockServer::start();
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| !carries_mark(req));
            then.status(200).json_body(chat_response_json(Some(&block), None, "length", 100, 999));
        });
        server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(carries_mark);
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 100, 5));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("turn-continuations-under").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("think a while")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig { context_window: Some(2500), ..compaction::CompactionConfig::never_compact() };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, Some(100_000), None, Some(1000),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a turn under the window completes");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::Stop,
            "999 of a 2500-token window is not full: the continuation must be sent"
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1, "the continuation is the SAME turn");
    }

    #[test]
    fn turn_fills_window_at_exactly_the_window_and_never_without_one() {
        assert!(!turn_fills_window(Some(2500), 2499));
        assert!(turn_fills_window(Some(2500), 2500));
        assert!(turn_fills_window(Some(2500), 2501));
        assert!(!turn_fills_window(None, u32::MAX));
    }

    /// Why: #3679.
    #[test]
    #[serial_test::serial]
    fn an_endpoint_refusing_an_unfittable_request_errs_with_darkmuxs_reason() {
        let run = |brief_bytes: usize| -> String {
            let server = crate::test_support::GuardedMockServer::start();
            server.mock(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(400).json_body(serde_json::json!({"error": "The number of tokens to keep from the initial prompt is greater than the context length."}));
            });
            let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
            let tmp = tempfile::Builder::new().prefix("unfit-reason").tempdir().unwrap();
            let mut traj = Trajectory::open(tmp.path());
            let initial = vec![Message::system("test"), Message::user("word ".repeat(brief_bytes / 5))];
            let cfg = compaction::CompactionConfig { context_window: Some(32_000), ..compaction::CompactionConfig::never_compact() };
            let err = run_with_sleeper(
                &client, &client, "test-model", initial, &[Tool::Read], &mut traj, false, &cfg,
                Some(5), None, Some(4_096), None, None,
                None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
            )
            .expect_err("the endpoint refuses");
            format!("{err:#}")
        };
        let unfit = run(240_000);
        assert!(unfit.starts_with("this request was estimated at ~"), "darkmux's reason leads: {unfit}");
        assert!(unfit.contains("32000-token window") && unfit.contains("(#3679)"), "{unfit}");
        assert!(unfit.contains("greater than the context length"), "the endpoint's own words survive: {unfit}");
        assert!(unfit.contains("if the endpoint refused it as too long"), "the advice is conditional: {unfit}");
        let fitting = run(1_000);
        assert!(!fitting.contains("#3679"), "a fitting request's error is the endpoint's own: {fitting}");
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn a_reasoning_turn_whose_continuations_fill_the_context_window_escalates() {
        let block: String = (0..8100).map(|i| format!("w{i} ")).collect();
        let server = crate::test_support::GuardedMockServer::start();
        let mut body = chat_response_json(Some(""), None, "length", 100, 999);
        body["choices"][0]["message"]["reasoning_content"] = serde_json::json!(block);
        // Later calls are refused, so a missing bound errors instead of looping.
        static CUT_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        CUT_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        server.mock(move |when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|_| CUT_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 12);
            then.status(200).json_body(body.clone());
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("turn-continuations-reasoning").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("think forever")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig { context_window: Some(2500), ..compaction::CompactionConfig::never_compact() };

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, Some(100_000), None, Some(1000),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("window exhaustion is a clean EscalationTriggered outcome, not an Err (#3074)");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::TurnContinuationsExhausted),
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1, "every hit continues the SAME turn");
    }

    /// The budget floor `max(4, ratio)` governs (#2171); why five records and a
    /// non-periodic fixture: #2633.
    #[test]
    #[serial_test::serial]
    fn generation_checkpoint_budget_exhausts_at_the_floor_not_the_naive_ratio() {
        let block: String = (0..8100).map(|i| format!("w{i} ")).collect();
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some(&block),
                None,
                "length",
                100,
                999,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("gen-budget-exhaust").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("write forever")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, Some(2000), None, Some(1000),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("budget exhaustion is a clean EscalationTriggered outcome, not an Err (#2171)");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::GenerationCheckpointBudgetExhausted),
            "exceeding the generation-continuation budget must name the reason, not loop \
             forever or fall through to MaxTurns"
        );
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 1,
            "every hit is a continuation of the SAME logical turn — turns must not move"
        );
        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory written");
        let checkpoint_count = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["type"] == "dispatch.checkpoint")
            .count();
        assert_eq!(
            checkpoint_count, 5,
            "the floor (max(4, 2000/1000)=4), not the naive ratio (2), must govern — \
             4 successful continuations, then the 5th draws the last of the budget and \
             stops the turn. All 5 are judged and recorded (#2633): the exhausting call \
             is a checkpoint like any other, and dropping its record hid the very ratio \
             an operator needs to tell a runaway from a loop"
        );
        // Must be stopped by the budget, not the gate: #2633.
        let fifth = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["type"] == "dispatch.checkpoint")
            .find(|e| e["checkpoint"] == serde_json::json!(5))
            .expect("a checkpoint 5 record must exist");
        assert_eq!(
            fifth["verdict"],
            serde_json::json!("continue"),
            "checkpoint 5's slice must read CLEAN (one 8100-token period is wider than \
             the 8000-token judged tail, so every window is distinct) — a `conclude` \
             here means the fixture is no longer testing the budget, got {fifth:?}"
        );
    }

    // `TurnAccum` tested directly: the loop cannot reach its leaking states: #1221.

    /// Regression: #2836 (the judge read an empty region).
    #[test]
    fn the_judge_is_never_handed_an_empty_region_while_the_other_one_has_text() {
        let mut turn = TurnAccum::default();
        turn.absorb("reasoning that arrives on the separate field", "");
        assert!(!turn.carried().is_empty(), "precondition: the thought is judged");

        turn.close_thought();

        turn.absorb(" and keeps going on the separate field", "");
        assert!(
            !turn.carried().is_empty(),
            "after concluding, a reasoning-only model must still be judged on \
             SOMETHING — an empty slice makes every later verdict vacuous"
        );
    }

    #[test]
    fn a_closed_thought_with_a_real_answer_is_judged_on_the_answer() {
        let mut turn = TurnAccum::default();
        turn.absorb("some reasoning", "");
        turn.close_thought();
        turn.absorb("", "the actual answer text");
        assert_eq!(
            turn.carried(),
            "the actual answer text",
            "the answer region wins whenever it has content"
        );
    }

    #[test]
    fn a_superseded_turns_banked_work_is_pending_only_until_the_turn_ends() {
        let mut messages = vec![Message::system("s"), Message::user("u")];
        let mut turn = TurnAccum::default();
        turn.absorb("", "banked answer");
        turn.hand_back(&mut messages);
        turn.supersede(&mut messages);
        assert_eq!(messages.len(), 2, "the prefill message is gone");
        assert_eq!(turn.pending_answer().as_deref(), Some("banked answer"), "the regions are the turn's banked work");

        turn.begin(&mut messages);
        turn.absorb("", "a new turn's first slice");
        assert_eq!(turn.pending_answer(), None, "a new turn starts with nothing banked");
    }

    #[test]
    fn a_new_turn_takes_the_previous_turns_prefill_with_it() {
        let mut messages = vec![Message::system("s"), Message::user("u")];
        let mut turn = TurnAccum::default();
        turn.absorb("thinking hard", "");
        turn.hand_back(&mut messages);
        assert_eq!(messages.len(), 3, "the prefill was pushed");
        assert!(turn.has_prefill());

        turn.begin(&mut messages);
        assert!(!turn.has_prefill(), "the index was cleared");
        assert_eq!(
            messages.len(),
            2,
            "...and so was the MESSAGE — an orphan here becomes the deliverable"
        );
        assert!(
            !messages.iter().any(|m| m
                .content
                .as_deref()
                .unwrap_or("")
                .contains("thinking hard")),
            "the previous turn's scratch work must not survive into the next turn"
        );
    }

    #[test]
    fn each_checkpoint_replaces_the_previous_prefill() {
        let mut messages = vec![Message::system("s"), Message::user("u")];
        let mut turn = TurnAccum::default();
        for slice in ["first ", "second ", "third "] {
            turn.absorb(slice, "");
            turn.hand_back(&mut messages);
        }
        let assistants: Vec<_> = messages.iter().filter(|m| m.role == "assistant").collect();
        assert_eq!(assistants.len(), 1, "one growing message, not a chain");
        let body = assistants[0].content.as_deref().unwrap_or("");
        assert!(
            body.contains("first ") && body.contains("second ") && body.contains("third "),
            "the prefill carries the WHOLE thought, not the newest slice — got {body:?}"
        );
        assert_eq!(
            body.matches(crate::budget_request::THINK_OPEN.trim()).count(),
            1,
            "exactly one opener around the accumulation — got {body:?}"
        );
    }

    #[test]
    fn a_closed_thought_routes_every_later_slice_to_the_answer() {
        let mut turn = TurnAccum::default();
        turn.absorb("", "<think>\nreasoning");
        assert!(turn.writing_thought(), "an unclosed inline think is the thought");
        turn.close_thought();

        turn.absorb("", "<think>\nthe model re-opened one");
        assert!(
            turn.answer.contains("the model re-opened one"),
            "post-close text is ANSWER text however it is marked up — answer={:?}",
            turn.answer
        );
        assert!(
            !turn.thought.contains("the model re-opened one"),
            "a closed thought must not reopen — thought={:?}",
            turn.thought
        );
        assert!(turn.in_answer_region(), "and the answer bound applies from here");
    }

    /// Regression: #1221 (a never-closed thought delivered only its last slice).
    #[test]
    fn a_turn_that_never_closed_its_thought_still_delivers_its_work() {
        let mut messages = vec![Message::user("u")];
        let mut turn = TurnAccum::default();
        turn.absorb("EARLY-REASONING ", "");
        turn.absorb("", "MIDDLE-WORK ");
        turn.absorb("", "MORE-WORK ");
        turn.hand_back(&mut messages);

        let mut final_msg = Message::assistant("FINAL-SLICE");
        turn.fold(&mut messages, &mut final_msg);
        let delivered = final_msg.content.as_deref().unwrap_or("");
        assert!(
            delivered.contains("MIDDLE-WORK") && delivered.contains("MORE-WORK"),
            "the whole turn's work must reach the operator, not just the last \
             slice — got {delivered:?}"
        );
        assert!(
            delivered.contains("FINAL-SLICE"),
            "...including the concluding call — got {delivered:?}"
        );
        assert!(
            !delivered.contains("<think>"),
            "and it is TEXT, not markup — got {delivered:?}"
        );
    }

    #[test]
    fn a_closed_thought_is_scratch_and_never_reaches_the_deliverable() {
        let mut messages = vec![Message::user("u")];
        let mut turn = TurnAccum::default();
        turn.absorb("PRIVATE-SCRATCH ", "");
        turn.close_thought();
        turn.absorb("", "the real answer ");
        turn.hand_back(&mut messages);

        let mut final_msg = Message::assistant("and its end");
        turn.fold(&mut messages, &mut final_msg);
        let delivered = final_msg.content.as_deref().unwrap_or("");
        assert_eq!(delivered, "the real answer and its end");
        assert!(!delivered.contains("PRIVATE-SCRATCH"));
    }

    #[test]
    fn post_close_reasoning_is_carried_back_but_never_delivered() {
        let mut messages = vec![Message::user("u")];
        let mut turn = TurnAccum::default();
        turn.absorb("first thoughts ", "");
        turn.close_thought();
        turn.absorb("MORE-SCRATCH ", "the answer");

        assert!(
            turn.thought.contains("MORE-SCRATCH"),
            "post-close reasoning must still be carried back — thought={:?}",
            turn.thought
        );
        assert!(
            !turn.answer.contains("MORE-SCRATCH"),
            "...but it is NOT the deliverable — answer={:?}",
            turn.answer
        );
        turn.hand_back(&mut messages);
        let body = messages.last().unwrap().content.as_deref().unwrap_or("");
        assert!(
            body.contains("MORE-SCRATCH"),
            "the prefill carries it so the model does not re-derive it — got {body:?}"
        );
        let close = crate::budget_request::THINK_CLOSE.trim();
        assert!(
            body.find("MORE-SCRATCH").unwrap() < body.find(close).unwrap(),
            "and it sits INSIDE the closed block — got {body:?}"
        );
    }

    #[test]
    fn an_answer_that_quotes_the_delimiter_is_not_mistaken_for_reasoning() {
        let mut turn = TurnAccum::default();
        turn.absorb(
            "",
            "The runtime prefixes `<think>` to the accumulation before handing it back.",
        );
        assert!(
            !turn.is_reasoning,
            "quoting the delimiter mid-sentence is not thinking — thought={:?}",
            turn.thought
        );
        assert!(
            turn.answer.contains("prefixes"),
            "the quoting text is the ANSWER — answer={:?}",
            turn.answer
        );
    }

    #[test]
    fn a_later_inline_slice_cannot_strip_the_openers_from_an_earlier_one() {
        let mut messages = vec![Message::user("u")];
        let mut turn = TurnAccum::default();
        turn.absorb("started in the reasoning field ", "");
        turn.absorb("", "<think>\nand continued inline");
        turn.hand_back(&mut messages);
        let body = messages.last().unwrap().content.as_deref().unwrap_or("");
        assert!(
            body.starts_with(crate::budget_request::THINK_OPEN),
            "an accumulation that began WITHOUT its own opener still needs one — got {body:?}"
        );
    }

    #[test]
    fn the_deliverable_is_stripped_only_when_it_leads_with_markup() {
        assert_eq!(
            as_deliverable_text("<think>\nscratch work\n</think>\n"),
            "scratch work"
        );
        let quoting = "The opener is `<think>` and the closer is `</think>`.";
        assert_eq!(
            as_deliverable_text(quoting),
            quoting,
            "a quoting answer is handed over verbatim"
        );
    }

    #[test]
    fn folding_prefers_the_answer_region_and_takes_the_prefill_with_it() {
        let mut messages = vec![Message::user("u")];
        let mut turn = TurnAccum::default();
        turn.absorb("scratch reasoning ", "");
        turn.close_thought();
        turn.absorb("", "the answer so far ");
        turn.hand_back(&mut messages);
        assert_eq!(messages.len(), 2);

        let mut final_msg = Message::assistant("and its conclusion");
        turn.fold(&mut messages, &mut final_msg);
        assert_eq!(
            final_msg.content.as_deref(),
            Some("the answer so far and its conclusion"),
            "the deliverable is the ANSWER region plus this call, never the scratch work"
        );
        assert_eq!(messages.len(), 1, "the prefill went with the fold");
        assert!(!turn.has_prefill());
        assert!(
            turn.pending_answer().is_none(),
            "nothing left to override once folded"
        );
    }
    use crate::lmstudio::{FunctionCall, ToolCall};

    #[test]
    fn resolve_finish_reason_tool_presence_beats_stop() {
        assert_eq!(resolve_finish_reason("stop", true, false), "tool_calls");
        assert_eq!(resolve_finish_reason("stop", false, false), "stop");
        assert_eq!(resolve_finish_reason("tool_calls", true, false), "tool_calls");
        assert_eq!(resolve_finish_reason("length", false, false), "length");
        assert_eq!(resolve_finish_reason("length", true, true), "tool_calls");
        assert_eq!(resolve_finish_reason("length", true, false), "length");
    }


    use crate::compaction::{CompactionMetadata, CurrentTruth, StructuredCompactionOutput};

    fn dummy_structured_output(generation: u32) -> StructuredCompactionOutput {
        StructuredCompactionOutput {
            objective: "test obj".into(),
            current_truth: CurrentTruth::default(),
            compaction_metadata: CompactionMetadata {
                schema_version: "0.1".into(),
                generation,
                source_message_count: 5,
            truncation_patched: None,
            lexically_repaired: None,
            turns_used: None,
            max_turns: None,
            cumulative_completion_tokens_used: None,
            max_cumulative_completion_tokens: None,
            max_tokens_per_call: None,
            },
            completed_decisions: None,
            errors_to_preserve: None,
            next_concrete_actions: None,
            verify_criteria: None,
            phase_id: None,
        }
    }


    #[test]
    fn frozen_prompt_turns_increments_only_on_identical_count() {
        assert_eq!(update_frozen_prompt_turns(None, 1000, 0), 0);
        assert_eq!(update_frozen_prompt_turns(Some(1000), 1200, 0), 0);
        assert_eq!(update_frozen_prompt_turns(Some(1000), 1200, 5), 0);
        assert_eq!(update_frozen_prompt_turns(Some(1200), 600, 5), 0);
        assert_eq!(update_frozen_prompt_turns(Some(48109), 48109, 0), 1);
        assert_eq!(update_frozen_prompt_turns(Some(48109), 48109, 2), 3);
    }

    #[test]
    fn frozen_prompt_turns_crosses_stale_threshold_after_repeated_freeze() {
        let frozen = 48109u32;
        let mut count = 0u32;
        let mut prev = Some(frozen);
        for _ in 0..STALE_PROMPT_TOKENS_TURNS {
            count = update_frozen_prompt_turns(prev, frozen, count);
            prev = Some(frozen);
        }
        assert!(
            count >= STALE_PROMPT_TOKENS_TURNS,
            "expected staleness after {STALE_PROMPT_TOKENS_TURNS} identical reports, got {count}"
        );
        assert_eq!(update_frozen_prompt_turns(prev, frozen + 1, count), 0);
    }

    #[test]
    fn persist_writes_compaction_json_to_runtime_dir() {
        let tmp = tempfile::Builder::new().prefix("persist-compaction").tempdir().unwrap();
        let runtime_dir = tmp.path().join(".darkmux-runtime");
        let out = dummy_structured_output(3);
        persist_structured_compaction_output(&runtime_dir, 3, &out);
        let written = runtime_dir.join("compaction-3.json");
        assert!(
            written.exists(),
            "expected compaction-3.json at {}",
            written.display()
        );
        let body = std::fs::read_to_string(&written).unwrap();
        let parsed: StructuredCompactionOutput =
            serde_json::from_str(&body).expect("written JSON round-trips");
        assert_eq!(parsed.compaction_metadata.generation, 3);
        assert_eq!(parsed.objective, "test obj");
    }

    #[test]
    fn persist_creates_runtime_dir_if_missing() {
        let tmp = tempfile::Builder::new().prefix("persist-mkdir").tempdir().unwrap();
        let runtime_dir = tmp.path().join("nested").join("not-yet").join(".darkmux-runtime");
        let out = dummy_structured_output(1);
        persist_structured_compaction_output(&runtime_dir, 1, &out);
        assert!(runtime_dir.join("compaction-1.json").exists());
    }

    #[test]
    fn persist_silently_skips_when_dir_unwritable() {
        let tmp = tempfile::Builder::new().prefix("persist-unwritable").tempdir().unwrap();
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, b"i am a file not a dir").unwrap();
        let runtime_dir = blocker.join("under-a-file");
        let out = dummy_structured_output(2);
        persist_structured_compaction_output(&runtime_dir, 2, &out);
    }

    /// A static: httpmock's matcher is a `fn` pointer and cannot capture.
    static PRE_SEND_WIRE: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
        std::sync::OnceLock::new();

    fn capture_pre_send_wire(req: &httpmock::prelude::HttpMockRequest) -> bool {
        if let Some(cell) = PRE_SEND_WIRE.get() {
            let body = req.body.as_ref().map(|b| String::from_utf8_lossy(b).to_string());
            if let Some(b) = body {
                cell.lock().unwrap().push(b);
            }
        }
        true
    }

    /// Regression: #2792 (a request known to be over the window was sent).
    #[test]
    #[serial_test::serial]
    fn an_over_window_prompt_is_trimmed_before_it_is_sent() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            compactor_model: None,
            threshold_tokens: u32::MAX,
            threshold_ratio: None,
            context_window: Some(8_000),
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let server = crate::test_support::GuardedMockServer::start();
        PRE_SEND_WIRE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        PRE_SEND_WIRE.get().unwrap().lock().unwrap().clear();
        let _primary = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(capture_pre_send_wire);
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 100, 10));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("presend").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());

        let huge = "x".repeat(200_000);
        let initial = vec![
            Message::system("test system"),
            Message::user("seed"),
            Message::tool_result("call_1", "read", &huge),
        ];
        let tools = [Tool::Read];

        run(
            &client, &client, "test-primary", initial, &tools, &mut traj, false,
            &cfg, Some(1), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("the dispatch must proceed, not fail");

        let raw = std::fs::read_to_string(
            tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
        )
        .expect("trajectory must exist");
        let bound: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "dispatch.pre_send_bound")
            .collect();

        assert!(
            !bound.is_empty(),
            "an over-window prompt must be recorded at the pre-send bound"
        );
        let ev = &bound[0];
        assert!(
            ev["tokens_before"].as_u64().unwrap() > 8_000,
            "the fixture must actually be over the declared window: {ev}"
        );
        assert!(
            ev["results_trimmed"].as_u64().unwrap() >= 1,
            "the oversized tool result must be trimmed even though it sits in \
             the protected recent window — that protection is what leaves this \
             case unhandled: {ev}"
        );
        assert!(
            ev["tokens_after"].as_u64().unwrap() < ev["tokens_before"].as_u64().unwrap(),
            "the trim must actually reduce the prompt: {ev}"
        );
        assert_eq!(
            ev["fits"].as_bool(), Some(true),
            "after trimming, the request must be inside the declared window: {ev}"
        );

        // Asserts the wire, not the record: a trimmed clone passes a record-only check.
        let bodies = PRE_SEND_WIRE.get().unwrap().lock().unwrap().clone();
        assert!(!bodies.is_empty(), "no request was captured");
        let body = &bodies[0];
        assert!(
            body.len() < 200_000,
            "the oversized result must not have reached the wire: {} bytes",
            body.len()
        );
        assert!(
            body.contains(crate::tool_result_prune::TOOL_RESULT_TRIM_MARKER_SENTINEL),
            "the body on the wire must carry the elision marker, proving the \
             TRIMMED thread was sent rather than the original"
        );
    }

    /// Sized so only the anchored estimate crosses the window; an anchorless
    /// fixture passed with the anchor deleted: #2792.
    #[test]
    #[serial_test::serial]
    fn the_bound_measures_growth_against_the_endpoints_own_count() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            compactor_model: None,
            threshold_tokens: u32::MAX,
            threshold_ratio: None,
            context_window: Some(32_000),
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let server = crate::test_support::GuardedMockServer::start();
        let filler = "x".repeat(10_000);
        let tool_calls = serde_json::json!([{
            "id": "call_echo",
            "type": "function",
            "function": {
                "name": "echo",
                "arguments": serde_json::json!({ "text": filler }).to_string(),
            },
        }]);
        let _primary = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                Some(tool_calls),
                "tool_calls",
                28_000,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("anchored").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());

        let initial = vec![Message::system("test system"), Message::user("seed")];
        let tools = [Tool::Echo];

        run(
            &client, &client, "test-primary", initial, &tools, &mut traj, false,
            &cfg, Some(2), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("the dispatch must proceed, not fail");

        let raw = std::fs::read_to_string(
            tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
        )
        .expect("trajectory must exist");
        let bound: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "dispatch.pre_send_bound")
            .collect();

        assert!(
            !bound.is_empty(),
            "the second request adds ~20,000 characters on top of a thread \
             the endpoint already counted at 28,000 tokens, so it is over the \
             declared 32,000 window and must be bounded. NO ruler that ignores \
             that 28,000 gets there: chars/2.75 measures this request at \
             ~7,400 and chars/4 at ~5,100, and both would send it"
        );
        let ev = &bound[0];
        assert!(
            ev["tokens_before"].as_u64().unwrap() > 32_000,
            "the estimate must carry the endpoint's own 28,000 forward rather \
             than re-deriving the whole thread from characters: {ev}"
        );
        assert!(
            ev["results_trimmed"].as_u64().unwrap() >= 1,
            "the oversized echo result must be trimmed: {ev}"
        );
        assert!(
            ev["tokens_after"].as_u64().unwrap() < ev["tokens_before"].as_u64().unwrap(),
            "the trim must actually reduce the estimate: {ev}"
        );
    }

    /// Loop grain on purpose: the unit tests pass with the call site reverted: #2792.
    #[test]
    #[serial_test::serial]
    fn a_small_middle_under_a_huge_tail_skips_the_compaction_instead_of_killing_the_dispatch() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 5000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let server = crate::test_support::GuardedMockServer::start();
        let _primary = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                1000, // an honest report for a request that was small when sent
                50,
            ));
        });
        let compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                Some(
                    "Summary: the assistant issued a read tool call against the workspace \
                     file and inspected the returned contents. No decisions were finalized \
                     and no files were modified. The next concrete action is to continue \
                     reading and then act on what the file contains.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("tiny-middle").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());

        let huge = "x".repeat(120_000); // ~30k tokens by chars/4
        let initial = vec![
            Message::system("test system"),
            Message::user("seed"),
            Message::user("small middle ".repeat(20)),
            Message::assistant("ok"),
            Message::user("go"),
            Message::assistant("sure"),
            Message::user(&huge),
        ];
        let tools = [Tool::Read];

        let outcome = run(
            &client, &client, "test-primary", initial, &tools, &mut traj, false,
            &cfg, Some(4), None, None, None, std::collections::BTreeMap::new(), None,
        );

        outcome.expect(
            "a compaction the thread shape makes impossible must be SKIPPED, not fatal — \
             propagating it ends the dispatch and discards every banked turn (#1221)",
        );
        assert!(
            compactor_mock.hits() >= 1,
            "the scenario must actually have attempted a compaction, else it pins nothing"
        );
        assert!(
            crate::trajectory::recorded(tmp.path()).turns() >= 1,
            "the dispatch must have continued doing work after the refused compaction"
        );
        // A refused attempt must not spend `bail_after_compactions`: #2797.

        let raw = std::fs::read_to_string(
            tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
        )
        .expect("trajectory must exist");
        let skipped: Vec<_> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "compaction.skipped")
            .collect();
        assert!(
            !skipped.is_empty(),
            "a refused compaction must be recorded as `compaction.skipped`"
        );
        assert!(
            skipped[0]["reason"].as_str().unwrap_or("").contains("less than"),
            "the recorded reason must name the guard that refused it: {:?}",
            skipped[0]["reason"]
        );

        let installed = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "compaction")
            .count();
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).compactions() as usize, installed,
            "the counter must equal INSTALLED compactions ({installed}), not \
             installs + the {} refused attempt(s) that changed nothing",
            skipped.len()
        );
        assert!(
            !skipped.is_empty() && crate::trajectory::recorded(tmp.path()).compactions() as usize != installed + skipped.len(),
            "the scenario must contain at least one refusal that is excluded from \
             the count, else this pins nothing"
        );
    }

    /// Why: #3074, #401.
    #[test]
    #[serial_test::serial]
    fn a_lexically_repaired_structured_compaction_is_flagged_on_the_trajectory_event() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 5000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::StructuredSlot,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let server = crate::test_support::GuardedMockServer::start();
        let _primary = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                6000,
                50,
            ));
        });
        let truncated = r#"{"objective": "finish", "current_truth": {}, "compaction_metadata": {"schema_version": "0.1", "generation": 1, "source_message_count": 3}, "completed_decisions": "decision one; decis"#;
        let _compactor = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200)
                .json_body(chat_response_json(Some(truncated), None, "length", 500, 30));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("repaired-compaction").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let big = "y".repeat(40_000);
        let initial = vec![
            Message::system("test system"),
            Message::user("seed"),
            Message::user(&big),
            Message::assistant("ok"),
            Message::user("go"),
            Message::assistant("sure"),
            Message::user("one"),
            Message::assistant("two"),
        ];
        let tools = [Tool::Read];
        run(
            &client, &client, "test-primary", initial, &tools, &mut traj, false,
            &cfg, Some(3), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("the scenario completes");
        let raw = std::fs::read_to_string(
            tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
        )
        .unwrap();
        let installed: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .filter(|v: &serde_json::Value| v["type"] == "compaction")
            .collect();
        assert!(!installed.is_empty(), "the scenario must install a compaction: {raw}");
        assert_eq!(
            installed[0]["lexically_repaired"], true,
            "the installed compaction event must carry the repair flag: {}", installed[0]
        );
    }

    /// Why: #2902.
    #[test]
    #[serial_test::serial]
    fn every_compactor_call_lands_as_one_compaction_call_event_and_turns_name_their_model() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 5000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let server = crate::test_support::GuardedMockServer::start();
        let primary = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                1000,
                50,
            ));
        });
        let compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                Some(
                    "Summary: the assistant issued a read tool call against the workspace \
                     file and inspected the returned contents. No decisions were finalized \
                     and no files were modified. The next concrete action is to continue \
                     reading and then act on what the file contains.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("compaction-call").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let huge = "x".repeat(120_000);
        let initial = vec![
            Message::system("test system"),
            Message::user("seed"),
            Message::user("small middle ".repeat(20)),
            Message::assistant("ok"),
            Message::user("go"),
            Message::assistant("sure"),
            Message::user(&huge),
        ];
        let tools = [Tool::Read];
        run(
            &client, &client, "test-primary", initial, &tools, &mut traj, false,
            &cfg, Some(4), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("the scenario completes");
        let raw = std::fs::read_to_string(
            tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
        )
        .unwrap();
        let events: Vec<serde_json::Value> =
            raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let calls: Vec<&serde_json::Value> =
            events.iter().filter(|v| v["type"] == "compaction.call").collect();
        // Why: #2915.
        let mut open_generation: Option<u64> = None;
        let mut starts = 0;
        for e in &events {
            if e["type"] == "compaction.start" {
                starts += 1;
                assert_eq!(e["requested_model"], "test-compactor", "{e}");
                open_generation = e["generation"].as_u64();
            } else if e["type"] == "compaction.call" {
                assert_eq!(
                    open_generation,
                    e["generation"].as_u64(),
                    "a compactor call must follow its own generation's `compaction.start`: {e}"
                );
            }
        }
        assert!(starts >= 2, "one start per compaction attempt");
        assert!(compactor_mock.hits() >= 2, "the scenario must compact more than once");
        assert_eq!(
            calls.len(),
            compactor_mock.hits(),
            "one `compaction.call` per compactor call the server answered"
        );
        for c in &calls {
            assert_eq!(c["requested_model"], "test-compactor", "{c}");
            assert_eq!(c["reported_model"], "ignored-by-test", "{c}");
            assert_eq!(c["usage"]["total_tokens"], 530, "{c}");
        }
        let turns: Vec<&serde_json::Value> =
            events.iter().filter(|v| v["type"] == "model.completed").collect();
        assert_eq!(turns.len(), primary.hits(), "model.completed is one per PRIMARY call");
        assert!(turns.iter().all(|t| t["reported_model"] == "ignored-by-test"), "{turns:?}");
    }


    /// Regression: #2792.
    #[test]
    fn a_big_tool_result_appended_after_the_last_report_raises_the_occupancy() {
        let reported: u32 = 6_290;
        let big_tool_result = "x".repeat(128_000);
        let messages = vec![
            Message::system("sys"),
            Message::user("do the thing"),
            Message::user(&big_tool_result),
        ];

        let anchor = Some(PromptAnchor {
            chars: "sys".len() + "do the thing".len(),
            tokens: reported,
        });
        let occupancy = effective_prompt_occupancy(&messages, reported, anchor);

        assert!(
            occupancy > reported,
            "occupancy must reflect the thread about to be SENT, not the last \
             request's report: got {occupancy}, reported {reported}"
        );
        assert!(
            occupancy >= 32_000,
            "a ~32k-token tool result must push occupancy past a 32,000 window \
             so compaction can fire BEFORE the oversized request goes out: {occupancy}"
        );
    }

    #[test]
    fn the_endpoint_count_still_wins_when_it_is_larger_than_the_estimate() {
        let reported: u32 = 50_000;
        let messages = vec![Message::system("sys"), Message::user("tiny")];
        assert_eq!(
            effective_prompt_occupancy(&messages, reported, None),
            reported,
            "a larger reported count must not be lowered by a small local estimate"
        );
    }

    #[test]
    fn occupancy_of_an_empty_thread_with_no_report_is_zero() {
        assert_eq!(effective_prompt_occupancy(&[], 0, None), 0);
    }

    /// The measured dogfood turn from #2792.
    #[test]
    fn the_estimator_reproduces_the_measured_overflow_turn() {
        let anchor = Some(PromptAnchor { chars: 14_166, tokens: 6_290 });
        let est = estimate_prompt_tokens(14_166 + 94_312, 12_050, anchor);

        let flat_chars_over_four = ((14_166 + 94_312 + 12_050) / 4) as u32;
        assert_eq!(
            flat_chars_over_four, 30_132,
            "the fixture must be the measured turn, not a rounded retelling"
        );
        assert!(
            est > 32_000,
            "the turn the endpoint counted at 38,434 must measure over a \
             32,000 window: got {est}"
        );
        assert!(
            (38_434..=42_277).contains(&est),
            "the estimate must track the endpoint's 38,434 closely and err \
             high, never low: got {est}"
        );
    }

    /// Why the trigger keeps chars/4 without an anchor: #2792.
    #[test]
    fn the_anchorless_compaction_trigger_keeps_its_own_ruler() {
        let chunk = "y".repeat(40_000);
        let messages = vec![Message::system("sys"), Message::user(&chunk)];
        let chars = "sys".len() + 40_000;

        let occupancy = effective_prompt_occupancy(&messages, 0, None);
        let bounds_ruler = (chars as f64 / UNCOUNTED_CHARS_PER_TOKEN) as u32;

        assert!(
            occupancy < bounds_ruler,
            "the trigger must not adopt the pre-send bound's conservative \
             ruler on a turn with no endpoint count to anchor against: got \
             {occupancy}, the bound's ruler would say {bounds_ruler}"
        );
        assert_eq!(
            occupancy,
            (chars / 4) as u32,
            "and the ruler it keeps is the chars/4 one it has always used"
        );
    }

    /// Regression: #2792 (the last arm stated the opposite of its condition).
    #[test]
    fn every_arm_of_the_bounds_reason_matches_its_own_condition() {
        let s = why_the_bound_could_not_fit(2, 5, 0);
        assert!(s.contains("after this trim"), "{s}");

        let s = why_the_bound_could_not_fit(0, 0, 0);
        assert!(s.contains("spread across many small ones"), "{s}");

        let s = why_the_bound_could_not_fit(0, 4, 4);
        assert!(s.contains("already been elided"), "{s}");

        let s = why_the_bound_could_not_fit(0, 4, 1);
        assert!(
            !s.contains("not in tool results"),
            "this arm is selected BECAUSE trimmable tool results exist; it \
             cannot tell the operator the weight is not in them: {s}"
        );
        assert!(s.contains("could not reduce"), "{s}");
    }

    #[test]
    fn the_chars_budget_inverts_the_estimate() {
        for anchor in [
            None,
            Some(PromptAnchor { chars: 14_166, tokens: 6_290 }),
            Some(PromptAnchor { chars: 1_000, tokens: 100 }),
            Some(PromptAnchor { chars: 30_000, tokens: 100 }),
            Some(PromptAnchor { chars: 60_000, tokens: 40_000 }),
            Some(PromptAnchor { chars: 70_000, tokens: 33_000 }),
            Some(PromptAnchor { chars: 50_000, tokens: 32_000 }),
            Some(PromptAnchor { chars: 200_000, tokens: 40_000 }),
        ] {
            let budget = message_chars_budget(32_000, 12_050, anchor);
            let est = estimate_prompt_tokens(budget, 12_050, anchor);
            assert!(
                est <= 32_000,
                "a thread trimmed exactly to the budget must measure inside \
                 the window: budget {budget} chars -> {est} tokens ({anchor:?})"
            );
        }
    }

    #[test]
    fn an_anchor_at_or_past_the_window_falls_back_to_the_flat_ruler() {
        let anchor = Some(PromptAnchor { chars: 100_000, tokens: 40_000 });
        let budget = message_chars_budget(32_000, 12_050, anchor);
        assert!(
            budget > 0 && budget < 100_000,
            "the budget must be a real target below the anchor, not zero and \
             not the anchor itself: {budget}"
        );
        let est = estimate_prompt_tokens(50_000, 12_050, anchor);
        assert!(
            est < 40_000,
            "half the anchor's characters must not still be charged the \
             anchor's full 40,000-token count: {est}"
        );
        assert!(
            est > (62_050 / 4),
            "and it must not fall below the chars/4 floor either: {est}"
        );
    }

    /// Cost check for a hot path: #2792.
    #[test]
    fn occupancy_cost_is_negligible_against_a_model_turn() {
        let chunk = "y".repeat(20_000);
        let messages: Vec<Message> =
            (0..100).map(|_| Message::user(&chunk)).collect();

        let start = std::time::Instant::now();
        for _ in 0..100 {
            std::hint::black_box(effective_prompt_occupancy(&messages, 0, None));
        }
        let per_call = start.elapsed() / 100;

        eprintln!("effective_prompt_occupancy over ~2MB: {per_call:?} per call");
        assert!(
            per_call < std::time::Duration::from_millis(10),
            "the per-turn occupancy walk must stay far below a model turn's \
             seconds-scale cost: {per_call:?}"
        );
    }


    #[test]
    fn measure_empty_messages_returns_zero_zero() {
        let (s, p) = measure_request_context(&[]);
        assert_eq!(s, 0);
        assert_eq!(p, 0);
    }

    #[test]
    fn measure_system_and_user_routes_to_correct_bucket() {
        let messages = vec![Message::system("sys prompt"), Message::user("hello")];
        let (system, prompt) = measure_request_context(&messages);
        assert_eq!(system, "sys prompt".len());
        assert_eq!(prompt, "hello".len());
    }

    #[test]
    fn measure_counts_assistant_tool_calls_into_prompt() {
        let assistant_with_tools = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read".into(),
                    arguments: r#"{"path":"/workspace/file.py"}"#.into(),
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let (system, prompt) = measure_request_context(&[assistant_with_tools]);
        assert_eq!(system, 0);
        assert_eq!(
            prompt,
            "read".len() + r#"{"path":"/workspace/file.py"}"#.len()
        );
    }

    #[test]
    fn promote_terminal_reasoning_lifts_reasoning_on_terminal_turn() {
        let mut msg = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: Some(r#"{"verdict":"flag","findings":[]}"#.into()),
        };
        promote_terminal_reasoning(&mut msg, "stop");
        assert_eq!(
            msg.content.as_deref(),
            Some(r#"{"verdict":"flag","findings":[]}"#),
            "reasoning must promote to content on a terminal turn",
        );
        assert_eq!(
            msg.reasoning_content, None,
            "reasoning_content must be stripped so it never enters history (#406)",
        );
    }

    #[test]
    fn promote_terminal_reasoning_skips_when_tool_calls_present() {
        let mut msg = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read".into(),
                    arguments: "{}".into(),
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: Some("thinking which tool to use".into()),
        };
        promote_terminal_reasoning(&mut msg, "stop");
        assert_eq!(
            msg.content, None,
            "reasoning must NOT be promoted on a tool-call turn",
        );
        assert_eq!(msg.reasoning_content, None, "reasoning still stripped (#406)");
    }

    #[test]
    fn promote_terminal_reasoning_skips_on_length_truncation() {
        // Not promoted (#1050), and not stripped either: #1221.
        let mut msg = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: Some("truncated runaway reasoning...".into()),
        };
        promote_terminal_reasoning(&mut msg, "length");
        assert_eq!(
            msg.content, None,
            "must NOT promote on a length-truncated turn (preserves stall recovery)",
        );
        assert_eq!(
            msg.reasoning_content.as_deref(),
            Some("truncated runaway reasoning..."),
            "a length-truncated turn must KEEP its reasoning — it is the input the \
             checkpoint gate reads and the text handed back as the prefill (#1221)"
        );
    }

    #[test]
    fn promote_terminal_reasoning_leaves_real_content_untouched() {
        let mut msg = Message {
            role: "assistant".into(),
            content: Some("the real answer".into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: Some("some thinking".into()),
        };
        promote_terminal_reasoning(&mut msg, "stop");
        assert_eq!(msg.content.as_deref(), Some("the real answer"));
        assert_eq!(msg.reasoning_content, None);
    }

    #[test]
    fn measure_counts_tool_result_into_prompt() {
        let messages = vec![Message {
            role: "tool".into(),
            content: Some("file contents".into()),
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            name: Some("read".into()),
            reasoning_content: None,
        }];
        let (system, prompt) = measure_request_context(&messages);
        assert_eq!(system, 0);
        assert_eq!(prompt, "file contents".len());
    }

    #[test]
    fn measure_typical_turn_buckets_correctly() {
        let messages = vec![
            Message::system("you are coder"),
            Message::user("fix the bug"),
            Message {
                role: "assistant".into(),
                content: Some("I'll read the file first.".into()),
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "read".into(),
                        arguments: r#"{"path":"/x"}"#.into(),
                    },
                    extra_content: None,
                }]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
            Message {
                role: "tool".into(),
                content: Some("def foo():\n    pass".into()),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                name: Some("read".into()),
                reasoning_content: None,
            },
        ];
        let (system, prompt) = measure_request_context(&messages);
        assert_eq!(system, "you are coder".len());
        let expected_prompt = "fix the bug".len()
            + "I'll read the file first.".len()
            + "read".len()
            + r#"{"path":"/x"}"#.len()
            + "def foo():\n    pass".len();
        assert_eq!(prompt, expected_prompt);
    }

    #[test]
    fn extract_think_blocks_none() {
        assert_eq!(extract_think_blocks("just plain content"), Vec::<String>::new());
    }

    #[test]
    fn extract_think_blocks_single() {
        let content = "Before <think>my reasoning here</think> after.";
        assert_eq!(extract_think_blocks(content), vec!["my reasoning here"]);
    }

    #[test]
    fn extract_think_blocks_multiple() {
        let content =
            "<think>first thought</think>\nresponse\n<think>second thought</think>";
        assert_eq!(
            extract_think_blocks(content),
            vec!["first thought", "second thought"]
        );
    }

    #[test]
    fn extract_think_blocks_multiline() {
        let content = "<think>line one\nline two\nline three</think>";
        assert_eq!(
            extract_think_blocks(content),
            vec!["line one\nline two\nline three"]
        );
    }

    #[test]
    fn extract_think_blocks_unclosed_tag_skipped() {
        let content = "<think>closed</think> middle <think>unclosed forever";
        assert_eq!(extract_think_blocks(content), vec!["closed"]);
    }

    #[test]
    fn extract_think_blocks_empty_inside() {
        let content = "<think></think>";
        assert_eq!(extract_think_blocks(content), vec![""]);
    }


    use crate::lmstudio::{LmStudioClient, Message};
    use crate::tools::Tool;
    use crate::trajectory::Trajectory;
    use httpmock::prelude::*;

    pub(super) fn chat_response_json(
        content: Option<&str>,
        tool_calls: Option<serde_json::Value>,
        finish_reason: &str,
        prompt_tokens: u32,
        completion_tokens: u32,
    ) -> serde_json::Value {
        let mut message = serde_json::json!({ "role": "assistant" });
        if let Some(c) = content {
            message["content"] = serde_json::json!(c);
        } else {
            message["content"] = serde_json::Value::Null;
        }
        if let Some(tc) = tool_calls {
            message["tool_calls"] = tc;
        }
        serde_json::json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "ignored-by-test",
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": finish_reason,
            }],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens + completion_tokens,
            },
        })
    }

    /// Regression: #1221 (a non-reasoning answer was handed back as a thought).
    #[test]
    #[serial_test::serial]
    fn a_non_reasoning_turn_resumes_its_answer_without_think_delimiters() {
        let server = crate::test_support::GuardedMockServer::start();
        let answer: String = (0..200).map(|j| format!("word{j} ")).collect();
        let body = answer.clone();
        let _m = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_json(Some(&body), None, "length", 100, 200));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("noreason").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("answer")];
        let tools: [Tool; 0] = [];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), Some(600), Some(200), Some(200), std::collections::BTreeMap::new(), None,
        )
        .expect("non-reasoning checkpoint loop returns Ok(outcome)");

        let prefill = outcome
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.content.as_deref())
            .expect("an assistant prefill is present");

        assert!(
            !prefill.contains("<think>"),
            "a turn that never reasoned must resume as ITSELF; wrapping its \
             answer in a think block tells the model its committed output was \
             scratch work. Got: {:?}",
            &prefill[..prefill.len().min(120)]
        );
        assert!(
            prefill.starts_with("word0"),
            "the answer must be handed back verbatim from its first token, got: {:?}",
            &prefill[..prefill.len().min(60)]
        );
    }


    /// Regression: #1221 (a blank call discarded the banked work).
    #[test]
    #[serial_test::serial]
    fn an_empty_call_does_not_discard_the_work_already_banked() {
        const BANKED: &str = "BANKED-WORK-FROM-AN-EARLIER-CHECKPOINT";
        let server = crate::test_support::GuardedMockServer::start();
        let _first = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                !b.contains(BANKED)
            });
            then.status(200)
                .json_body(chat_response_json(Some(BANKED), None, "length", 100, 200));
        });
        let _blank = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.contains(BANKED)
            });
            then.status(200)
                .json_body(chat_response_json(Some(""), None, "length", 100, 200));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("ckblank").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("t"), Message::user("answer")];
        let tools: [Tool; 0] = [];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(10), None, Some(200), Some(200), std::collections::BTreeMap::new(), None,
        )
        .expect("a blank call after real work returns Ok");

        assert!(
            matches!(
                outcome.terminal_reason,
                TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted)
            ),
            "repeated blank calls must still exhaust the recovery budget and escalate, got {:?}",
            outcome.terminal_reason
        );
        let deliverable = outcome
            .final_answer
            .clone()
            .filter(|a| !a.trim().is_empty())
            .or_else(|| {
                outcome
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "assistant")
                    .and_then(|m| m.content.clone())
            })
            .unwrap_or_default();
        assert!(
            deliverable.contains(BANKED),
            "the work banked before the blank call must still be the deliverable — got {deliverable:?}"
        );
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 1,
            "an empty call mid-accumulation does not start a new turn (turns={})",
            crate::trajectory::recorded(tmp.path()).turns()
        );
    }

    /// Regression: #1221 (a concluded turn delivered only its suffix).
    #[test]
    #[serial_test::serial]
    fn a_concluding_checkpointed_turn_keeps_its_whole_answer() {
        let server = crate::test_support::GuardedMockServer::start();
        // Mutually exclusive mocks keyed on the body: `mock()`'s FnOnce runs once at
        // registration, so a counter inside it never advances.
        const MARKER: &str = "PARTONE-BODY-THAT-MUST-SURVIVE";
        let _first = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|req| {
                    let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                    !b.contains(MARKER)
                });
            then.status(200).json_body(chat_response_json(
                Some(MARKER), None, "length", 100, 200,
            ));
        });
        let _second = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|req| {
                    let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                    b.contains(MARKER)
                });
            then.status(200).json_body(chat_response_json(
                Some("PARTTWO-CONCLUSION"), None, "stop", 100, 20,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("ckconclude2").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("t"), Message::user("answer")];
        let tools: [Tool; 0] = [];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(10), None, Some(200), Some(200), std::collections::BTreeMap::new(), None,
        )
        .expect("concluding checkpointed turn returns Ok");

        let final_assistant = outcome
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.content.clone())
            .unwrap_or_default();

        assert!(
            final_assistant.contains(MARKER),
            "the deliverable lost everything before the final continuation — got {final_assistant:?}"
        );
        assert!(
            final_assistant.contains("PARTTWO-CONCLUSION"),
            "the deliverable must also carry the concluding text — got {final_assistant:?}"
        );
        let assistants = outcome.messages.iter().filter(|m| m.role == "assistant").count();
        assert_eq!(
            assistants, 1,
            "the stale prefill must be folded away, not left beside the conclusion"
        );
    }

    /// Regression: #1221 (a conclude verdict reset the turn).
    #[test]
    #[serial_test::serial]
    fn concluding_closes_the_thought_without_restarting_the_turn() {
        let server = crate::test_support::GuardedMockServer::start();
        let repetitive = format!(
            "<think>\n{}",
            "the same clause again and again ".repeat(40)
        );
        let body = repetitive.clone();
        let _m = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_json(Some(&body), None, "length", 100, 200));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("ckconclude").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("think")];
        let tools: [Tool; 0] = [];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), Some(1000), Some(200), Some(200), std::collections::BTreeMap::new(), None,
        )
        .expect("concluding loop returns Ok(outcome)");

        let final_assistant = outcome
            .final_answer
            .clone()
            .filter(|a| !a.trim().is_empty())
            .or_else(|| {
                outcome
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "assistant")
                    .and_then(|m| m.content.clone())
            })
            .unwrap_or_default();

        // Not `!contains`: this mock replays its opener on every call, which a real
        // continuation never does.
        assert!(
            !final_assistant.trim_start().starts_with("<think>"),
            "the deliverable must be text, not an unopened think block — got {:?}",
            &final_assistant[..final_assistant.len().min(120)]
        );
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 1,
            "a conclude closes the thought, not the turn; turns={} means the loop \
             treated it as a boundary and restarted the thought",
            crate::trajectory::recorded(tmp.path()).turns()
        );
    }

    /// Regression: #1221 (stacked prefills instead of one carrying the whole thought).
    #[test]
    #[serial_test::serial]
    fn checkpoint_prefill_replaces_previous_and_carries_accumulated_thought() {
        let server = crate::test_support::GuardedMockServer::start();
        let slice: String = format!(
            "<think>\n{}",
            (0..80).map(|i| format!("step{i}")).collect::<Vec<_>>().join(" ")
        );
        let slice_body = slice.clone();
        let _m = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some(&slice_body),
                None,
                "length",
                100,
                200,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("ckprefill").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("think hard")];
        let tools: [Tool; 0] = [];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(100),
            Some(600),
            Some(200),
            Some(200),
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("checkpointing loop returns Ok(outcome)");

        let prefills: Vec<&Message> = outcome
            .messages
            .iter()
            .filter(|m| {
                m.role == "assistant"
                    && m.content.as_deref().is_some_and(|c| c.contains("<think>"))
            })
            .collect();

        assert_eq!(
            prefills.len(),
            1,
            "the thread must carry exactly ONE checkpoint prefill; {} of them means \
             each checkpoint appended beside the last instead of replacing it, which \
             is what made the model restart its answer every call",
            prefills.len()
        );

        let body = prefills[0]
            .content
            .as_deref()
            .expect("prefill message has content");
        let repeats = body.matches("step0 ").count();
        assert!(
            repeats >= 2,
            "the prefill must hand back the whole thought so far, not just the \
             newest slice — expected the first slice to still be present after \
             later checkpoints, found {repeats} occurrence(s)"
        );
    }

    /// Regression: #423.
    #[test]
    #[serial_test::serial]
    fn loop_escalates_when_cumulative_completion_tokens_exceeds_cap() {
        let server = crate::test_support::GuardedMockServer::start();
        // The cap must be reached before the repeated call hits `UNBROKEN_REPEAT_LIMIT`: #3707.
        let _bail_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_burner",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                100,
                10000, // per-turn completion_tokens hits the per-call cap
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("cumtokens").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("burn budget")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), Some(50_000), None, None, std::collections::BTreeMap::new(), None)
            .expect("cumulative-budget escalation returns Ok(outcome)");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CumulativeTokensExceeded),
            "expected CumulativeTokensExceeded escalation, got {:?}",
            outcome.terminal_reason
        );
        assert!(
            crate::trajectory::recorded(tmp.path()).turns() < 100,
            "cumulative bail must fire before MAX_TURNS; got turns={}",
            crate::trajectory::recorded(tmp.path()).turns()
        );
        assert!(
            crate::trajectory::recorded(tmp.path()).tokens.completion >= 50_000,
            "cumulative bail fires when sum >= 50000; got {}",
            crate::trajectory::recorded(tmp.path()).tokens.completion
        );
    }

    #[test]
    #[serial_test::serial]
    fn loop_does_not_escalate_when_under_cumulative_budget() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stop_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("done"),
                None,
                "stop",
                100,
                500, // healthy per-turn usage, well under any cap
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("under-budget").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("hi")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), Some(250_000), None, None, std::collections::BTreeMap::new(), None)
            .expect("healthy stop should not bail");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
        assert!(crate::trajectory::recorded(tmp.path()).tokens.completion < 250_000);
    }

    #[test]
    fn every_escalation_reason_has_one_wire_spelling() {
        use EscalationReason as R;
        // Compiles only while this arm names every reason.
        let named = |r: R| match r {
            R::CompactionLimitReached
            | R::CompactionUnproductive
            | R::CompactionRereadLoop
            | R::CumulativeTokensExceeded
            | R::IntraTurnStallExhausted
            | R::EmptyToolCallsExhausted
            | R::GenerationCheckpointBudgetExhausted
            | R::TurnContinuationsExhausted
            | R::MalformedToolCallsExhausted
            | R::CycleUnbroken
            | R::EndpointBrokeOff => r,
        };
        let all = [
            R::CompactionLimitReached,
            R::CompactionUnproductive,
            R::CompactionRereadLoop,
            R::CumulativeTokensExceeded,
            R::IntraTurnStallExhausted,
            R::EmptyToolCallsExhausted,
            R::GenerationCheckpointBudgetExhausted,
            R::TurnContinuationsExhausted,
            R::MalformedToolCallsExhausted,
            R::CycleUnbroken,
            R::EndpointBrokeOff,
        ];
        for r in all {
            let s = escalation_reason_str(named(r));
            assert_ne!(s, ESCALATION_UNLISTED, "{r:?} has no wire spelling");
            assert!(s.starts_with("escalation_"), "{r:?}: {s}");
        }
        // Each spelling is a wire contract: pinned literally.
        for (r, wire) in [
            (R::CompactionLimitReached, "escalation_compaction_limit_reached"),
            (R::CompactionUnproductive, "escalation_compaction_unproductive"),
            (R::CompactionRereadLoop, "escalation_compaction_reread_loop"),
            (R::CumulativeTokensExceeded, "escalation_cumulative_tokens_exceeded"),
            (R::IntraTurnStallExhausted, "escalation_intra_turn_stall_exhausted"),
            (R::EmptyToolCallsExhausted, "escalation_empty_tool_calls"),
            (R::GenerationCheckpointBudgetExhausted, "escalation_generation_checkpoint_budget_exhausted"),
            (R::TurnContinuationsExhausted, "escalation_turn_continuations_exhausted"),
            (R::MalformedToolCallsExhausted, "escalation_malformed_tool_calls"),
            (R::CycleUnbroken, "escalation_cycle_unbroken"),
            (R::EndpointBrokeOff, "escalation_endpoint_broke_off"),
        ] {
            assert_eq!(escalation_reason_str(r), wire, "{r:?}");
        }
        assert_eq!(ESCALATION_REASON_STRS.len(), all.len(), "the table lists each reason once");
        let mut spellings: Vec<_> = ESCALATION_REASON_STRS.iter().map(|(_, s)| *s).collect();
        spellings.sort_unstable();
        spellings.dedup();
        assert_eq!(spellings.len(), all.len(), "no two reasons share a spelling");
    }

    /// A repeating mock now ends at `UNBROKEN_REPEAT_LIMIT`, so `max_turns` stays below it: #3707.
    const BELOW_UNBROKEN_REPEAT: u32 = crate::cycle_detector::UNBROKEN_REPEAT_LIMIT as u32 - 1;

    /// Regression: #325.
    #[test]
    #[serial_test::serial]
    fn loop_returns_maxturns_terminal_reason_when_cap_hit() {
        let server = crate::test_support::GuardedMockServer::start();
        let _primary = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/missing.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                100,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("maxturns").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("loop forever")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(BELOW_UNBROKEN_REPEAT), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("MAX_TURNS path returns Ok(outcome), not Err");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::MaxTurns,
            "expected MaxTurns terminal_reason after exhausting the loop"
        );
        assert!(
            crate::trajectory::recorded(tmp.path()).turns() >= BELOW_UNBROKEN_REPEAT,
            "expected >= MAX_TURNS turns; got {}",
            crate::trajectory::recorded(tmp.path()).turns()
        );
    }

    /// Why: #419.
    #[test]
    #[serial_test::serial]
    fn loop_emits_tool_repeated_failure_event_after_third_consecutive_bash_failure() {
        let server = crate::test_support::GuardedMockServer::start();
        let _bail_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_failboat",
                    "type": "function",
                    "function": {
                        "name": "bash",
                        "arguments": "{\"command\":\"false\",\"timeout_seconds\":5}",
                    },
                }])),
                "tool_calls",
                100,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("failure-rate").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("loop fail")];
        let tools = [Tool::Bash];

        let cfg = compaction::CompactionConfig::never_compact();
        let _outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("loop completes (MaxTurns)");

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory file must exist");
        let failure_events: Vec<_> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "dispatch.tool.repeated_failure")
            .collect();
        assert!(
            !failure_events.is_empty(),
            "expected at least one dispatch.tool.repeated_failure event"
        );
        let first = &failure_events[0];
        assert_eq!(first["tool_name"], "bash");
        assert_eq!(first["failure_count"], 3);
        assert_eq!(
            failure_events.len(), 1,
            "edge-triggered detector must emit one event per cascade, not per failed turn"
        );
    }

    /// Why: #418.
    #[test]
    #[serial_test::serial]
    fn loop_emits_cycle_suspected_event_after_third_identical_tool_call() {
        let server = crate::test_support::GuardedMockServer::start();
        let _bail_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_loop",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "tool_calls",
                100,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("cycle-detect").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("loop")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let _outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("loop completes (MaxTurns)");

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory file must exist");
        let cycle_events: Vec<_> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "dispatch.cycle.suspected")
            .collect();
        assert!(
            !cycle_events.is_empty(),
            "expected at least one dispatch.cycle.suspected event in trajectory"
        );
        let first = &cycle_events[0];
        assert_eq!(first["tool_name"], "read");
        assert_eq!(first["count"], 3);
        assert!(first["canonical_args"].as_str().unwrap().contains("x.txt"));
    }

    #[test]
    #[serial_test::serial]
    fn feedback_injection_delivers_to_conversation_when_cycle_fires() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");

        let server = crate::test_support::GuardedMockServer::start();
        let _bail_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_loop",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "tool_calls",
                100,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("feedback-injection").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("loop")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("loop completes (MaxTurns)");

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory file must exist");
        let injected_events: Vec<_> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "dispatch.feedback.injected")
            .collect();
        assert!(
            !injected_events.is_empty(),
            "expected at least one dispatch.feedback.injected event in trajectory \
             — the drain path must run when cycle signals fire"
        );
        let first = &injected_events[0];
        assert!(
            first["message_count"].as_u64().unwrap_or(0) >= 1,
            "feedback.injected event must report message_count >= 1"
        );
        let kinds = first["signal_kinds"]
            .as_array()
            .expect("signal_kinds is an array");
        assert!(
            kinds.iter().any(|k| k == "cycle_suspected"),
            "feedback.injected trajectory event must carry per-signal kinds; \
             expected `cycle_suspected` to be present, got: {kinds:?}"
        );

        let runtime_system_msgs: Vec<_> = outcome
            .messages
            .iter()
            .filter(|m| m.role == "system")
            .filter_map(|m| m.content.as_deref())
            .filter(|c| c.starts_with("[darkmux-runtime]"))
            .collect();
        assert!(
            !runtime_system_msgs.is_empty(),
            "expected at least one [darkmux-runtime]-prefixed system message \
             in the final conversation — the cycle warning must reach the model"
        );
        assert!(
            runtime_system_msgs.iter().any(|c| c.contains("`read`")),
            "at least one runtime system message should name the cycling tool: \
             saw {:?}",
            runtime_system_msgs
        );
    }

    /// Regression: #406 (a tool call in content with empty `tool_calls` ended the run).
    #[test]
    #[serial_test::serial]
    fn loop_recovers_tool_call_from_xml_in_content_when_finish_reason_is_stop() {
        let server = crate::test_support::GuardedMockServer::start();
        let _bail_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some(
                    "Let me read the file:\n\
                    <tool_call>\
                    <function=read>\
                    <parameter=path>/workspace/x.txt</parameter>\
                    <parameter=offset>1</parameter>\
                    <parameter=limit>50</parameter>\
                    </function>\
                    </tool_call>",
                ),
                None,
                "stop",
                100,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("xml-promote").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(BELOW_UNBROKEN_REPEAT), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("promoted XML tool call should drive the loop, not error");

        assert!(
            crate::trajectory::recorded(tmp.path()).turns() > 1,
            "promotion must continue the loop past turn 1; got turns={} (pre-#406 silent bail at turn 1)",
            crate::trajectory::recorded(tmp.path()).turns()
        );
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::MaxTurns,
            "expected MaxTurns after the promoter kept the loop alive past MAX_TURNS"
        );
    }


    /// Regression: #1959 (a salvaged call with no arguments was dispatched).
    fn salvage_msg(args: &[&str]) -> Message {
        Message {
            role: "assistant".to_string(),
            content: Some("half a thought".to_string()),
            reasoning_content: None,
            tool_calls: Some(
                args.iter()
                    .enumerate()
                    .map(|(i, a)| crate::lmstudio::ToolCall {
                        id: format!("call_{i}"),
                        kind: "function".to_string(),
                        function: crate::lmstudio::FunctionCall {
                            name: "read".to_string(),
                            arguments: (*a).to_string(),
                        },
                        extra_content: None,
                    })
                    .collect(),
            ),
            tool_call_id: None,
            name: None,
        }
    }

    #[test]
    fn a_tool_call_the_cap_cut_in_half_is_dropped_not_dispatched() {
        let mut msg = salvage_msg(&[
            r#"{"path":"/workspace/bookend.rs"}"#,
            r#"{"path":"/workspace/daemon_probe.rs"}"#,
            r#"{"path":"/workspace/integrity.rs"}"#,
            r#"{"path":"/workspace/presence.rs"}"#,
            "", // the cap landed here
        ]);
        assert_eq!(count_well_formed_tool_calls(&msg), 4, "precondition");

        retain_well_formed_tool_calls(&mut msg);

        let kept = msg.tool_calls.as_ref().expect("four calls survive");
        assert_eq!(kept.len(), 4, "the log said 4; the message must agree");
        assert!(
            kept.iter()
                .all(|tc| serde_json::from_str::<serde_json::Value>(&tc.function.arguments).is_ok()),
            "an unparseable `arguments` reaching the transcript is what 500s the next request"
        );
    }

    #[test]
    fn dropping_every_call_leaves_no_tool_calls_rather_than_an_empty_list() {
        let mut msg = salvage_msg(&["", r#"{"path":"#]);
        retain_well_formed_tool_calls(&mut msg);
        assert!(
            msg.tool_calls.is_none(),
            "an empty vector is not the same as no tool calls"
        );
    }

    #[test]
    fn a_turn_whose_calls_all_parse_is_left_exactly_as_it_was() {
        let mut msg = salvage_msg(&[
            r#"{"path":"/workspace/a.rs"}"#,
            r#"{"path":"/workspace/b.rs"}"#,
        ]);
        let before: Vec<String> = msg
            .tool_calls
            .as_ref()
            .unwrap()
            .iter()
            .map(|tc| tc.function.arguments.clone())
            .collect();
        retain_well_formed_tool_calls(&mut msg);
        let after: Vec<String> = msg
            .tool_calls
            .as_ref()
            .expect("both calls survive")
            .iter()
            .map(|tc| tc.function.arguments.clone())
            .collect();
        assert_eq!(after, before, "the common case must be untouched");
    }

    #[test]
    fn salvage_helper_true_on_well_formed_tool_call() {
        let msg = Message {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![crate::lmstudio::ToolCall {
                id: "call_1".to_string(),
                kind: "function".to_string(),
                function: crate::lmstudio::FunctionCall {
                    name: "read".to_string(),
                    arguments: r#"{"path":"/workspace/x.txt"}"#.to_string(),
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
        };
        assert!(assistant_message_has_well_formed_tool_calls(&msg));
    }

    #[test]
    fn salvage_helper_false_on_malformed_tool_call() {
        let msg = Message {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![crate::lmstudio::ToolCall {
                id: "call_1".to_string(),
                kind: "function".to_string(),
                function: crate::lmstudio::FunctionCall {
                    name: "read".to_string(),
                    arguments: "{partial".to_string(),
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
        };
        assert!(!assistant_message_has_well_formed_tool_calls(&msg));
    }

    #[test]
    fn salvage_helper_false_when_no_tool_calls() {
        let msg = Message {
            role: "assistant".to_string(),
            content: Some("just text".to_string()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        };
        assert!(!assistant_message_has_well_formed_tool_calls(&msg));
    }

    /// Regression: #479.
    #[test]
    #[serial_test::serial]
    fn loop_salvages_tool_call_on_per_turn_cap_hit() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("partial truncated content"),
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("per-turn-cap-salvage").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(3),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect(
            "per-turn-cap salvage should drive the loop, not return an Err — the runtime \
             must convert length+well-formed-tool-calls into tool dispatch (#479)",
        );

        assert!(
            crate::trajectory::recorded(tmp.path()).turns() >= 1,
            "salvage must let the loop continue past turn 1 (got turns={})",
            crate::trajectory::recorded(tmp.path()).turns()
        );
        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let salvaged_seen = raw.lines().any(|line| {
            let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
            v.get("type").and_then(|t| t.as_str())
                == Some("dispatch.per_turn_cap.salvaged")
        });
        assert!(
            salvaged_seen,
            "trajectory must record dispatch.per_turn_cap.salvaged when salvage fires"
        );
    }


    fn malformed_call(id: &str, bogus_name: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "type": "function",
            "function": {
                "name": bogus_name,
                "arguments": "{}",
            },
        })
    }

    fn valid_read_call(id: &str, path: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "type": "function",
            "function": {
                "name": "read",
                "arguments": format!("{{\"path\":\"{path}\",\"offset\":1,\"limit\":10}}"),
            },
        })
    }

    /// Regression: #2169.
    #[test]
    #[serial_test::serial]
    fn malformed_tool_call_names_are_never_dispatched_and_coalesced() {
        let server = crate::test_support::GuardedMockServer::start();
        let mut calls = vec![
            valid_read_call("call_ok_1", "/workspace/a.txt"),
            valid_read_call("call_ok_2", "/workspace/b.txt"),
            valid_read_call("call_ok_3", "/workspace/c.txt"),
        ];
        for i in 0..5 {
            calls.push(malformed_call(
                &format!("call_bad_{i}"),
                &format!("}} catch (error) {{ log(error) }} --- [TOOL_CALLS]bogus_{i}"),
            ));
        }
        let _turn1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::Value::Array(calls.clone())),
                "tool_calls",
                100,
                50,
            ));
        });
        let _turn2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() > 0
            });
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 150, 10));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("malformed-tool-names").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("do things")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client,
            &client,
            "devstral-test",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(5),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("malformed-name calls must not error the dispatch (#2169)");

        assert!(
            matches!(outcome.terminal_reason, TerminalReason::Stop),
            "the turn must progress to a clean stop, not stall or escalate: {:?}",
            outcome.terminal_reason
        );

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let events: Vec<serde_json::Value> =
            raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();

        let tool_completed =
            events.iter().filter(|v| v["type"] == "tool.completed").count();
        assert_eq!(
            tool_completed, 3,
            "only the 3 valid calls should ever be dispatched; invalid-name calls must \
             never reach tools::dispatch"
        );

        let malformed_events: Vec<&serde_json::Value> = events
            .iter()
            .filter(|v| v["type"] == "dispatch.tool.malformed_names")
            .collect();
        assert_eq!(
            malformed_events.len(),
            1,
            "5 invalid-name calls in ONE turn must coalesce into exactly ONE detector event, \
             got: {malformed_events:?}"
        );
        assert_eq!(malformed_events[0]["count"], 5);
        assert_eq!(malformed_events[0]["model"], "devstral-test");
        assert_eq!(malformed_events[0]["reason"], "not_a_tool");
        let prefix = malformed_events[0]["sample_name_prefix"].as_str().unwrap();
        assert!(prefix.chars().count() <= 40, "sample_name_prefix must be capped at 40 chars: {prefix:?}");
        assert!(!prefix.contains('\n'), "sample_name_prefix must have newlines stripped: {prefix:?}");

        let feedback_injected = events.iter().any(|v| {
            v["type"] == "dispatch.feedback.injected"
                && v["signal_kinds"].to_string().contains("malformed_tool_names")
        });
        assert!(
            feedback_injected,
            "exactly one coalesced feedback message must be queued and drained next turn"
        );

        // One `tool` message per `tool_call_id`, which the endpoint requires: #2169.
        let mut got_ids: Vec<&str> = outcome
            .messages
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.tool_call_id.as_deref())
            .collect();
        got_ids.sort_unstable();
        let mut want_ids: Vec<&str> = vec![
            "call_ok_1", "call_ok_2", "call_ok_3", "call_bad_0", "call_bad_1", "call_bad_2",
            "call_bad_3", "call_bad_4",
        ];
        want_ids.sort_unstable();
        assert_eq!(
            got_ids, want_ids,
            "every tool_call_id (executed AND malformed) must have exactly one tool-role \
             message — a missing one breaks LM Studio's protocol on the NEXT request"
        );
    }

    /// Invalid names never reach the cascade detector (#419): #2169.
    #[test]
    #[serial_test::serial]
    fn malformed_tool_call_names_do_not_advance_the_consecutive_failure_counter() {
        let server = crate::test_support::GuardedMockServer::start();
        let bogus_name = "} catch (error) { --- [TOOL_CALLS]same bogus name every time";
        let mut calls = vec![valid_read_call("call_ok_1", "/workspace/a.txt")];
        for i in 0..3 {
            calls.push(malformed_call(&format!("call_bad_{i}"), bogus_name));
        }
        let _turn1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::Value::Array(calls.clone())),
                "tool_calls",
                100,
                50,
            ));
        });
        let _turn2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() > 0
            });
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 150, 10));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("malformed-no-cascade").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("do things")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        run(
            &client,
            &client,
            "devstral-test",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(5),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("must not error");

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let cascade_fired = raw.lines().any(|l| {
            let v: serde_json::Value = serde_json::from_str(l).unwrap_or_default();
            v.get("type").and_then(|t| t.as_str()) == Some("dispatch.tool.repeated_failure")
        });
        assert!(
            !cascade_fired,
            "3 invalid-name calls sharing a signature must NOT trip the #419 cascade \
             detector — they must never reach FailureRateDetector::record at all"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_turn_of_only_invalid_tool_calls_still_progresses() {
        let server = crate::test_support::GuardedMockServer::start();
        let calls = vec![
            malformed_call("call_bad_1", "} catch (error) { --- [TOOL_CALLS]one"),
            malformed_call("call_bad_2", "} catch (error) { --- [TOOL_CALLS]two"),
        ];
        let _turn1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::Value::Array(calls.clone())),
                "tool_calls",
                100,
                50,
            ));
        });
        let _turn2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() > 0
            });
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 150, 10));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("malformed-all-invalid").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("do things")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client,
            &client,
            "devstral-test",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(5),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("an all-invalid turn must not error");

        assert!(
            matches!(outcome.terminal_reason, TerminalReason::Stop),
            "an all-invalid-name turn must still progress to turn 2's clean stop, not stall: {:?}",
            outcome.terminal_reason
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 2, "the loop must advance past the all-invalid turn");
    }


    fn ungranted_bash_call(id: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "type": "function",
            "function": {
                "name": "bash",
                "arguments": "{\"command\":\"echo should-not-run\",\"timeout_seconds\":5}",
            },
        })
    }

    /// Regression: #2169 (an ungranted real tool was dispatched).
    #[test]
    #[serial_test::serial]
    fn ungranted_real_tool_call_is_never_dispatched_and_names_the_correct_reason() {
        let server = crate::test_support::GuardedMockServer::start();
        let calls = vec![ungranted_bash_call("call_bash_1")];
        let _turn1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::Value::Array(calls.clone())),
                "tool_calls",
                100,
                20,
            ));
        });
        let _turn2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() > 0
            });
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 150, 10));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("ungranted-bash").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read-only task")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client,
            &client,
            "devstral-test",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(5),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("an ungranted-tool call must not error the dispatch");
        assert!(matches!(outcome.terminal_reason, TerminalReason::Stop));

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let events: Vec<serde_json::Value> =
            raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();

        let executed = events.iter().filter(|v| v["type"] == "tool.completed").count();
        assert_eq!(
            executed, 0,
            "a real-but-ungranted tool call must NEVER reach tools::dispatch — got {executed} \
             tool.completed event(s), meaning bash actually ran"
        );

        let malformed: Vec<&serde_json::Value> = events
            .iter()
            .filter(|v| v["type"] == "dispatch.tool.malformed_names")
            .collect();
        assert_eq!(malformed.len(), 1);
        assert_eq!(
            malformed[0]["reason"], "real_tool_not_granted",
            "bash is a REAL tool — mislabeling it not_a_tool corrupts the Devstral-pattern metric"
        );
        assert_eq!(malformed[0]["count"], 1);
        assert_eq!(malformed[0]["sample_name_prefix"], "bash");

        let injected_names_bash = outcome.messages.iter().any(|m| {
            m.role == "system"
                && m.content.as_deref().map(|c| c.contains("bash") && c.contains("not granted")).unwrap_or(false)
        });
        assert!(
            injected_names_bash,
            "the feedback message must name the offending real tool (`bash`) and say it \
             is not granted, not the generic quoted-code/[TOOL_CALLS] wording"
        );
        let injected_wrong_wording = outcome.messages.iter().any(|m| {
            m.role == "system"
                && m.content.as_deref().map(|c| c.contains("[TOOL_CALLS]")).unwrap_or(false)
        });
        assert!(
            !injected_wrong_wording,
            "an ungranted-real-tool call must NOT get the not-a-tool wording"
        );
    }

    #[test]
    #[serial_test::serial]
    fn mixed_reason_buckets_produce_separate_detector_events() {
        let server = crate::test_support::GuardedMockServer::start();
        let calls = vec![
            valid_read_call("call_ok", "/workspace/a.txt"),
            ungranted_bash_call("call_bash"),
            malformed_call("call_garbage", "} catch (error) { --- [TOOL_CALLS]bogus"),
        ];
        let _turn1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::Value::Array(calls.clone())),
                "tool_calls",
                100,
                30,
            ));
        });
        let _turn2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() > 0
            });
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 150, 10));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("mixed-reasons").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("do things")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        run(
            &client,
            &client,
            "devstral-test",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(5),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("must not error");

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let events: Vec<serde_json::Value> =
            raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();

        assert_eq!(events.iter().filter(|v| v["type"] == "tool.completed").count(), 1);

        let malformed: Vec<&serde_json::Value> = events
            .iter()
            .filter(|v| v["type"] == "dispatch.tool.malformed_names")
            .collect();
        assert_eq!(
            malformed.len(),
            2,
            "one ungranted call + one not-a-tool call in the SAME turn must produce TWO \
             separate events, not one merged bucket: {malformed:?}"
        );
        let reasons: std::collections::BTreeSet<&str> =
            malformed.iter().filter_map(|v| v["reason"].as_str()).collect();
        assert_eq!(
            reasons,
            std::collections::BTreeSet::from(["real_tool_not_granted", "not_a_tool"]),
            "must see exactly one of each reason"
        );
        for m in &malformed {
            assert_eq!(m["count"], 1, "each bucket in this turn has exactly one offender");
        }
    }


    /// Through `run_with_sleeper`: `run()` makes the generation bound unreachable:
    /// #2169, #2171.
    #[test]
    #[serial_test::serial]
    fn generation_bound_salvage_and_malformed_names_compose_on_the_same_turn() {
        let server = crate::test_support::GuardedMockServer::start();
        let calls = serde_json::json!([
            {
                "id": "call_ok",
                "type": "function",
                "function": {
                    "name": "read",
                    "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                },
            },
            {
                "id": "call_bad",
                "type": "function",
                "function": {
                    "name": "} catch (error) { --- [TOOL_CALLS]bogus",
                    "arguments": "{}",
                },
            },
        ]);
        let _turn1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                Some("mid-prose narration that ran right up to the generation cap"),
                Some(calls.clone()),
                "length",
                100,
                3999,
            ));
        });
        let _turn2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() > 0
            });
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 150, 10));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("gen-salvage-malformed").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "devstral-test", initial, &tools, &mut traj, false, &cfg,
            Some(5), None, Some(10_000), None, Some(4000),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a generation-bound-salvaged turn carrying a malformed call must not error");
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let events: Vec<serde_json::Value> =
            raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();

        let salvaged = events.iter().find(|v| v["type"] == "dispatch.per_turn_cap.salvaged");
        assert!(salvaged.is_some(), "the generation-bound salvage must fire on this turn: {events:?}");
        assert_eq!(
            salvaged.unwrap()["bound"]["kind"],
            serde_json::json!("generation_checkpoint_interval"),
            "must be the GENERATION bound that fired, not the raw answer bound"
        );

        let malformed: Vec<&serde_json::Value> = events
            .iter()
            .filter(|v| v["type"] == "dispatch.tool.malformed_names")
            .collect();
        assert_eq!(
            malformed.len(),
            1,
            "the #2169 partition must ALSO run on a generation-bound-salvaged turn: {events:?}"
        );
        assert_eq!(malformed[0]["reason"], "not_a_tool");
        assert_eq!(malformed[0]["count"], 1);

        assert_eq!(
            events.iter().filter(|v| v["type"] == "tool.completed").count(),
            1
        );
    }


    /// Why: #2169.
    #[test]
    #[serial_test::serial]
    fn three_consecutive_all_malformed_turns_escalate() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_bad",
                    "type": "function",
                    "function": {
                        "name": "} catch (error) { --- [TOOL_CALLS]bogus",
                        "arguments": "{}",
                    },
                }])),
                "tool_calls",
                100,
                20,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("malformed-escalation").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("do things")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client,
            &client,
            "devstral-test",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(50),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("must not error");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::MalformedToolCallsExhausted),
            "3 consecutive all-invalid turns must escalate, not spin to MaxTurns: {:?}",
            outcome.terminal_reason
        );
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), MAX_CONSECUTIVE_MALFORMED_TURNS,
            "must escalate at exactly the Kth consecutive all-invalid turn, not before or after"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_mixed_turn_resets_the_consecutive_malformed_counter() {
        let server = crate::test_support::GuardedMockServer::start();
        let bad_call = |id: &str, marker: &str| {
            serde_json::json!([{
                "id": id,
                "type": "function",
                "function": {
                    "name": format!("}} catch (error) {{ --- [TOOL_CALLS]{marker}"),
                    "arguments": "{}",
                },
            }])
        };
        let mixed_call = serde_json::json!([
            valid_read_call("call_ok", "/workspace/a.txt"),
            serde_json::json!({
                "id": "call_bad_mixed",
                "type": "function",
                "function": {
                    "name": "} catch (error) { --- [TOOL_CALLS]bogus_mixed",
                    "arguments": "{}",
                },
            }),
        ]);
        // Keyed on the count of `"role":"tool"`; `.matches()` takes a `fn` pointer,
        // so each literal is inline.
        let _t1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                None, Some(bad_call("call_bad_1", "a")), "tool_calls", 100, 20,
            ));
        });
        let _t2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 1
            });
            then.status(200).json_body(chat_response_json(
                None, Some(bad_call("call_bad_2", "b")), "tool_calls", 100, 20,
            ));
        });
        let _t3 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 2
            });
            then.status(200)
                .json_body(chat_response_json(None, Some(mixed_call.clone()), "tool_calls", 100, 20));
        });
        let _t4 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 4
            });
            then.status(200).json_body(chat_response_json(
                None, Some(bad_call("call_bad_4", "c")), "tool_calls", 100, 20,
            ));
        });
        let _t5 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 5
            });
            then.status(200).json_body(chat_response_json(
                None, Some(bad_call("call_bad_5", "d")), "tool_calls", 100, 20,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("malformed-reset").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("do things")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client,
            &client,
            "devstral-test",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(5),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("must not error");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::MaxTurns,
            "a mixed turn's progress must reset the consecutive-malformed counter, so 5 \
             turns with only one BAD streak of 2 (never reaching 3) must run to MaxTurns \
             rather than escalating: {:?}",
            outcome.terminal_reason
        );
    }

    #[test]
    fn sanitize_sample_name_prefix_caps_length_and_strips_newlines_and_control_bytes() {
        let raw = "line one\nline two\r\nwith a tab\tand a bell\u{7}and \u{e9}accent";
        let out = sanitize_sample_name_prefix(raw);
        assert!(out.chars().count() <= 40, "must cap at 40 chars: {out:?}");
        assert!(!out.contains('\n'), "newlines must be stripped: {out:?}");
        assert!(!out.contains('\r'), "carriage returns must be stripped: {out:?}");
        assert!(out.is_ascii(), "must be pure printable ASCII: {out:?}");
    }

    #[test]
    fn sanitize_sample_name_prefix_passes_ordinary_text_through() {
        assert_eq!(sanitize_sample_name_prefix("hello_world-123"), "hello_world-123");
    }

    /// Primed with a reasoning turn so turn 2 carries the reasoning bound: #2164, #2165.
    #[test]
    #[serial_test::serial]
    fn salvage_record_names_the_reasoning_checkpoint_interval_bound() {
        let server = crate::test_support::GuardedMockServer::start();
        // Exists only to flip `dispatch_has_reasoned` before the turn under test.
        let _priming = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                Some("<think>brief</think>"),
                Some(serde_json::json!([{
                    "id": "c0",
                    "type": "function",
                    "function": { "name": "echo", "arguments": "{\"text\":\"priming\"}" }
                }])),
                "tool_calls",
                100,
                20,
            ));
        });
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() >= 1
            });
            then.status(200).json_body(chat_response_json(
                Some("partial truncated content"),
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("bound-provenance-reasoning").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Echo, Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        run(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(4), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("salvage must drive the loop (#479)");
        assert!(crate::trajectory::recorded(tmp.path()).turns() >= 1);

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let salvaged: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("dispatch.per_turn_cap.salvaged"))
            .collect();
        assert!(!salvaged.is_empty(), "salvage record must exist — got trajectory:\n{raw}");
        let bound = &salvaged[0]["bound"];
        assert_eq!(
            bound["kind"], serde_json::json!("reasoning_checkpoint_interval"),
            "turn 2's first request, after a priming turn proved reasoning, is governed by \
             the reasoning check-in interval, got {bound:?}"
        );
        assert_eq!(bound["source"], serde_json::json!("built-in"), "no CLI source flag was set for this test");
    }

    #[test]
    #[serial_test::serial]
    fn salvage_record_names_the_max_tokens_per_call_bound_once_in_answer_region() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("partial truncated content"),
                Some(serde_json::json!([{
                    "id": "call_2",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "length",
                140,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("bound-provenance-answer").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        run(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(4), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("salvage must drive the loop (#479)");
        assert!(crate::trajectory::recorded(tmp.path()).turns() >= 1);

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let salvaged: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("dispatch.per_turn_cap.salvaged"))
            .collect();
        assert!(!salvaged.is_empty(), "salvage record must exist — got trajectory:\n{raw}");
        let bound = &salvaged[0]["bound"];
        assert_eq!(
            bound["kind"], serde_json::json!("max_tokens_per_call"),
            "the dispatch's very first call, before dispatch_has_reasoned is ever true, \
             carries the answer bound, got {bound:?}"
        );
        assert_eq!(bound["source"], serde_json::json!("built-in"), "no CLI source flag was set for this test");
    }

    /// Why 5000: under the default this response would miss salvage: #1221.
    #[test]
    #[serial_test::serial]
    fn per_call_cap_override_moves_the_salvage_threshold() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("partial truncated content"),
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "length",
                100,
                5000,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new()
            .prefix("per-call-cap-override")
            .tempdir()
            .unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(3),
            None,
            Some(5000),
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect(
            "a length-finish at the OVERRIDDEN cap must salvage — an Err here \
             means the override never reached salvage detection (#1221)",
        );
        assert!(crate::trajectory::recorded(tmp.path()).turns() >= 1);
        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        assert!(
            raw.lines().any(|line| {
                let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
                v.get("type").and_then(|t| t.as_str())
                    == Some("dispatch.per_turn_cap.salvaged")
            }),
            "salvage at the overridden cap must be recorded in the trajectory"
        );
    }

    /// Regression: #1221 (a cap-cliff length finish killed the dispatch).
    #[test]
    #[serial_test::serial]
    fn cap_cliff_partial_content_recovers_instead_of_killing_the_dispatch() {
        // Bounded, so a regression that loops forever fails: #3833.
        crate::test_support::within(std::time::Duration::from_secs(30), || {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("partial reasoning spill that got truncated mid-"),
                None,
                "length",
                100,
                // cap-1: LM Studio stops one token before the cap.
                MAX_TOKENS_PER_CALL - 1,
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("cap-cliff").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("go")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(10),
            None,
            Some(1000),
            Some(1000),
            std::collections::BTreeMap::new(),
            None,
        )
        .expect(
            "a partial-content cap hit must recover (drop + nudge + budget), \
             not return Err — an Err here is the shakedown-2 dispatch-killing \
             cliff (#1221)",
        );
        assert!(
            matches!(
                outcome.terminal_reason,
                TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted)
            ),
            "repeating the cap-cliff past the recovery budget must end in a \
             clean escalation, got {:?}",
            outcome.terminal_reason
        );
        });
    }

    /// Regression: #3833.
    #[test]
    #[serial_test::serial]
    fn a_restarted_reply_that_only_repeats_spends_the_stall_budget() {
        crate::test_support::within(std::time::Duration::from_secs(30), || {
            let server = crate::test_support::GuardedMockServer::start();
            let _mock = server.mock(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200).json_body(chat_response_json(
                    Some("partial reasoning spill that got truncated mid-"),
                    None,
                    "length",
                    100,
                    MAX_TOKENS_PER_CALL - 1,
                ));
            });
            let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()))
                .with_assistant_prefill(crate::cut_turn::AssistantPrefill::Restarts);
            let tmp = tempfile::Builder::new().prefix("restart-repeat").tempdir().unwrap();
            let mut traj = Trajectory::open(tmp.path());
            let initial = vec![Message::system("test"), Message::user("go")];
            let cfg = compaction::CompactionConfig::never_compact();
            let outcome = run(
                &client,
                &client,
                "test-model",
                initial,
                &[Tool::Read],
                &mut traj,
                false,
                &cfg,
                Some(10),
                None,
                Some(1000),
                Some(1000),
                std::collections::BTreeMap::new(),
                None,
            )
            .expect("a repeating restarted reply recovers, it does not fail the dispatch");
            assert!(
                matches!(
                    outcome.terminal_reason,
                    TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted)
                ),
                "got {:?}",
                outcome.terminal_reason
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn below_cap_length_is_still_a_context_overflow_hard_error() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("partial content"),
                None,
                "length",
                100,
                4000,
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("ctx-overflow").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("go")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();
        let err = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(10),
            None,
            Some(10_000),
            Some(10_000),
            std::collections::BTreeMap::new(),
            None,
        )
        .expect_err("below-cap partial-content length must stay a hard error");
        assert!(
            err.to_string().contains("context overflow"),
            "the error must name context overflow, got: {err:#}"
        );
    }

    /// The salvage's "the cut was ours" half, untested before: #2836.
    #[test]
    #[serial_test::serial]
    fn a_below_cap_length_is_an_overflow_even_when_its_tool_call_parses() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("partial content"),
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\"}"
                    },
                }])),
                "length",
                100,
                4000,
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("overflow-with-call").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("go")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();
        let err = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(10),
            None,
            Some(10_000),
            Some(10_000),
            std::collections::BTreeMap::new(),
            None,
        )
        .expect_err(
            "a length finish 6,000 tokens below our own cap is the context window, \
             not us — a parseable tool call inside it does not change whose cut it was",
        );
        assert!(
            err.to_string().contains("context overflow"),
            "the error must name context overflow, got: {err:#}"
        );
        let traj_text =
            std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"))
                .unwrap();
        assert!(
            !traj_text.contains("tool.started"),
            "the salvage must not have dispatched anything; trajectory was:\n{traj_text}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn loop_salvages_tool_call_even_when_feedback_injection_disabled() {
        std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "0");
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("partial truncated content"),
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("salvage-feedback-disabled").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(3),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect(
            "salvage routing must work independently of feedback queueing — \
             DARKMUX_FEEDBACK_INJECTION=0 disables the nudge, not the salvage",
        );

        assert!(
            crate::trajectory::recorded(tmp.path()).turns() >= 1,
            "salvage must still drive the loop when feedback is disabled (got turns={})",
            crate::trajectory::recorded(tmp.path()).turns()
        );
        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let salvaged_seen = raw.lines().any(|line| {
            let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
            v.get("type").and_then(|t| t.as_str())
                == Some("dispatch.per_turn_cap.salvaged")
        });
        assert!(salvaged_seen, "trajectory event must fire regardless of feedback gate");

        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
    }

    #[test]
    #[serial_test::serial]
    fn salvage_clears_truncated_content_from_history() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("31k chars of truncated reasoning would land here in the real case"),
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":50}",
                    },
                }])),
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("salvage-clear-content").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(2),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("salvage should drive the loop");

        let salvaged_assistant_msg = outcome
            .messages
            .iter()
            .find(|m| m.role == "assistant" && m.tool_calls.is_some());
        let m = salvaged_assistant_msg
            .expect("salvaged turn's assistant message should be in history");
        assert!(
            m.content.is_none(),
            "salvage must clear assistant_message.content to prevent anchoring + bloat; got content={:?}",
            m.content
        );
        assert!(
            m.tool_calls.as_ref().map(|tcs| !tcs.is_empty()).unwrap_or(false),
            "salvage must preserve tool_calls for dispatch"
        );
    }

    #[test]
    #[serial_test::serial]
    fn loop_does_not_salvage_on_malformed_tool_args() {
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("partial content"),
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspac",  // truncated mid-string
                    },
                }])),
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("per-turn-cap-no-salvage").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let result = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(3),
            None,
            Some(1000),
            Some(1000),
            std::collections::BTreeMap::new(),
            None,
        );

        let outcome = result.expect(
            "malformed args at the cap must recover (drop + nudge), not bail (#1221)",
        );
        assert!(matches!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted)
        ));
        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        assert!(
            !raw.lines().any(|line| {
                let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
                v.get("type").and_then(|t| t.as_str()) == Some("tool.completed")
            }),
            "a malformed tool call must never be dispatched, even under recovery"
        );
    }

    /// Regression: #406.
    #[test]
    #[serial_test::serial]
    fn loop_recovers_tool_call_from_xml_when_finish_reason_is_length() {
        let server = crate::test_support::GuardedMockServer::start();
        let _bail_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some(
                    "<tool_call>\
                    <function=read>\
                    <parameter=path>/workspace/x.txt</parameter>\
                    <parameter=offset>1</parameter>\
                    <parameter=limit>50</parameter>\
                    </function>\
                    </tool_call>",
                ),
                None,
                "length", // Pre-fix: hard error. Post-fix: promotion flips to tool_calls.
                100,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("xml-promote-length").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("recovered call from length-truncated response should drive the loop");

        assert!(
            crate::trajectory::recorded(tmp.path()).turns() > 1,
            "promotion must continue the loop even when finish_reason=length; got turns={}",
            crate::trajectory::recorded(tmp.path()).turns()
        );
    }

    /// Regression: #406.
    #[test]
    #[serial_test::serial]
    fn loop_recovers_tool_call_from_xml_in_reasoning_when_finish_reason_is_stop() {
        let server = crate::test_support::GuardedMockServer::start();
        let _bail_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(serde_json::json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 1700000000,
                "model": "ignored-by-test",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "reasoning_content":
                            "Now I should read the file:\n\
                            <tool_call>\
                            <function=read>\
                            <parameter=path>/workspace/x.txt</parameter>\
                            <parameter=offset>1</parameter>\
                            <parameter=limit>50</parameter>\
                            </function>\
                            </tool_call>",
                    },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110 },
            }));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("xml-promote-reason").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(BELOW_UNBROKEN_REPEAT), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("promoted XML tool call from reasoning_content should drive the loop");

        assert!(
            crate::trajectory::recorded(tmp.path()).turns() > 1,
            "reasoning-channel promotion must keep the loop alive past turn 1; got turns={}",
            crate::trajectory::recorded(tmp.path()).turns()
        );
        assert_eq!(outcome.terminal_reason, TerminalReason::MaxTurns);
    }


    /// Regression: #406 (reasoning carried into history).
    #[test]
    #[serial_test::serial]
    fn assistant_messages_in_history_never_carry_reasoning_content() {
        let server = crate::test_support::GuardedMockServer::start();
        // httpmock serves the first-registered matching mock, so the more specific
        // `turn2` is registered first: #1444.
        let _turn2 = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"role\":\"tool\"");
            then.status(200).json_body(chat_response_json(
                Some("done"),
                None,
                "stop",
                200,
                10,
            ));
        });
        let _turn1 = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"role\":\"user\"");
            then.status(200).json_body(serde_json::json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 1700000000,
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "reasoning_content": "Let me think about this and call a tool",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":1}",
                            },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 50, "total_tokens": 150 },
            }));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("reasoning-invariant").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("clean two-turn dispatch");

        // Pins the routing the registration order fixes: #1444.
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 2,
            "turn 1 must be answered by the tool_calls mock and turn 2 by the stop mock; \
             a higher count means turn1's mock is shadowing turn2's again"
        );
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);


        let assistant_msgs: Vec<&Message> = outcome
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .collect();
        assert!(
            !assistant_msgs.is_empty(),
            "expected at least one assistant message in history"
        );
        for (idx, m) in assistant_msgs.iter().enumerate() {
            assert!(
                m.reasoning_content.is_none(),
                "assistant message #{idx} in history must have reasoning_content=None \
                 (invariant: lmstudio.rs Message doc — request-side never emits it). \
                 Got: {:?}",
                m.reasoning_content
            );
        }
    }

    /// Regression: #415.
    #[test]
    #[serial_test::serial]
    fn loop_request_carries_max_tokens_cap() {
        let server = crate::test_support::GuardedMockServer::start();
        let captured = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"max_tokens\":10000");
            then.status(200).json_body(chat_response_json(
                Some("done"),
                None,
                "stop",
                100,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("max-tokens-cap").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("hi")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, Some(10_000), Some(10_000), std::collections::BTreeMap::new(), None)
            .expect("clean single-turn dispatch");

        captured.assert();
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1);
    }

    /// The mock is keyed on 3000, so a request carrying the interval fails: #2164.
    #[test]
    #[serial_test::serial]
    fn max_tokens_per_call_bounds_the_answer_region_on_a_fresh_turns_first_call() {
        let server = crate::test_support::GuardedMockServer::start();
        let captured = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"max_tokens\":3000");
            then.status(200).json_body(chat_response_json(
                Some("done"),
                None,
                "stop",
                100,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("answer-bound-first-call").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("hi")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        run(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, Some(3000), Some(100), std::collections::BTreeMap::new(), None,
        )
        .expect("a fresh turn's first call, sent under the answer bound, dispatches cleanly");

        captured.assert();
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn loop_runs_against_mock_and_terminates_on_stop() {
        let server = crate::test_support::GuardedMockServer::start();
        let stop_mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("done"),
                None,
                "stop",
                1234,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("compaction-smoke").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![
            Message::system("you are a test assistant"),
            Message::user("hi"),
        ];
        let tools = [Tool::Read, Tool::Edit, Tool::Bash];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("loop should terminate cleanly on first-turn stop");

        stop_mock.assert();
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1);
        assert_eq!(crate::trajectory::recorded(tmp.path()).compactions(), 0);
        assert_eq!(crate::trajectory::recorded(tmp.path()).tokens.prompt, 1234);
        assert_eq!(crate::trajectory::recorded(tmp.path()).tokens.reasoning, None);
        assert_eq!(crate::trajectory::recorded(tmp.path()).tokens.cached, None);
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    }

    /// Why: #1444.
    #[test]
    fn loop_accumulates_reasoning_and_cached_tokens_across_turns_tri_state() {
        let server = crate::test_support::GuardedMockServer::start();
        // httpmock serves the first-registered matching mock, so the more specific
        // `turn2` is registered first: #1444.
        let turn2 = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"role\":\"tool\"");
            then.status(200).json_body(serde_json::json!({
                "id": "chatcmpl-2",
                "object": "chat.completion",
                "created": 1700000001,
                "model": "ignored-by-test",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "done" },
                    "finish_reason": "stop",
                }],
                "usage": {
                    "prompt_tokens": 200,
                    "completion_tokens": 350,
                    "total_tokens": 550,
                    "completion_tokens_details": { "reasoning_tokens": 300 },
                },
            }));
        });
        let turn1 = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"role\":\"user\"");
            then.status(200).json_body(serde_json::json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1700000000,
                "model": "ignored-by-test",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "read", "arguments": "{\"path\":\"/workspace/x.txt\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 600,
                    "total_tokens": 700,
                    "completion_tokens_details": { "reasoning_tokens": 500 },
                    "prompt_tokens_details": { "cached_tokens": 20 },
                },
            }));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("reasoning-tokens-accum").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![
            Message::system("you are a test assistant"),
            Message::user("read x.txt"),
        ];
        let tools = [Tool::Read, Tool::Edit, Tool::Bash];

        let cfg = compaction::CompactionConfig::never_compact();
        run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("two-turn loop should terminate cleanly on turn 2's stop");

        turn1.assert();
        turn2.assert();
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 2);
        assert_eq!(crate::trajectory::recorded(tmp.path()).tokens.completion, 950, "600 + 350 — reasoning_tokens is INCLUDED, not additional");
        assert_eq!(crate::trajectory::recorded(tmp.path()).tokens.reasoning, Some(800), "500 + 300 summed across both turns");
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).tokens.cached,
            Some(20),
            "only turn 1 reported cached_tokens; turn 2's silence must not reset or corrupt it"
        );
    }

    #[test]
    fn loop_triggers_compaction_when_threshold_crossed() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 1000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };

        let server = crate::test_support::GuardedMockServer::start();

        let _primary_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                5000, // above 1000-token threshold
                50,
            ));
        });

        let compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                // Long enough to install: #1389.
                Some(
                    "Summary: the assistant repeatedly issued a read tool call against the \
                     workspace file and inspected the returned contents. No decisions were \
                     finalized and no files were modified. The next concrete action is to \
                     continue reading and then act on what the file contains.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("compaction-fire").tempdir().unwrap();
        std::fs::create_dir_all(tmp.path()).unwrap();

        let mut traj = Trajectory::open(tmp.path());
        let mut initial = vec![Message::system("test system"), Message::user("seed")];
        // Keeps each compaction's middle larger than the summary: #1389.
        let pad = "context detail that occupies transcript space ".repeat(6);
        for i in 0..3 {
            initial.push(Message::user(format!("padding user {i}: {pad}")));
            initial.push(Message::assistant(format!("padding assistant {i}: {pad}")));
        }
        let tools = [Tool::Read];

        let outcome = run(&client, &client, "test-primary", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None);

        assert!(
            compactor_mock.hits() >= 1,
            "compactor model was never invoked despite threshold being crossed; \
             compactor hits={}",
            compactor_mock.hits()
        );

        if outcome.is_ok() {
            assert!(
                crate::trajectory::recorded(tmp.path()).compactions() >= 1,
                "runtime returned Ok but compactions counter is 0 \
                 despite mock recording {} compactor hit(s) — \
                 telemetry drift",
                compactor_mock.hits()
            );
        }
    }

    /// Regression: #1187 (compaction routed through the remote client).
    #[test]
    fn compaction_uses_compactor_client_not_primary_client() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 1000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };

        let primary_server = crate::test_support::GuardedMockServer::start();
        let compactor_server = crate::test_support::GuardedMockServer::start();

        let _primary_mock = primary_server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                5000, // above 1000-token threshold
                50,
            ));
        });
        let compactor_mock = compactor_server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                // Long enough to install: #1389.
                Some(
                    "Summary: the assistant repeatedly issued a read tool call against the \
                     workspace file and inspected the returned contents. No decisions were \
                     finalized and no files were modified. The next concrete action is to \
                     continue reading and then act on what the file contains.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", primary_server.base_url()));
        let compactor_client =
            LmStudioClient::with_base_url(format!("{}/v1", compactor_server.base_url()));

        let tmp = tempfile::Builder::new().prefix("compaction-client-split").tempdir().unwrap();
        std::fs::create_dir_all(tmp.path()).unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let mut initial = vec![Message::system("test system"), Message::user("seed")];
        // Keeps each compaction's middle larger than the summary: #1389.
        let pad = "context detail that occupies transcript space ".repeat(6);
        for i in 0..3 {
            initial.push(Message::user(format!("padding user {i}: {pad}")));
            initial.push(Message::assistant(format!("padding assistant {i}: {pad}")));
        }
        let tools = [Tool::Read];

        let _outcome = run(
            &client,
            &compactor_client,
            "test-primary",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(100),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        );

        assert!(
            compactor_mock.hits() >= 1,
            "compaction must route through compactor_client (the local-LMStudio \
             server), not the primary/remote client — got 0 hits on the \
             compactor server, meaning compaction either never fired or was \
             misrouted to the primary client"
        );
    }

    /// Regression: #854.
    #[test]
    fn stale_frozen_prompt_tokens_forces_compaction_and_fires_event_once() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 5000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };

        let server = crate::test_support::GuardedMockServer::start();
        let _primary = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                4000, // FROZEN, below the 5000 threshold
                50,
            ));
        });
        let compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                // Long enough to install: #1389.
                Some(
                    "Summary: the assistant repeatedly issued a read tool call against the \
                     workspace file and inspected the returned contents. No decisions were \
                     finalized and no files were modified. The next concrete action is to \
                     continue reading and then act on what the file contains.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("stale-compaction").tempdir().unwrap();
        std::fs::create_dir_all(tmp.path()).unwrap();
        let mut traj = Trajectory::open(tmp.path());

        let big = "x".repeat(8000);
        let mut initial = vec![Message::system("test system"), Message::user("seed")];
        for i in 0..3 {
            initial.push(Message::user(format!("padding {i} {big}")));
            initial.push(Message::assistant(format!("ack {i}")));
        }
        let tools = [Tool::Read];

        // Six turns bound it to a single stale episode.
        let _outcome = run(&client, &client, "test-primary", initial, &tools, &mut traj, false, &cfg, Some(6), None, None, None, std::collections::BTreeMap::new(), None);

        assert!(
            compactor_mock.hits() >= 1,
            "frozen-below-threshold prompt_tokens did NOT drive a compaction \
             (the #854 bug); compactor hits={}",
            compactor_mock.hits()
        );

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory file must exist");
        let stale_events: Vec<_> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "dispatch.context.stale_tokens")
            .collect();
        assert_eq!(
            stale_events.len(),
            1,
            "expected exactly one dispatch.context.stale_tokens event for one \
             stale episode, got {}",
            stale_events.len()
        );
        assert_eq!(stale_events[0]["frozen_value"], 4000);

        // No lower bound on the estimate: occupancy is measured every turn now: #2792.
        let estimate = stale_events[0]["estimate"].as_u64().unwrap();
        let reported_messages = stale_events[0]["message_count"]
            .as_u64()
            .or_else(|| stale_events[0]["messages"].as_u64())
            .expect("the event must report the thread size it measured");
        // Bounds a real measurement passes and a placeholder fails: #2792.
        assert!(
            estimate > reported_messages,
            "a chars/4 measure of {reported_messages} messages must exceed the \
             message count itself: got {estimate}"
        );
        assert!(
            estimate >= 250,
            "the event must carry a real measurement of this fixture's padded \
             thread, not a placeholder: got {estimate}"
        );
    }

    /// Why: #377.
    #[test]
    fn loop_bails_with_escalation_when_compaction_limit_reached() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 1000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: Some(1),
            custom_instructions: None,
        };

        let server = crate::test_support::GuardedMockServer::start();

        let _primary_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                5000,
                50,
            ));
        });

        let compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                // Long enough to install: #1389.
                Some(
                    "Summary: the assistant repeatedly issued a read tool call against the \
                     workspace file and inspected the returned contents. No decisions were \
                     finalized and no files were modified. The next concrete action is to \
                     continue reading and then act on what the file contains.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("compaction-bail").tempdir().unwrap();
        std::fs::create_dir_all(tmp.path()).unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let mut initial = vec![Message::system("test system"), Message::user("seed")];
        // Keeps each compaction's middle larger than the summary: #1389.
        let pad = "context detail that occupies transcript space ".repeat(6);
        for i in 0..3 {
            initial.push(Message::user(format!("padding user {i}: {pad}")));
            initial.push(Message::assistant(format!("padding assistant {i}: {pad}")));
        }
        let tools = [Tool::Read];

        let outcome = run(&client, &client, "test-primary", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("bail should produce Ok with EscalationTriggered, not Err");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CompactionLimitReached),
            "bail must produce the specific escalation variant, not a generic terminal"
        );
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).compactions(), 1,
            "the bound-crossing compaction is counted"
        );
        assert_eq!(
            compactor_mock.hits(),
            1,
            "exactly one compactor call before the bail"
        );
        assert!(
            !outcome.messages.is_empty(),
            "LoopOutcome.messages must carry salvageable state for frontier handoff"
        );
    }

    #[test]
    fn loop_does_not_bail_when_bail_after_compactions_is_none() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 1000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };

        let server = crate::test_support::GuardedMockServer::start();
        let _primary_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    // `echo`, not `read`: repeated re-reads end the run on their own: #3013.
                    "function": {
                        "name": "echo",
                        "arguments": "{\"text\":\"still working\"}",
                    },
                }])),
                "tool_calls",
                5000,
                50,
            ));
        });
        let _compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                // Long enough to install: #1389.
                Some(
                    "Summary: the assistant repeatedly issued a read tool call against the \
                     workspace file and inspected the returned contents. No decisions were \
                     finalized and no files were modified. The next concrete action is to \
                     continue reading and then act on what the file contains.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("compaction-no-bail").tempdir().unwrap();
        std::fs::create_dir_all(tmp.path()).unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let mut initial = vec![Message::system("test system"), Message::user("seed")];
        // Keeps each compaction's middle larger than the summary: #1389.
        let pad = "context detail that occupies transcript space ".repeat(6);
        for i in 0..3 {
            initial.push(Message::user(format!("padding user {i}: {pad}")));
            initial.push(Message::assistant(format!("padding assistant {i}: {pad}")));
        }
        let tools = [Tool::Echo];

        let outcome = run(&client, &client, "test-primary", initial, &tools, &mut traj, false, &cfg, Some(BELOW_UNBROKEN_REPEAT), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("loop should hit MAX_TURNS, not error");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::MaxTurns,
            "with bail_after_compactions=None, MAX_TURNS is the only bound that fires"
        );
        assert!(
            crate::trajectory::recorded(tmp.path()).compactions() >= 1,
            "compaction still fires; bail just doesn't kick in"
        );
    }

    pub(super) fn productive_compaction_cfg() -> compaction::CompactionConfig {
        compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 5_000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        }
    }

    pub(super) const SHORT_SUMMARY: &str = "Summary of prior work: the four implementation files were read and understood. Their contents are captured in the plan above. Do not read them again; make the edits the plan calls for and run the tests to finish the task.";

    fn read_call_json(path: &str) -> serde_json::Value {
        serde_json::json!([{
            "id": "call_1",
            "type": "function",
            "function": {
                "name": "read",
                "arguments": format!("{{\"path\":\"{path}\",\"offset\":1,\"limit\":0}}"),
            },
        }])
    }

    pub(super) fn seeded_thread() -> Vec<Message> {
        let filler = "seed content ".repeat(80);
        (0..10)
            .map(|i| {
                if i == 0 {
                    Message::system("test system")
                } else {
                    Message::user(format!("turn {i}: {filler}"))
                }
            })
            .collect()
    }

    /// Why: #3013.
    #[test]
    #[serial_test::serial]
    fn a_run_that_rereads_the_same_files_after_every_productive_compaction_escalates() {
        let server = crate::test_support::GuardedMockServer::start();
        let four_reads = serde_json::json!(["a", "b", "c", "d"].map(|f| serde_json::json!({
            "id": format!("call_{f}"),
            "type": "function",
            "function": {"name": "read", "arguments": format!("{{\"path\":\"/workspace/{f}.txt\",\"offset\":1,\"limit\":0}}")},
        })));
        let _primary = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(None, Some(four_reads.clone()), "tool_calls", 9_000, 50));
        });
        let compactor = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(Some(SHORT_SUMMARY), None, "stop", 500, 30));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("reread-loop").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let outcome = run(
            &client, &client, "test-primary", seeded_thread(), &[Tool::Read], &mut traj, false,
            &productive_compaction_cfg(), Some(40), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("escalation is a graceful terminal, not an error");
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CompactionRereadLoop),
        );
        let recorded = crate::trajectory::recorded(tmp.path());
        assert!(recorded.turns() <= 8, "bounded near the threshold, not max_turns: turns={}", recorded.turns());
        assert!(compactor.hits() >= 5, "every compaction ran: {}", compactor.hits());
        assert!(recorded.compactions() >= 5, "and INSTALLED: {}", recorded.compactions());
        let raw = std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl")).unwrap();
        assert!(raw.contains("escalation_compaction_reread_loop"), "the reason is on the record");
        assert!(!raw.contains("compaction.unproductive"), "each compaction was productive");
    }

    #[test]
    #[serial_test::serial]
    fn a_run_that_reads_new_files_after_each_compaction_is_not_escalated() {
        let server = crate::test_support::GuardedMockServer::start();
        // Registered newest first: a body naming several files matches the newest.
        const FILES: usize = 9;
        let mut mocks = Vec::new();
        for i in (0..FILES).rev() {
            let (needle, reply) = if i == 0 {
                (String::new(), read_call_json("/workspace/f0.txt"))
            } else {
                (format!("/workspace/f{}.txt", i - 1), read_call_json(&format!("/workspace/f{i}.txt")))
            };
            let last = i == FILES - 1;
            mocks.push(server.mock(move |when, then| {
                let w = when.method(POST).path("/v1/chat/completions").body_contains("\"model\":\"test-primary\"");
                if !needle.is_empty() {
                    w.body_contains(&needle);
                }
                if last {
                    then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 9_000, 5));
                } else {
                    then.status(200).json_body(chat_response_json(None, Some(reply.clone()), "tool_calls", 9_000, 50));
                }
            }));
        }
        let compactor = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(Some(SHORT_SUMMARY), None, "stop", 500, 30));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("reread-inverse").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let outcome = run(
            &client, &client, "test-primary", seeded_thread(), &[Tool::Read], &mut traj, false,
            &productive_compaction_cfg(), Some(40), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("the run completes");
        let installed = crate::trajectory::recorded(tmp.path()).compactions();
        assert!(installed >= 6, "the scenario must INSTALL compactions repeatedly: {installed} (compactor hits {})", compactor.hits());
        assert_ne!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CompactionRereadLoop),
            "new files after each compaction are progress"
        );
    }

    // Each pins that a nudge reaches the next request; deleting the production
    // line left the suite green before these.

    /// Registered first, so the run ends `Stop` only if the nudge reached a request.
    fn stop_when_request_carries(server: &crate::test_support::GuardedMockServer, nudge: &'static str, looping: serde_json::Value) {
        let _nudge_mock = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").body_contains("\"model\":\"test-primary\"").body_contains(nudge);
            then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 100, 5));
        });
        let _looping_mock = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(looping.clone());
        });
    }

    fn assert_nudge_reached_the_request(outcome: &LoopOutcome, kind: &str, tmp: &std::path::Path) {
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::Stop,
            "the run ends only if a request carried the nudge; MaxTurns means it never did"
        );
        let raw = std::fs::read_to_string(tmp.join(".darkmux-runtime").join("trajectory.jsonl")).unwrap();
        assert!(
            raw.lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v["type"] == "dispatch.feedback.injected")
                .any(|v| v["signal_kinds"].as_array().is_some_and(|k| k.iter().any(|x| x == kind))),
            "and the injection is recorded under `{kind}`"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_tool_failure_cascade_nudge_reaches_the_next_request() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let server = crate::test_support::GuardedMockServer::start();
        stop_when_request_carries(
            &server,
            "the tool or its environment failing",
            chat_response_json(None, Some(read_call_json("/workspace/no-such-file.txt")), "tool_calls", 100, 10),
        );
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("nudge-cascade").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let outcome = run(
            &client, &client, "test-primary", vec![Message::system("s"), Message::user("go")], &[Tool::Read], &mut traj,
            false, &compaction::CompactionConfig::never_compact(), Some(12), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("the run completes");
        assert_nudge_reached_the_request(&outcome, "tool_failure_cascade", tmp.path());
    }

    #[test]
    #[serial_test::serial]
    fn a_reasoning_loop_nudge_reaches_the_next_request() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let server = crate::test_support::GuardedMockServer::start();
        let same_thought = "<think>I should read the file again to be sure what it says before I do anything else at all here.</think>";
        stop_when_request_carries(
            &server,
            "revisited the same line of reasoning",
            chat_response_json(
                Some(same_thought),
                Some(serde_json::json!([{
                    "id": "call_r", "type": "function",
                    "function": {"name": "echo", "arguments": "{\"text\":\"again\"}"},
                }])),
                "tool_calls",
                100,
                10,
            ),
        );
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("nudge-reasoning").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let outcome = run(
            &client, &client, "test-primary", vec![Message::system("s"), Message::user("go")], &[Tool::Echo], &mut traj,
            false, &compaction::CompactionConfig::never_compact(), Some(12), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("the run completes");
        assert_nudge_reached_the_request(&outcome, "reasoning_loop", tmp.path());
    }

    #[test]
    #[serial_test::serial]
    fn a_post_compaction_nudge_reaches_the_next_request() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let server = crate::test_support::GuardedMockServer::start();
        let _compactor = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(Some(SHORT_SUMMARY), None, "stop", 500, 30));
        });
        // `echo`, not `read`: repeated re-reads end the run on their own: #3013.
        stop_when_request_carries(
            &server,
            "Working memory was just compressed",
            chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_e", "type": "function",
                    "function": {"name": "echo", "arguments": "{\"text\":\"working\"}"},
                }])),
                "tool_calls",
                9_000,
                50,
            ),
        );
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("nudge-compaction").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let outcome = run(
            &client, &client, "test-primary", seeded_thread(), &[Tool::Echo], &mut traj,
            false, &productive_compaction_cfg(), Some(12), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("the run completes");
        assert_nudge_reached_the_request(&outcome, "post_compaction", tmp.path());
    }

    /// Hand-rolled: httpmock cannot express "bytes stop".
    fn silent_then_clean_server() -> String {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for (n, conn) in listener.incoming().enumerate() {
                let Ok(mut sock) = conn else { return };
                std::thread::spawn(move || {
                    let mut head = std::io::BufReader::new(sock.try_clone().unwrap());
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        if head.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    let _ = head.read_exact(&mut body);
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n");
                    let frame = |sock: &mut std::net::TcpStream, payload: String| {
                        let _ = sock.write_all(format!("{:x}\r\n{payload}\r\n", payload.len()).as_bytes());
                        let _ = sock.flush();
                    };
                    if n == 0 {
                        frame(&mut sock, "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"<think>working through the problem step by step\"}}]}\n\n".to_string());
                        std::thread::sleep(std::time::Duration::from_secs(4));
                    } else {
                        frame(&mut sock, "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n".to_string());
                        frame(&mut sock, "data: [DONE]\n\n".to_string());
                        let _ = sock.write_all(b"0\r\n\r\n");
                    }
                });
            }
        });
        format!("http://{addr}/v1")
    }

    #[test]
    #[serial_test::serial]
    fn a_silent_stream_hands_back_what_it_produced_instead_of_failing_the_dispatch() {
        let url = silent_then_clean_server();
        let client = LmStudioClient::with_base_url_and_read_timeout(url, std::time::Duration::from_millis(400));
        let tmp = tempfile::Builder::new().prefix("silent-arm").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let outcome = run_with_sleeper(
            &client, &client, "m", vec![Message::system("s"), Message::user("go")], &[Tool::Read], &mut traj, true,
            &compaction::CompactionConfig::never_compact(), Some(6), None, Some(9_000), Some(1_000), Some(1_000),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a silent endpoint must not fail the dispatch");
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop, "the run carried on after the silent call");
        let raw = std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl")).unwrap();
        let first_completed = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["type"] == "model.completed")
            .expect("the silent call is recorded");
        assert_eq!(first_completed["finish_reason"], "length", "a cut call closes as length");
        assert!(first_completed["usage"].is_null(), "no usage arrived: {first_completed}");
        assert!(first_completed["completion_estimate"].as_u64().unwrap_or(0) > 0, "its tokens are still counted: {first_completed}");
    }

    /// Regression: #2793. Loop grain, because unit tests left the wiring unpinned.
    #[test]
    #[serial_test::serial]
    fn compaction_that_never_gets_below_its_own_trigger_is_reported_once() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 1,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let server = crate::test_support::GuardedMockServer::start();
        let pad = "tool output ".repeat(200);
        let _primary = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "read",
                        "arguments": "{\"path\":\"/workspace/x.txt\",\"offset\":1,\"limit\":0}",
                    },
                }])),
                "tool_calls",
                9_000,
                50,
            ));
        });
        let _compactor = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                Some(&format!("Summary of prior work. {pad}")),
                None,
                "stop",
                500,
                30,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("unproductive").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let filler = "seed content ".repeat(80);
        let initial: Vec<Message> = (0..10)
            .map(|i| {
                if i == 0 {
                    Message::system("test system")
                } else {
                    Message::user(format!("turn {i}: {filler}"))
                }
            })
            .collect();
        let tools = [Tool::Read];

        let outcome = run(
            &client, &client, "test-primary", initial, &tools, &mut traj, false,
            &cfg, Some(12), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("escalation is a graceful terminal, not an error");

        // Escalated, not just reported: #2805.
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CompactionUnproductive),
            "an unproductive-compaction episode must hand off to the frontier, \
             not keep burning turns"
        );
        assert!(
            crate::trajectory::recorded(tmp.path()).turns() < 12,
            "it must escalate BEFORE max_turns, else it is not bounding anything: \
             turns={}",
            crate::trajectory::recorded(tmp.path()).turns()
        );

        let raw = std::fs::read_to_string(
            tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
        )
        .expect("trajectory must exist");
        let events: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let unproductive: Vec<_> = events
            .iter()
            .filter(|v| v["type"] == "compaction.unproductive")
            .collect();
        let compactions = events.iter().filter(|v| v["type"] == "compaction").count();

        assert!(
            compactions >= UNPRODUCTIVE_COMPACTION_TURNS as usize,
            "the scenario must actually compact repeatedly, else it pins nothing: \
             {compactions} compactions"
        );
        assert_eq!(
            unproductive.len(),
            1,
            "an episode is reported ONCE, not per turn — a per-turn line would \
             bury the run it is describing. got {} events",
            unproductive.len()
        );
        let ev = unproductive[0];
        assert!(
            ev["tokens_after"].as_u64().unwrap() >= ev["trigger_tokens"].as_u64().unwrap(),
            "the reported state IS 'still at or above the trigger': {ev}"
        );
        assert_eq!(
            ev["consecutive"].as_u64().unwrap(),
            UNPRODUCTIVE_COMPACTION_TURNS as u64,
            "it fires at the threshold, not later"
        );
    }

    /// Regression: #2792 (the resume site was unpinned).
    #[test]
    #[serial_test::serial]
    fn resume_catch_up_skips_a_refused_compaction_instead_of_killing_the_dispatch() {
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 5_000,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let server = crate::test_support::GuardedMockServer::start();
        let _primary = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-primary\"");
            then.status(200)
                .json_body(chat_response_json(Some("done"), None, "stop", 900, 20));
        });
        let compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                Some(
                    "Summary: the assistant issued a read against the workspace and \
                     inspected the result. Nothing was finalized and no files changed. \
                     The next action is to continue reading and then act on the contents.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-skip").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Read];

        let huge = "x".repeat(120_000);
        let assistant_turn = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read".into(),
                    arguments: "{\"path\":\"/workspace/x.txt\"}".into(),
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let checkpoint_messages = vec![
            Message::system("test system"),
            Message::user("seed"),
            Message::user("small middle ".repeat(20)),
            Message::assistant("ok"),
            Message::user("go"),
            assistant_turn,
            Message::tool_result("call_1", "read", &huge),
        ];

        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".into(),
            messages: checkpoint_messages,
            turns: 2,
            total_completion_tokens: 40,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(vec![ToolCall {
                id: "call_2".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read".into(),
                    arguments: "{\"path\":\"/workspace/y.txt\"}".into(),
                },
                extra_content: None,
            }]),
            pending_tool_calls_seq_base: 1,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        run_with_sleeper(
            &client, &client, "test-primary", vec![], &tools, &mut traj, false, &cfg,
            Some(4), None, None, None, Some(u32::MAX), None,
            std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect(
            "a resume catch-up compaction the thread shape makes impossible must be \
             SKIPPED, not fatal — propagating it discards the checkpoint's banked work",
        );

        assert!(
            compactor_mock.hits() >= 1,
            "the scenario must actually have attempted a catch-up compaction"
        );

        let raw = std::fs::read_to_string(
            tmp.path().join(".darkmux-runtime").join("trajectory.jsonl"),
        )
        .expect("trajectory must exist");
        let events: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let skipped = events.iter().filter(|v| v["type"] == "compaction.skipped").count();
        let installed = events.iter().filter(|v| v["type"] == "compaction").count();

        assert!(skipped >= 1, "the refused catch-up compaction must be recorded");
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).compactions() as usize, installed,
            "the counter must equal INSTALLED compactions ({installed}), not installs \
             plus the {skipped} refused catch-up attempt(s)"
        );
    }

    #[test]
    #[serial_test::serial]
    fn resume_catch_up_compaction_honors_bail_after_compactions() {
        use crate::lmstudio::{LmStudioClient, Message};
        use crate::tools::Tool;
        use crate::trajectory::Trajectory;

        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");

        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 1,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::Narrative,
            bail_after_compactions: Some(1),
            custom_instructions: None,
        };

        let server = crate::test_support::GuardedMockServer::start();
        let primary_mock = server.mock_expect_zero(
            "must NEVER be hit — escalating means the resume never reaches the main loop's \
             first post-resume request at all; assert_hits(0) below already pins this, this \
             declares the zero legitimate to GuardedMockServer too",
            |when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .body_contains("\"model\":\"test-primary\"");
                then.status(200).json_body(chat_response_json(Some("should not be reached"), None, "stop", 100, 5));
            },
        );
        let compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200).json_body(chat_response_json(
                Some(
                    "Summary: the assistant repeatedly issued a read tool call against the \
                     workspace file and inspected the returned contents. No decisions were \
                     finalized and no files were modified. The next concrete action is to \
                     continue reading and then act on what the file contains.",
                ),
                None,
                "stop",
                500,
                30,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-bail").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Read];

        let make_call = |id: &str, offset: u32| ToolCall {
            id: id.to_string(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall {
                name: "read".into(),
                arguments: format!("{{\"path\":\"/workspace/x.txt\",\"offset\":{offset},\"limit\":1}}"),
            },
            extra_content: None,
        };
        let c1 = make_call("call_1", 1);
        let c2 = make_call("call_2", 2);
        let assistant_turn = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![c1.clone(), c2.clone()]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        // Keeps each compaction's middle larger than the summary: #1389.
        let pad = "context detail that occupies transcript space ".repeat(6);
        let mut checkpoint_messages = vec![Message::system("test system"), Message::user(format!("seed: {pad}"))];
        for i in 0..3 {
            checkpoint_messages.push(Message::user(format!("padding user {i}: {pad}")));
            checkpoint_messages.push(Message::assistant(format!("padding assistant {i}: {pad}")));
        }
        checkpoint_messages.push(assistant_turn);
        checkpoint_messages.push(Message::tool_result("call_1", "read", "<call 1 result>"));

        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: checkpoint_messages,
            turns: 2,
            total_completion_tokens: 40,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(vec![c2]),
            pending_tool_calls_seq_base: 1,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-primary", vec![], &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect("bail should produce Ok with EscalationTriggered, not Err");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CompactionLimitReached),
            "the resume catch-up's own compaction must escalate at the bound, not just the \
             main loop's"
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).compactions(), 1, "the bound-crossing compaction is counted");
        assert_eq!(compactor_mock.hits(), 1, "exactly one compactor call, during catch-up");
        primary_mock.assert_hits(0);
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn a_lexically_repaired_resume_catch_up_compaction_is_flagged_on_the_trajectory_event() {
        std::env::remove_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS");
        std::env::remove_var("DARKMUX_TURN_DELAY_MS");
        let cfg = compaction::CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 1,
            compactor_model: Some("test-compactor".to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: compaction::CompactionStrategy::StructuredSlot,
            bail_after_compactions: Some(1),
            custom_instructions: None,
        };
        let server = crate::test_support::GuardedMockServer::start();
        let primary_mock = server.mock_expect_zero(
            "never hit: the catch-up compaction crosses the bound of 1 before the first post-resume request",
            |when, then| {
                when.method(POST)
                    .path("/v1/chat/completions")
                    .body_contains("\"model\":\"test-primary\"");
                then.status(200).json_body(chat_response_json(Some("should not be reached"), None, "stop", 100, 5));
            },
        );
        let truncated = r#"{"objective": "finish", "current_truth": {}, "compaction_metadata": {"schema_version": "0.1", "generation": 1, "source_message_count": 3}, "completed_decisions": "decision one; decis"#;
        let compactor_mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("\"model\":\"test-compactor\"");
            then.status(200)
                .json_body(chat_response_json(Some(truncated), None, "length", 500, 30));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("resume-repaired").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let tools = [Tool::Read];

        let make_call = |id: &str, offset: u32| ToolCall {
            id: id.to_string(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall {
                name: "read".into(),
                arguments: format!("{{\"path\":\"/workspace/x.txt\",\"offset\":{offset},\"limit\":1}}"),
            },
            extra_content: None,
        };
        let c1 = make_call("call_1", 1);
        let c2 = make_call("call_2", 2);
        let assistant_turn = Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![c1, c2.clone()]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let pad = "context detail that occupies transcript space ".repeat(6);
        let mut checkpoint_messages = vec![Message::system("test system"), Message::user(format!("seed: {pad}"))];
        for i in 0..3 {
            checkpoint_messages.push(Message::user(format!("padding user {i}: {pad}")));
            checkpoint_messages.push(Message::assistant(format!("padding assistant {i}: {pad}")));
        }
        checkpoint_messages.push(assistant_turn);
        checkpoint_messages.push(Message::tool_result("call_1", "read", "<call 1 result>"));
        let resume_checkpoint = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".to_string(),
            messages: checkpoint_messages,
            turns: 2,
            total_completion_tokens: 40,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(vec![c2]),
            pending_tool_calls_seq_base: 1,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };

        let outcome = run_with_sleeper(
            &client, &client, "test-primary", vec![], &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, Some(u32::MAX), None, std::collections::BTreeMap::new(), None,
            tmp.path(), "test-role", Some(resume_checkpoint), &RealSleeper,
        )
        .expect("the bound produces Ok with EscalationTriggered");
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CompactionLimitReached),
            "fixture sanity: the catch-up compaction installed and crossed the bound"
        );
        assert_eq!(compactor_mock.hits(), 1, "exactly one compactor call, during catch-up");
        primary_mock.assert_hits(0);

        let raw = std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl")).unwrap();
        let installed: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .filter(|v: &serde_json::Value| v["type"] == "compaction")
            .collect();
        assert_eq!(installed.len(), 1, "exactly the catch-up's compaction installed: {raw}");
        assert_eq!(
            installed[0]["lexically_repaired"], true,
            "the catch-up's installed compaction event must carry the repair flag: {}", installed[0]
        );
    }


    /// Regression: #414.
    #[test]
    #[serial_test::serial]
    fn loop_recovers_from_length_stall_when_content_empty_and_no_tool_calls() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|req| {
                    let body = req.body.as_deref().and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");
                    !body.contains("darkmux-runtime] Your previous response")
                });
            then.status(200).json_body(chat_response_json(
                None,                       // content = null
                None,                       // no tool_calls
                "length",                   // per-call cap fired
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });
        let _stop = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("darkmux-runtime] Your previous response");
            then.status(200).json_body(chat_response_json(
                Some("answered after the nudge"),
                None,
                "stop",
                150,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("stall-recover").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("answer the question")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, Some(10_000), Some(1000), std::collections::BTreeMap::new(), None)
            .expect("stall recovery should drive the loop to Stop, not Err");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::Stop,
            "post-nudge turn produced clean stop"
        );
        assert!(
            crate::trajectory::recorded(tmp.path()).turns() >= 2,
            "expected at least 2 turns (stall + recovery); got {}",
            crate::trajectory::recorded(tmp.path()).turns()
        );
        let assistant_msgs: Vec<&Message> = outcome
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .collect();
        assert_eq!(
            assistant_msgs.len(),
            1,
            "stalled turn must be popped from history; got {} assistant msgs",
            assistant_msgs.len()
        );
        assert_eq!(
            assistant_msgs[0].content.as_deref(),
            Some("answered after the nudge"),
            "the surviving assistant message is the post-recovery one"
        );
        let nudge_present = outcome
            .messages
            .iter()
            .any(|m| m.role == "system" && m.content.as_deref().map(|c| c.contains("[darkmux-runtime]")).unwrap_or(false));
        assert!(nudge_present, "nudge system message must be present in final conversation");
    }

    /// The capped turn is kept, not dropped: #1221.
    #[test]
    #[serial_test::serial]
    fn length_with_content_at_cap_keeps_the_turn_and_asks_for_a_conclusion() {
        // Bounded, so a regression that loops forever fails: #3833.
        crate::test_support::within(std::time::Duration::from_secs(30), || {
        let server = crate::test_support::GuardedMockServer::start();
        let _truncated = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("here is half my answer before I got cut o"),  // real partial content
                None,
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("length-truncated").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("verbose answer")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, Some(1000), Some(1000), std::collections::BTreeMap::new(), None)
            .expect("an at-cap truncation must recover, not kill the dispatch (#1221)");

        assert!(
            matches!(
                outcome.terminal_reason,
                TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted)
            ),
            "budget exhaustion on a repeating cap-cliff must escalate cleanly, got {:?}",
            outcome.terminal_reason
        );
        // Repetition stops the turn and hands off with everything attached: #1221.
        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let traj = std::fs::read_to_string(&traj_file).expect("trajectory written");
        let checkpoints: Vec<serde_json::Value> = traj
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["type"] == "dispatch.checkpoint")
            .collect();
        let verdicts: Vec<String> = checkpoints
            .iter()
            .filter_map(|e| e["verdict"].as_str().map(str::to_string))
            .collect();
        let continues = verdicts.iter().filter(|v| *v == "continue").count();
        assert!(
            continues >= 5,
            "the truncated calls must ACCUMULATE, not be discarded one by one — \
             only {continues} `continue` checkpoint(s) in {} verdict(s): {verdicts:?}",
            verdicts.len()
        );
        assert!(
            verdicts.iter().any(|v| v == "conclude"),
            "the gate must eventually SEE the repetition — verdicts were {verdicts:?}"
        );
        // The bound comes from `active_bound`: #2165, #2171.
        for cp in &checkpoints {
            assert_eq!(
                cp["bound"]["kind"], serde_json::json!("max_tokens_per_call"),
                "every checkpoint record in this reasoning-free fixture must name the answer                  bound (max_tokens_per_call) it was actually governed by, got {cp:?}"
            );
            assert_eq!(
                cp["bound"]["value"], serde_json::json!(1000),
                "the answer bound this test set via max_tokens_per_call, got {cp:?}"
            );
        }
        let delivered = outcome
            .final_answer
            .clone()
            .filter(|a| !a.trim().is_empty())
            .or_else(|| {
                outcome
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == "assistant")
                    .and_then(|m| m.content.clone())
            })
            .unwrap_or_default();
        let kept = delivered.matches("half my answer").count();
        assert!(
            kept >= 5,
            "escalating must carry the accumulation, not delete it — the operator \
             got {kept} occurrence(s) of the work: {:?}",
            &delivered[..delivered.len().min(120)]
        );
        // The check-in is silent; a model told about a budget stops early: #1221.
        let budget_messages = outcome
            .messages
            .iter()
            .filter(|m| {
                m.role == "system"
                    && m.content
                        .as_deref()
                        .map(|c| c.contains("budget") || c.contains("reasoning budget"))
                        .unwrap_or(false)
            })
            .count();
        assert_eq!(
            budget_messages, 0,
            "the model must never be told a checkpoint happened — a model invited \
             to wrap up will wrap up, and that measurably cost real findings \
             (got {budget_messages} budget message(s))"
        );
        });
    }

    /// The 90-word period is wider than the governing interval, so only the right
    /// tail size gives exactly 90/389: #2258.
    #[test]
    #[serial_test::serial]
    fn generation_bound_degeneracy_gate_sizes_the_tail_by_the_generation_interval() {
        let block: String = (0..90).map(|i| format!("w{i} ")).collect();
        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_json(Some(&block), None, "length", 100, 90));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("gen-degeneracy-window").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("write forever")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(50), None, Some(1000), Some(10), Some(50),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a generation-bound degenerate repeat is a clean escalation, not an Err");

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory written");
        let checkpoints: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["type"] == "dispatch.checkpoint")
            .collect();
        let fifth = checkpoints
            .iter()
            .find(|c| c["checkpoint"] == serde_json::json!(5))
            .unwrap_or_else(|| panic!("expected a checkpoint 5 record, got {checkpoints:?}"));

        assert_eq!(
            fifth["bound"]["kind"],
            serde_json::json!("generation_checkpoint_interval"),
            "checkpoint 5 must be governed by the generation check-in in this fixture, \
             got {fifth:?}"
        );
        let ratio = fifth["tail_ratio"].as_f64().unwrap_or_else(|| {
            panic!("checkpoint 5 must have a numeric tail_ratio, got {fifth:?}")
        });
        // Exact ratio, because a threshold check passes the raw-cap mutant too: #2258.
        let expected_ratio = 90.0_f64 / 389.0_f64;
        assert!(
            (ratio - expected_ratio).abs() < 1e-4,
            "(#2258) checkpoint 5 has 450 accumulated tokens of an exactly-periodic \
             90-token block — sized by the GENERATION interval (50, the bound that \
             actually governed this call) the tail is 400 tokens, narrower than the \
             accumulation, giving 389 windows and exactly 90/389 ≈{expected_ratio:.4} \
             distinct. A ratio of {ratio} means the gate did not size the tail by the \
             interval that governed — either the pre-#2258 regression (a \
             narrower-than-governing tail, ratio near 1.0) or a fix that reads the raw \
             per-call cap regardless of which bound governed (ratio ≈0.2050, this \
             fixture's Mutation C)."
        );
        assert_eq!(
            fifth["verdict"],
            serde_json::json!("conclude"),
            "a ratio under the threshold must verdict conclude, got {fifth:?}"
        );
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
            "the gate must catch the repeat at checkpoint 5 and escalate cleanly — a \
             narrower-than-governing tail instead lets it run past the degeneracy gate \
             all the way to the independent generation-continuation budget backstop, \
             got {:?}",
            outcome.terminal_reason
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1, "every hit is a continuation of the same logical turn");
    }

    /// At the shipped defaults, the continuation budget must not preempt the
    /// gate's first verdict at k = 5: #2633, #2836.
    #[test]
    #[serial_test::serial]
    fn degeneracy_gate_runs_at_the_shipped_generation_ratio_not_just_a_roomy_one() {
        const GATE_FIRST_VERDICT_AT: u32 = 5;
        let budget = (MAX_TOKENS_PER_CALL / GENERATION_CHECKPOINT_INTERVAL.max(1)).max(4);
        assert!(
            budget >= GATE_FIRST_VERDICT_AT,
            "the generation-continuation budget ({budget}, from \
             {MAX_TOKENS_PER_CALL}/{GENERATION_CHECKPOINT_INTERVAL} floored at 4) would \
             escalate BEFORE the degeneracy gate can first return a verdict (k={GATE_FIRST_VERDICT_AT}). \
             A repeating turn would then end on 'the budget ran out' instead of on the \
             repetition darkmux actually observed — #2633's defect, re-created by a \
             constant retune. Raise MAX_TOKENS_PER_CALL or lower \
             GENERATION_CHECKPOINT_INTERVAL."
        );
        let block: String = (0..GENERATION_CHECKPOINT_INTERVAL).map(|i| format!("w{i} ")).collect();

        let server = crate::test_support::GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some(&block),
                None,
                "length",
                100,
                GENERATION_CHECKPOINT_INTERVAL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("shipped-ratio-gate").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("write forever")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(50), None, None, None, None,
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a degenerate generation-bound repeat is a clean escalation, not an Err");

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory written");
        let checkpoints: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["type"] == "dispatch.checkpoint")
            .collect();

        // Checkpoint 4 stays just above 0.25: #2633.
        let fourth = checkpoints
            .iter()
            .find(|c| c["checkpoint"] == serde_json::json!(4))
            .unwrap_or_else(|| panic!("expected a checkpoint 4 record, got {checkpoints:?}"));
        assert_eq!(
            fourth["verdict"],
            serde_json::json!("continue"),
            "checkpoint 4 sits just ABOVE the threshold (0.2502 vs 0.25) — a conclude \
             here means the gate fired a call early and the fixture is no longer \
             exercising the collision, got {fourth:?}"
        );

        let fifth = checkpoints
            .iter()
            .find(|c| c["checkpoint"] == serde_json::json!(5))
            .unwrap_or_else(|| {
                panic!(
                    "(#2633) NO checkpoint 5 record — the call that first reads DEGENERATE \
                     was never judged, because the generation-continuation budget escalated \
                     ahead of the gate. This is the defect verbatim. Got {checkpoints:?}"
                )
            });
        assert_eq!(
            fifth["bound"]["kind"],
            serde_json::json!("generation_checkpoint_interval"),
            "this dispatch never reasons, so every call is generation-bound — a different \
             bound here means the fixture drifted off the arm under test, got {fifth:?}"
        );
        let ratio = fifth["tail_ratio"].as_f64().unwrap_or_else(|| {
            panic!("checkpoint 5 must have a numeric tail_ratio, got {fifth:?}")
        });
        let expected = 4000.0_f64 / 19989.0_f64;
        assert!(
            (ratio - expected).abs() < 1e-4,
            "checkpoint 5's tail ratio must be exactly 4000/19989 ≈{expected:.4} — a \
             different value means the tail was sized by something other than the \
             generation interval that governed the call. Got {ratio}"
        );
        assert_eq!(
            fifth["verdict"],
            serde_json::json!("conclude"),
            "a ratio under the 0.25 threshold must verdict conclude, got {fifth:?}"
        );
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
            "(#2633) a turn that is REPEATING must terminate as a repeat. \
             GenerationCheckpointBudgetExhausted here means the budget check ran ahead of \
             the gate again and the operator is told an accounting fact ('this turn spent \
             its continuations') in place of the diagnosis ('this turn is emitting the \
             same block over and over'). Got {:?}",
            outcome.terminal_reason
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1, "every hit is a continuation of the SAME logical turn");
    }

    /// The budget acts before the remedy branches; why call 5 is the only
    /// reachable shape: #2633.
    #[test]
    #[serial_test::serial]
    fn the_generation_budget_escalates_before_the_thought_is_closed() {
        let plain_block: String = std::iter::once("ZZBLOCK ".to_string())
            .chain((0..499).map(|i| format!("a{i} ")))
            .collect();
        let thought_block = format!("<think>\n{}", "loop forever ".repeat(300));

        let server = crate::test_support::GuardedMockServer::start();
        let _plain = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req
                    .body
                    .as_ref()
                    .map(|v| String::from_utf8_lossy(v).to_string())
                    .unwrap_or_default();
                b.matches("ZZBLOCK").count() <= 3
            });
            then.status(200)
                .json_body(chat_response_json(Some(&plain_block), None, "length", 100, 50));
        });
        let _thinking = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req
                    .body
                    .as_ref()
                    .map(|v| String::from_utf8_lossy(v).to_string())
                    .unwrap_or_default();
                b.matches("ZZBLOCK").count() >= 4
            });
            then.status(200).json_body(chat_response_json(
                Some(&thought_block),
                None,
                "length",
                100,
                50,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("budget-before-remedy").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("write forever")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(50), None, Some(200), None, Some(50),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("budget exhaustion on a thought-carrying call is a clean escalation, not an Err");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(
                EscalationReason::GenerationCheckpointBudgetExhausted
            ),
            "call 5 is the one that exhausts the 4-continuation budget, and its thought is \
             still OPEN — so the budget, not the ANSWER-region degeneracy arm, is what \
             stops this turn. Got {:?}",
            outcome.terminal_reason
        );

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory written");
        let checkpoints: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["type"] == "dispatch.checkpoint")
            .collect();
        let fifth = checkpoints
            .iter()
            .find(|c| c["checkpoint"] == serde_json::json!(5))
            .unwrap_or_else(|| panic!("expected a checkpoint 5 record, got {checkpoints:?}"));
        assert_eq!(
            fifth["verdict"],
            serde_json::json!("conclude"),
            "checkpoint 5's slice is a period-2 verbatim loop — if this reads `continue` the \
             fixture has drifted off the shape under test (a clean slice never reaches the \
             remedy branch this test guards). Got {fifth:?}"
        );
        assert_eq!(
            fifth["bound"]["kind"],
            serde_json::json!("generation_checkpoint_interval"),
            "call 5 must still be GENERATION-bound — a reasoning bound here means \
             `dispatch_has_reasoned` flipped before the request was built and the budget \
             was never drawn. Got {fifth:?}"
        );

        // The marker is the only observable that tells the two orderings apart.
        let delivered = outcome
            .final_answer
            .as_deref()
            .expect("the escalation must hand over everything banked, not None");
        assert!(
            delivered.contains("loop forever"),
            "(#2633 fix-pass) the THOUGHT this turn banked is missing from the deliverable. \
             That is what acting on the budget AFTER the `degenerate && writing_thought` \
             remedy costs: the remedy closes the thought, and a closed thought is excluded \
             from `deliverable()`, so the frontier receives the answer region alone. \
             Got {delivered:?}"
        );
        assert!(
            delivered.contains("ZZBLOCK"),
            "the four earlier calls' ANSWER region must survive too — this half held even \
             under the wrong ordering, and it is here so a future change that trades one \
             region for the other is caught in both directions. Got {delivered:?}"
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 1, "every hit is a continuation of the SAME logical turn");
    }

    /// The inverse of the fixture above, intervals swapped, so a hardcoded
    /// interval fails one of them: #2258.
    #[test]
    #[serial_test::serial]
    fn reasoning_bound_degeneracy_gate_sizes_the_tail_by_the_reasoning_interval() {
        let reasoning_block: String =
            std::iter::once("<think> ".to_string()).chain((1..=89).map(|i| format!("w{i} "))).collect();

        let server = crate::test_support::GuardedMockServer::start();
        let _priming = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
            });
            then.status(200).json_body(chat_response_json(
                Some("<think>brief</think>"),
                Some(serde_json::json!([{
                    "id": "c0",
                    "type": "function",
                    "function": { "name": "echo", "arguments": "{\"text\":\"priming\"}" }
                }])),
                "tool_calls",
                100,
                20,
            ));
        });
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() >= 1
            });
            then.status(200).json_body(chat_response_json(
                Some(&reasoning_block),
                None,
                "length",
                100,
                90,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("reasoning-degeneracy-window").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("read x.txt")];
        let tools = [Tool::Echo, Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        // A backstop only; the assertions read checkpoint 5, where the runs diverge: #2258.
        let outcome = run_with_sleeper(
            &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
            Some(50), Some(700), Some(1000), Some(50), Some(10),
            None, std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
        )
        .expect("a reasoning-bound degenerate repeat must not error the dispatch");
        let _ = outcome;

        let traj_file = tmp.path().join(".darkmux-runtime").join("trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_file).expect("trajectory written");
        let checkpoints: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["type"] == "dispatch.checkpoint")
            .collect();
        let fifth = checkpoints
            .iter()
            .find(|c| c["checkpoint"] == serde_json::json!(5))
            .unwrap_or_else(|| panic!("expected a checkpoint 5 record, got {checkpoints:?}"));

        assert_eq!(
            fifth["bound"]["kind"],
            serde_json::json!("reasoning_checkpoint_interval"),
            "checkpoint 5 must be governed by the reasoning check-in in this fixture, \
             got {fifth:?}"
        );
        let ratio = fifth["tail_ratio"].as_f64().unwrap_or_else(|| {
            panic!("checkpoint 5 must have a numeric tail_ratio, got {fifth:?}")
        });
        let expected_ratio = 90.0_f64 / 389.0_f64;
        assert!(
            (ratio - expected_ratio).abs() < 1e-4,
            "(#2258, inverted direction) checkpoint 5 has 450 accumulated tokens of an \
             exactly-periodic 90-token block — sized by the REASONING interval (50, the \
             bound that actually governed this call) the tail is 400 tokens, narrower \
             than the accumulation, giving 389 windows and exactly 90/389 \
             ≈{expected_ratio:.4} distinct. A ratio of {ratio} means the gate did not \
             size the tail by the interval that governed — either a fix that reads the \
             GENERATION interval here (ratio near 1.0, moving the #2258 bug rather than \
             fixing it) or a fix that reads the raw per-call cap regardless of which \
             bound governed (ratio ≈0.2050, this fixture's Mutation C)."
        );
        assert_eq!(
            fifth["verdict"],
            serde_json::json!("conclude"),
            "a ratio under the threshold must verdict conclude, got {fifth:?}"
        );
    }

    /// `tool_calls: []` with content at the cap: #414, #1221.
    #[test]
    #[serial_test::serial]
    fn length_with_content_and_empty_tool_calls_array_recovers_at_cap() {
        // Bounded, so a regression that loops forever fails: #3833.
        crate::test_support::within(std::time::Duration::from_secs(30), || {
        let server = crate::test_support::GuardedMockServer::start();
        let _truncated = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                Some("half answer before"),
                Some(serde_json::json!([])),
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("length-empty-tc-array").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, Some(1000), Some(1000), std::collections::BTreeMap::new(), None)
            .expect("length + content + empty-array tool_calls at cap must recover (#1221)");
        assert!(matches!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted)
        ));
        });
    }

    #[test]
    #[serial_test::serial]
    fn loop_recovers_from_length_stall_when_tool_calls_is_empty_array() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|req| {
                    let body = req.body.as_deref().and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");
                    !body.contains("darkmux-runtime] Your previous response")
                });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([])), // empty array, not null
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });
        let _stop = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("darkmux-runtime] Your previous response");
            then.status(200).json_body(chat_response_json(
                Some("answered after nudge"),
                None,
                "stop",
                150,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("stall-recover-empty-array").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, Some(10_000), Some(1000), std::collections::BTreeMap::new(), None)
            .expect("recovery should drive the loop to Stop");

        assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    }

    /// Why: #414.
    #[test]
    #[serial_test::serial]
    fn loop_escalates_when_stall_recovery_budget_exhausted() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                None,
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("stall-budget-exhaust").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, Some(10_000), Some(1000), std::collections::BTreeMap::new(), None)
            .expect("budget exhaustion returns Ok(EscalationTriggered)");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
            "expected IntraTurnStallExhausted escalation, got {:?}",
            outcome.terminal_reason
        );
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), MAX_STALL_RECOVERIES + 1,
            "expected exactly MAX_STALL_RECOVERIES+1 turns (=={}); got {}",
            MAX_STALL_RECOVERIES + 1,
            crate::trajectory::recorded(tmp.path()).turns()
        );
    }

    /// Regression: #1123; the kind is `EmptyToolCallsExhausted`: #2190.
    #[test]
    #[serial_test::serial]
    fn loop_recovers_from_empty_tool_calls_then_escalates() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None, // no content
                None, // no tool_calls → finish_reason=tool_calls + empty array
                "tool_calls",
                100,
                50,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("empty-toolcalls").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("empty finish_reason=tool_calls must recover+escalate, not Err");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::EmptyToolCallsExhausted),
            "empty finish_reason=tool_calls should route to its OWN escalation kind \
             (EmptyToolCallsExhausted), NOT the runaway-reasoning IntraTurnStallExhausted; \
             got {:?}",
            outcome.terminal_reason
        );
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), MAX_STALL_RECOVERIES + 1);
    }

    /// Regression: #2229 (a lifetime budget). Placement of the pay-down is pinned
    /// by the other stall tests, not this one.
    #[test]
    #[serial_test::serial]
    fn a_productive_turn_pays_down_the_stall_recovery_budget() {
        let server = crate::test_support::GuardedMockServer::start();
        // `.matches()` takes a `fn` pointer, so both literals are inline.
        let _t1 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
                    && b.matches("ended without a tool call and without a final answer").count() == 0
            });
            then.status(200)
                .json_body(chat_response_json(None, None, "tool_calls", 100, 50));
        });
        let _t2 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
                    && b.matches("ended without a tool call and without a final answer").count() == 1
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([valid_read_call("call_ok_1", "/workspace/a.txt")])),
                "tool_calls",
                100,
                20,
            ));
        });
        let _t3 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 1
                    && b.matches("ended without a tool call and without a final answer").count() == 1
            });
            then.status(200)
                .json_body(chat_response_json(None, None, "tool_calls", 100, 50));
        });
        let _t4 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 1
                    && b.matches("ended without a tool call and without a final answer").count() == 2
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([valid_read_call("call_ok_2", "/workspace/b.txt")])),
                "tool_calls",
                100,
                20,
            ));
        });
        let _t5 = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 2
                    && b.matches("ended without a tool call and without a final answer").count() == 2
            });
            then.status(200)
                .json_body(chat_response_json(None, None, "tool_calls", 100, 50));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("stall-budget-reset").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(5),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("must not error");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::MaxTurns,
            "a productive turn must PAY DOWN the stall-recovery budget, so 5 turns whose \
             longest stall STREAK is 1 (never reaching the budget of {}) must run to \
             MaxTurns rather than escalating: {:?}",
            MAX_STALL_RECOVERIES,
            outcome.terminal_reason
        );
        // The turn count too: a mock miss also ends in `MaxTurns`.
        assert_eq!(crate::trajectory::recorded(tmp.path()).turns(), 5, "all five scripted turns must have run");
    }

    /// Decay bounds a stall rate; an exact 1:1 alternation is a known gap: #2229.
    #[test]
    #[serial_test::serial]
    fn a_two_to_one_stall_ratio_still_escalates() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                let tools = b.matches("\"role\":\"tool\"").count();
                let nudges = b.matches("ended without a tool call and without a final answer").count();
                nudges < tools * 2 + 2
            });
            then.status(200)
                .json_body(chat_response_json(None, None, "tool_calls", 100, 50));
        });
        let _work = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                let tools = b.matches("\"role\":\"tool\"").count();
                let nudges = b.matches("ended without a tool call and without a final answer").count();
                nudges >= tools * 2 + 2
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([valid_read_call("call_trivial", "/workspace/a.txt")])),
                "tool_calls",
                100,
                20,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("stall-ratio").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        // Only so a regression ends the test; production leaves `max_turns` unset.
        let outcome = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(20),
            None,
            None,
            None,
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("must not error");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::EmptyToolCallsExhausted),
            "two stalls per productive turn nets +1 on the budget each cycle and must \
             reach the bound; reaching the turn cap instead means the pay-down is a reset \
             rather than a decay, and the loop tolerates a 67%-useless model forever: {:?}",
            outcome.terminal_reason
        );
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 5,
            "the second stall of the second cycle is the one that finds the budget already \
             at {MAX_STALL_RECOVERIES}"
        );
    }

    /// A checkpoint continuation must not refund its own turn's recovery: #2229.
    #[test]
    #[serial_test::serial]
    fn a_checkpoint_continuation_does_not_erase_a_recovery_from_the_same_turn() {
        let server = crate::test_support::GuardedMockServer::start();
        // Distinct tokens keep the prefill; PREFILLMARK tells call 2 from call 1.
        let thought: String = format!(
            "<think>\nPREFILLMARK {}",
            (0..60).map(|i| format!("step{i}")).collect::<Vec<_>>().join(" ")
        );
        let _open = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
                    && b.matches("ended without a tool call and without a final answer").count() == 0
                    && !b.contains("PREFILLMARK")
            });
            then.status(200)
                .json_body(chat_response_json(Some(&thought), None, "length", 100, 200));
        });
        let _stall_same_turn = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
                    && b.matches("ended without a tool call and without a final answer").count() == 0
                    && b.contains("PREFILLMARK")
            });
            then.status(200)
                .json_body(chat_response_json(None, None, "length", 100, 200));
        });
        let _dispatch_same_turn = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() == 0
                    && b.matches("ended without a tool call and without a final answer").count() == 1
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!([valid_read_call("call_same_turn", "/workspace/a.txt")])),
                "tool_calls",
                100,
                20,
            ));
        });
        let _later_stalls = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = req.body.as_ref().map(|v| String::from_utf8_lossy(v).to_string()).unwrap_or_default();
                b.matches("\"role\":\"tool\"").count() >= 1
            });
            then.status(200)
                .json_body(chat_response_json(None, None, "length", 100, 200));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("stall-midturn").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("think then act")];
        let tools = [Tool::Read];
        let cfg = compaction::CompactionConfig::never_compact();

        let outcome = run(
            &client,
            &client,
            "test-model",
            initial,
            &tools,
            &mut traj,
            false,
            &cfg,
            Some(10),
            None,
            Some(200),
            Some(200),
            std::collections::BTreeMap::new(),
            None,
        )
        .expect("must not error");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
            "three useless `length` stalls against a budget of {MAX_STALL_RECOVERIES} must \
             escalate on the runaway-reasoning kind: {:?}",
            outcome.terminal_reason
        );
        assert_eq!(
            crate::trajectory::recorded(tmp.path()).turns(), 3,
            "turn 1 spent a recovery at its second call; the THIRD call of that same turn \
             is a checkpoint continuation, not a new turn, so dispatching a tool there must \
             not refund it. Escalating on turn 4 means it did."
        );
    }

    /// Why: #2190.
    #[test]
    #[serial_test::serial]
    fn genuine_reasoning_bound_cut_still_produces_intra_turn_stall_kind() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(
                None,
                None,
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("genuine-reasoning-stall").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, Some(10_000), Some(1000), std::collections::BTreeMap::new(), None)
            .expect("genuine runaway-reasoning must recover+escalate, not Err");

        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted),
            "a finish_reason=length stall must keep the OLD kind (IntraTurnStallExhausted); \
             got {:?}",
            outcome.terminal_reason
        );
    }

    /// Why: #414.
    #[test]
    #[serial_test::serial]
    fn loop_emits_intra_turn_stall_recovered_trajectory_event() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|req| {
                    let body = req.body.as_deref().and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");
                    !body.contains("darkmux-runtime] Your previous response")
                });
            then.status(200).json_body(chat_response_json(
                None,
                None,
                "length",
                100,
                MAX_TOKENS_PER_CALL,
            ));
        });
        let _stop = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("darkmux-runtime] Your previous response");
            then.status(200).json_body(chat_response_json(
                Some("recovered"),
                None,
                "stop",
                150,
                10,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("stall-traj").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let _outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, Some(10_000), Some(1000), std::collections::BTreeMap::new(), None)
            .expect("recovery succeeds");

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let mut found_recovered = false;
        for line in raw.lines() {
            let v: serde_json::Value = serde_json::from_str(line).expect("each line is JSON");
            if v.get("type").and_then(|t| t.as_str()) == Some("dispatch.intra_turn_stall.recovered") {
                found_recovered = true;
                assert_eq!(
                    v.get("completion_tokens").and_then(|x| x.as_u64()),
                    Some(MAX_TOKENS_PER_CALL as u64),
                    "completion_tokens must equal per-call cap on the runaway turn"
                );
                assert_eq!(
                    v.get("recoveries_used").and_then(|x| x.as_u64()),
                    Some(1),
                    "first recovery records recoveries_used=1"
                );
                assert_eq!(
                    v.get("recoveries_budget").and_then(|x| x.as_u64()),
                    Some(MAX_STALL_RECOVERIES as u64),
                );
                // The first call carries the answer bound: #2165.
                assert_eq!(
                    v.get("bound").and_then(|b| b.get("kind")).cloned(),
                    Some(serde_json::json!("max_tokens_per_call")),
                    "the dispatch's very first call carries the answer bound, got {v:?}"
                );
            }
        }
        assert!(
            found_recovered,
            "trajectory must contain dispatch.intra_turn_stall.recovered event"
        );
    }

    /// Why: #2190.
    #[test]
    #[serial_test::serial]
    fn loop_emits_empty_tool_calls_recovered_trajectory_event() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|req| {
                    let body = req.body.as_deref().and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");
                    !body.contains("darkmux-runtime] Your previous response")
                });
            then.status(200).json_body(chat_response_json(None, None, "tool_calls", 100, 50));
        });
        let _stop = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("darkmux-runtime] Your previous response");
            then.status(200).json_body(chat_response_json(Some("recovered"), None, "stop", 150, 10));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("empty-toolcalls-traj").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let _outcome = run(&client, &client, "test-model", initial, &tools, &mut traj, false, &cfg, Some(100), None, None, None, std::collections::BTreeMap::new(), None)
            .expect("recovery succeeds");

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let mut found_empty_tool_calls_recovered = false;
        let mut found_intra_turn_stall_recovered = false;
        for line in raw.lines() {
            let v: serde_json::Value = serde_json::from_str(line).expect("each line is JSON");
            match v.get("type").and_then(|t| t.as_str()) {
                Some("dispatch.empty_tool_calls.recovered") => {
                    found_empty_tool_calls_recovered = true;
                    assert_eq!(
                        v.get("recoveries_used").and_then(|x| x.as_u64()),
                        Some(1),
                        "first recovery records recoveries_used=1"
                    );
                    assert_eq!(
                        v.get("recoveries_budget").and_then(|x| x.as_u64()),
                        Some(MAX_STALL_RECOVERIES as u64),
                    );
                }
                Some("dispatch.intra_turn_stall.recovered") => {
                    found_intra_turn_stall_recovered = true;
                }
                _ => {}
            }
        }
        assert!(
            found_empty_tool_calls_recovered,
            "trajectory must contain dispatch.empty_tool_calls.recovered for the empty-array shape"
        );
        assert!(
            !found_intra_turn_stall_recovered,
            "an empty-tool_calls recovery must NOT also emit the runaway-reasoning event kind"
        );
    }

    /// Why: #2190.
    #[test]
    #[serial_test::serial]
    fn escalation_triggered_record_carries_model_and_prompt_tokens() {
        let server = crate::test_support::GuardedMockServer::start();
        let _stall = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_json(None, None, "tool_calls", 19133, 648));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("escalation-model-context").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let initial = vec![Message::system("test"), Message::user("ask")];
        let tools = [Tool::Read];

        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(
            &client, &client, "devstral-small-2-2512", initial, &tools, &mut traj, false, &cfg,
            Some(100), None, None, None, std::collections::BTreeMap::new(), None,
        )
        .expect("empty-tool-calls exhaustion returns Ok(EscalationTriggered)");
        assert_eq!(
            outcome.terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::EmptyToolCallsExhausted)
        );

        let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
        let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
        let mut found = false;
        for line in raw.lines() {
            let v: serde_json::Value = serde_json::from_str(line).expect("each line is JSON");
            if v.get("type").and_then(|t| t.as_str()) == Some("dispatch.escalation.triggered") {
                found = true;
                assert_eq!(
                    v.get("reason").and_then(|r| r.as_str()),
                    Some("escalation_empty_tool_calls"),
                    "reason must be the exact envelope `result` string, got {v:?}"
                );
                assert_eq!(
                    v.get("model").and_then(|m| m.as_str()),
                    Some("devstral-small-2-2512"),
                    "escalation record must name the model, got {v:?}"
                );
                assert_eq!(
                    v.get("prompt_tokens").and_then(|p| p.as_u64()),
                    Some(19133),
                    "escalation record must carry the prompt-token count AT THE TIME, got {v:?}"
                );
            }
        }
        assert!(found, "trajectory must contain dispatch.escalation.triggered");
    }

    /// Why: #2190.
    #[test]
    #[serial_test::serial]
    fn max_stall_recoveries_override_changes_the_escalation_point() {
        use crate::checkpoint;

        for (budget, expected_turns) in [(1u32, 2u32), (4u32, 5u32)] {
            let server = crate::test_support::GuardedMockServer::start();
            let _stall = server.mock(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200).json_body(chat_response_json(None, None, "tool_calls", 100, 50));
            });

            let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
            let tmp = tempfile::Builder::new().prefix("stall-budget-override").tempdir().unwrap();
            let mut traj = Trajectory::open(tmp.path());
            let initial = vec![Message::system("test"), Message::user("ask")];
            let tools = [Tool::Read];
            let cfg = compaction::CompactionConfig::never_compact();

            let outcome = run_with_sleeper(
                &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
                Some(100), None, None, None, None, Some(budget),
                std::collections::BTreeMap::new(), None, tmp.path(), "test-role",
                None::<checkpoint::RunCheckpoint>, &RealSleeper,
            )
            .expect("budget exhaustion returns Ok(EscalationTriggered)");

            assert_eq!(
                outcome.terminal_reason,
                TerminalReason::EscalationTriggered(EscalationReason::EmptyToolCallsExhausted),
                "budget={budget}: expected EmptyToolCallsExhausted, got {:?}",
                outcome.terminal_reason
            );
            assert_eq!(
                crate::trajectory::recorded(tmp.path()).turns(), expected_turns,
                "budget={budget}: expected exactly budget+1 turns (=={expected_turns}); got {}",
                crate::trajectory::recorded(tmp.path()).turns()
            );
        }
    }


    #[test]
    fn extract_edit_target_path_pulls_path_from_edit_args() {
        let args = r#"{"path":"/workspace/src/lib.rs","edits":[{"old_string":"a","new_string":"b"}]}"#;
        assert_eq!(
            extract_edit_target_path(args).as_deref(),
            Some("/workspace/src/lib.rs")
        );
    }

    #[test]
    fn extract_edit_target_path_pulls_path_from_write_args() {
        let args = r#"{"path":"/workspace/foo.md","content":"hello"}"#;
        assert_eq!(
            extract_edit_target_path(args).as_deref(),
            Some("/workspace/foo.md")
        );
    }

    #[test]
    fn extract_edit_target_path_returns_none_on_malformed_json() {
        // None holds the counter: #472.
        assert_eq!(extract_edit_target_path("{not valid json"), None);
    }


    #[test]
    fn extract_edit_target_path_normalizes_current_dir_prefix() {
        let with = extract_edit_target_path(r#"{"path":"./src/lib.rs"}"#);
        let without = extract_edit_target_path(r#"{"path":"src/lib.rs"}"#);
        assert_eq!(with, without, "./src/lib.rs must equal src/lib.rs (#471)");
    }

    #[test]
    fn extract_edit_target_path_normalizes_trailing_slash() {
        let with = extract_edit_target_path(r#"{"path":"src/lib.rs/"}"#);
        let without = extract_edit_target_path(r#"{"path":"src/lib.rs"}"#);
        assert_eq!(with, without, "trailing slash must not distinguish (#471)");
    }

    #[test]
    fn extract_edit_target_path_normalizes_parent_dir_traversal() {
        let with = extract_edit_target_path(r#"{"path":"src/../src/lib.rs"}"#);
        let without = extract_edit_target_path(r#"{"path":"src/lib.rs"}"#);
        assert_eq!(with, without, "src/../src/lib.rs must equal src/lib.rs (#471)");
    }

    #[test]
    fn normalize_path_lexical_preserves_leading_parent_dir() {
        assert_eq!(normalize_path_lexical("../foo.rs"), "../foo.rs");
    }

    #[test]
    fn detector_code_hash_hashes_an_existing_file_and_tracks_content() {
        use std::io::Write;
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("a.rs");
        std::fs::File::create(&file)
            .unwrap()
            .write_all(b"fn main() {}")
            .unwrap();
        let args = serde_json::json!({ "path": file.to_str().unwrap() }).to_string();
        let h1 = detector_code_hash(&args).expect("hashes an existing file");
        assert_eq!(h1.len(), 64);
        assert_eq!(detector_code_hash(&args).as_deref(), Some(h1.as_str()));
        std::fs::write(&file, b"fn main() { changed }").unwrap();
        assert_ne!(detector_code_hash(&args).as_deref(), Some(h1.as_str()));
    }

    /// Why: #3654.
    #[test]
    #[serial_test::serial(runtime_workspace_env)]
    fn detector_code_hash_resolves_a_relative_path_against_the_workspace_root() {
        let ws = tempfile::TempDir::new().unwrap();
        std::fs::write(ws.path().join("a.rs"), b"fn main() {}").unwrap();
        std::env::set_var(crate::tools::workspace::WORKSPACE_ENV, ws.path());
        let relative = detector_code_hash(r#"{"path":"a.rs"}"#);
        std::env::remove_var(crate::tools::workspace::WORKSPACE_ENV);
        let absolute = serde_json::json!({ "path": ws.path().join("a.rs").to_str().unwrap() }).to_string();
        assert!(relative.is_some());
        assert_eq!(relative, detector_code_hash(&absolute));
    }

    #[test]
    fn detector_code_hash_is_none_for_non_file_or_missing() {
        assert!(detector_code_hash(r#"{"command":"ls"}"#).is_none());
        assert!(detector_code_hash("not json").is_none());
        assert!(detector_code_hash(r#"{"path":"/no/such/file.rs"}"#).is_none());
    }

    /// The hash runs on the loop's own thread with no deadline.
    #[test]
    fn detector_code_hash_never_waits_on_a_named_pipe() {
        let dir = tempfile::TempDir::new().unwrap();
        let pipe = dir.path().join("p");
        let c = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let args = serde_json::json!({ "path": pipe.to_str().unwrap() }).to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(detector_code_hash(&args)).unwrap());
        let hashed = rx.recv_timeout(std::time::Duration::from_secs(5));
        if hashed.is_err() {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&pipe);
        }
        assert_eq!(hashed.expect("still blocked on a named pipe after 5 s"), None);
    }

    #[test]
    fn detector_code_hash_skips_a_file_over_its_cap() {
        let dir = tempfile::TempDir::new().unwrap();
        let big = dir.path().join("big.rs");
        std::fs::File::create(&big).unwrap().set_len(10 * 1024 * 1024 + 1).unwrap();
        let args = |p: &std::path::Path| serde_json::json!({ "path": p.to_str().unwrap() }).to_string();
        assert!(detector_code_hash(&args(&big)).is_none());
        std::fs::OpenOptions::new().write(true).open(&big).unwrap().set_len(10 * 1024 * 1024).unwrap();
        assert!(detector_code_hash(&args(&big)).is_some());
    }


    #[test]
    fn cadence_step_increments_on_same_path() {
        let (last, count, fired) = cadence_drift_step(Some("a.rs"), Some("a.rs".into()), 1, 3);
        assert_eq!(last.as_deref(), Some("a.rs"));
        assert_eq!(count, 2);
        assert!(fired.is_none());
    }

    #[test]
    fn cadence_step_resets_to_one_on_new_path() {
        let (last, count, fired) = cadence_drift_step(Some("b.rs"), Some("a.rs".into()), 2, 3);
        assert_eq!(last.as_deref(), Some("b.rs"));
        assert_eq!(count, 1);
        assert!(fired.is_none());
    }

    #[test]
    fn cadence_step_holds_state_on_malformed_args() {
        // Regression: #472.
        let (last, count, fired) = cadence_drift_step(None, Some("a.rs".into()), 2, 3);
        assert_eq!(last.as_deref(), Some("a.rs"), "last path must be held");
        assert_eq!(count, 2, "counter must be held, not reset");
        assert!(fired.is_none());
    }

    #[test]
    fn cadence_step_fires_and_edge_resets_at_threshold() {
        let (last, count, fired) = cadence_drift_step(Some("a.rs"), Some("a.rs".into()), 2, 3);
        assert_eq!(fired.as_deref(), Some("a.rs"));
        assert_eq!(count, 0, "counter edge-resets after firing");
        assert!(last.is_none(), "last path edge-resets after firing");
    }

    #[test]
    fn cadence_step_full_sequence_with_malformed_interruption() {
        let thr = 3;
        let (last, count, fired) = cadence_drift_step(Some("a.rs"), None, 0, thr);
        assert!(fired.is_none() && count == 1);
        let (last, count, fired) = cadence_drift_step(Some("a.rs"), last, count, thr);
        assert!(fired.is_none() && count == 2);
        let (last, count, fired) = cadence_drift_step(None, last, count, thr); // malformed
        assert!(fired.is_none() && count == 2, "held across malformed args");
        let (_last, _count, fired) = cadence_drift_step(Some("a.rs"), last, count, thr);
        assert_eq!(fired.as_deref(), Some("a.rs"), "fires despite the malformed interruption");
    }


    /// Why: #3074.
    #[test]
    fn soft_threshold_for_an_unbounded_budget_is_never_reached() {
        assert_eq!(inactivity_soft_threshold_secs(0), u64::MAX);
    }

    #[test]
    fn soft_threshold_default_budget_is_linear_75pct() {
        assert_eq!(inactivity_soft_threshold_secs(600), 450);
    }

    #[test]
    fn soft_threshold_never_zero_for_tiny_budget() {
        assert!(inactivity_soft_threshold_secs(1) >= 1, "must never fire on iteration 1");
    }

    #[test]
    fn soft_threshold_small_budgets_keep_some_headroom() {
        assert_eq!(inactivity_soft_threshold_secs(10), 7);
        assert_eq!(inactivity_soft_threshold_secs(30), 22);
        assert_eq!(inactivity_soft_threshold_secs(100), 75);
        for b in [2u64, 5, 10, 30, 100] {
            assert!(inactivity_soft_threshold_secs(b) < b, "budget {b}: soft must be < budget");
        }
    }

    #[test]
    fn soft_threshold_is_monotonic_no_headroom_cliff() {
        // Regression: #474 (a non-monotonic threshold).
        assert_eq!(inactivity_soft_threshold_secs(30), 22);
        assert_eq!(inactivity_soft_threshold_secs(31), 23);
        let mut prev = 0;
        for b in 1u64..=600 {
            let soft = inactivity_soft_threshold_secs(b);
            assert!(soft >= prev, "budget {b}: soft {soft} regressed below {prev}");
            assert!(soft >= 1, "budget {b}: soft must never be zero");
            if b >= 2 {
                assert!(soft < b, "budget {b}: soft {soft} must leave headroom");
            }
            prev = soft;
        }
    }

    #[test]
    fn extract_edit_target_path_returns_none_when_path_missing() {
        let args = r#"{"edits":[{"old_string":"a","new_string":"b"}]}"#;
        assert_eq!(extract_edit_target_path(args), None);
    }

    #[test]
    fn extract_edit_target_path_returns_none_when_path_is_not_string() {
        let args = r#"{"path":123,"content":"x"}"#;
        assert_eq!(extract_edit_target_path(args), None);
    }
}

#[cfg(test)]
mod reasoning_feedback_probe {
    //! Does a truncated turn's reasoning travel back on the next call: #1221.
    use super::*;
    use httpmock::prelude::*;

    #[test]
    #[serial_test::serial]
    fn probe_whether_truncated_reasoning_is_echoed_on_the_next_request() {
        let server = crate::test_support::GuardedMockServer::start();
        let first = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions")
                .matches(|req| {
                    let body = String::from_utf8_lossy(req.body.as_deref().unwrap_or(&[]));
                    !body.contains("SUBSTANTIVE_REASONING_MARKER")
                });
            let mut body = tests::chat_response_json(None, None, "length", 10, MAX_TOKENS_PER_CALL);
            body["choices"][0]["message"]["reasoning_content"] =
                serde_json::json!("SUBSTANTIVE_REASONING_MARKER tracing the write path");
            then.status(200).json_body(body);
        });
        let echoed = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions")
                .body_contains("SUBSTANTIVE_REASONING_MARKER");
            then.status(200).json_body(tests::chat_response_json(Some("done"), None, "stop", 10, 5));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let tmp = tempfile::Builder::new().prefix("reasoning-echo").tempdir().unwrap();
        let mut traj = Trajectory::open(tmp.path());
        let cfg = compaction::CompactionConfig::never_compact();
        let outcome = run(
            &client, &client, "test-model",
            vec![Message::system("t"), Message::user("go")],
            &[Tool::Read], &mut traj, false, &cfg, Some(3), None, None,
            None,
            std::collections::BTreeMap::new(), None,
        );

        eprintln!(
            "PROBE: first-request hits={}, reasoning-echoed hits={}, outcome={:?}",
            first.hits(),
            echoed.hits(),
            outcome.as_ref().map(|o| (&o.terminal_reason, crate::trajectory::recorded(tmp.path()).turns())).map_err(|e| e.to_string())
        );
        if let Ok(o) = &outcome {
            for (i, m) in o.messages.iter().enumerate() {
                eprintln!(
                    "PROBE msg[{i}] role={} content={:?} reasoning={:?}",
                    m.role,
                    m.content.as_deref().map(|c| &c[..c.len().min(40)]),
                    m.reasoning_content.as_deref().map(|c| &c[..c.len().min(40)])
                );
            }
        }
        assert!(first.hits() >= 1, "the truncated turn must have been produced");
    }


}

#[path = "loop_deciders.rs"]
mod loop_deciders;

#[path = "loop_phases.rs"]
mod loop_phases;

#[cfg(test)]
#[path = "checkpoint_regression_tests.rs"]
mod checkpoint_regression_tests;

#[cfg(test)]
#[path = "tool_writing_tests.rs"]
mod tool_writing_tests;

#[cfg(test)]
#[path = "prompt_progress_tests.rs"]
mod prompt_progress_tests;

#[cfg(test)]
#[path = "stream_fault_tests.rs"]
mod stream_fault_tests;

#[cfg(test)]
#[path = "loop_characterization_tests.rs"]
mod loop_characterization_tests;

#[cfg(test)]
#[path = "messages_cache_prefix_tests.rs"]
mod messages_cache_prefix_tests;
