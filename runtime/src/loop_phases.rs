//! The agent loop's effects. Every decision about which happens next is a pure
//! decider in `loop_deciders.rs`: #3136.

use super::loop_deciders::*;
use super::*;

/// The references a dispatch runs against, as `run_with_sleeper` receives them.
pub(super) struct Wiring<'a> {
    pub(super) client: &'a LmStudioClient,
    pub(super) compactor_client: &'a LmStudioClient,
    pub(super) model: &'a str,
    pub(super) tools: &'a [Tool],
    pub(super) trajectory: &'a mut Trajectory,
    pub(super) compaction_cfg: &'a compaction::CompactionConfig,
    pub(super) feedback_templates: std::collections::BTreeMap<String, String>,
    pub(super) response_format: Option<serde_json::Value>,
    pub(super) out_dir: &'a std::path::Path,
    pub(super) role_id: &'a str,
    pub(super) sleeper: &'a dyn TurnSleeper,
}

/// One dispatch in flight: its wiring, its [`LoopState`], and the effectful state the
/// deciders never see.
pub(super) struct AgentLoop<'a> {
    client: &'a LmStudioClient,
    compactor_client: &'a LmStudioClient,
    model: &'a str,
    trajectory: &'a mut Trajectory,
    cfg: &'a compaction::CompactionConfig,
    response_format: Option<serde_json::Value>,
    out_dir: &'a std::path::Path,
    role_id: &'a str,
    sleeper: &'a dyn TurnSleeper,
    tool_defs: Vec<crate::lmstudio::ToolDef>,
    allowed_tool_names: HashSet<String>,
    limits: Limits,
    inactivity_bound: BoundRef,
    max_pause_ms: u64,
    state: LoopState,
    messages: Vec<Message>,
    turn: TurnAccum,
    last_proof_of_work: std::time::Instant,
    // Bash calls that never executed, the verifier-fabrication backstop: #799.
    failed_to_run: Vec<FailedExec>,
    cycle_detector: CycleDetector,
    // Why: #3707.
    unbroken_repeat: crate::cycle_detector::UnbrokenRepeat,
    cycle_unbroken: Option<(String, usize)>,
    failure_rate_detector: FailureRateDetector,
    reasoning_loop_detector: ReasoningLoopDetector,
    feedback_injector: FeedbackInjector,
    unproductive_compactions: crate::unproductive_compactions::UnproductiveCompactions,
    compaction_repeat: crate::compaction_repeat::CompactionRepeat,
    pace_reader: pace::PaceReader,
    pace_expiry_warned: bool,
}

/// Records each compactor call as it ends, so the host sees the run is alive: #2902, #363.
struct RecordedCompactorCalls<'a> {
    trajectory: &'a mut Trajectory,
    inactivity_budget_secs: u64,
}

impl compaction::CompactorCalls for RecordedCompactorCalls<'_> {
    fn replied(&mut self, call: compaction::CompactorCall) {
        self.trajectory.append_compaction_call(&call);
    }

    fn retrying(&mut self, generation: u32, model: &str) {
        self.trajectory.append_compaction_start(generation, Some(model));
    }

    fn retry_limit(&self) -> Option<std::time::Duration> {
        Some(compactor_retry_limit(self.inactivity_budget_secs))
    }
}

/// What came back from one model call, before any of it is read.
struct Sent {
    response: crate::lmstudio::ChatResponse,
    runtime_cut: CutSource,
    cut_estimate: Option<u32>,
    request_message_chars: usize,
    opened_a_new_turn: bool,
}

/// What the response's FIRST choice says, read before `model.completed` is
/// written, because that record says which calls will run (#2963).
struct Plan {
    finish_reason: String,
    tool_calls: Option<Vec<ToolCall>>,
    cut: CutSource,
    salvaged: bool,
    call_plan: Vec<CallFate>,
}

/// One call, fully read: everything the finish-reason arms act on.
struct Call {
    bound: CallBound,
    opened_a_new_turn: bool,
    cut: CutSource,
    cut_estimate: Option<u32>,
    completion_tokens: Option<u32>,
    call_plan: Vec<CallFate>,
    planned_tool_calls: Option<Vec<ToolCall>>,
    assistant_message: Message,
    effective_finish_reason: String,
}

/// The resume catch-up's view of the checkpoint it resumes.
struct CatchUp<'c> {
    seed: Option<&'c checkpoint::RunCheckpoint>,
    pending: &'c [ToolCall],
    seq_base: u32,
}

impl<'a> AgentLoop<'a> {
    pub(super) fn new(
        w: Wiring<'a>,
        knobs: Knobs,
        streaming: bool,
        initial_messages: Vec<Message>,
        resume_seed: Option<&checkpoint::RunCheckpoint>,
    ) -> Self {
        // Why a resume replaces the initial messages: #2114.
        let mut messages = match resume_seed {
            Some(ckpt) => ckpt.messages.clone(),
            None => initial_messages,
        };
        // Why one type owns the turn: #1221. Why it is seeded from the checkpoint's
        // pending hand-back: #2114.
        let turn = match resume_seed.and_then(|c| c.pending_hand_back.as_ref()) {
            Some(hb) => TurnAccum {
                thought: hb.thought.clone(),
                answer: hb.answer.clone(),
                think_closed: hb.think_closed,
                is_reasoning: hb.is_reasoning,
                carries_own_opener: hb.carries_own_opener,
                // Why the trailing assistant message is moved last: #3833.
                prefill_at: seat_resumed_prefill(&mut messages),
                superseded: false,
                continues_by_note: false,
                note_tail_bytes: None,
                unmarked: hb.unmarked.clone(),
                rereads_in_a_row: 0,
                marks: None,
                last_reply: ReplyShape::NoField,
                reopened_at: None,
            },
            None => TurnAccum::default(),
        };
        // Why: #3833.
        let mut turn = TurnAccum { continues_by_note: w.client.carries_cut_turn_as_note(), ..turn };
        // A soft warning ahead of the host's hard kill at the same budget: #466, #474.
        // Why a streamed chunk resets it too: #1222, #2114.
        let inactivity_budget_secs: u64 = std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(600);
        // Why a companion source var: #2165.
        let inactivity_bound = BoundRef::new(
            BoundKind::InactivityTimeout,
            inactivity_budget_secs,
            bounds::BoundSource::from_cli_str(
                &std::env::var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE").unwrap_or_default(),
            ),
        );
        // Why `Instant`, and why its behavior across a host sleep is unverified: #2479.
        let last_proof_of_work = std::time::Instant::now();
        // Why a ceiling on a held pause: #2114.
        let max_pause_ms = pace::max_pause_ms();
        // Clamped below the inactivity timeout, with a warning naming both: #2094.
        let turn_delay_ms: u64 = std::env::var("DARKMUX_TURN_DELAY_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let (turn_delay_ms, turn_delay_warning) = resolve_turn_delay_ms(turn_delay_ms, inactivity_budget_secs);
        if let Some(w) = &turn_delay_warning {
            eprintln!("{w}");
        }
        let tool_defs: Vec<_> = w.tools.iter().map(|t| t.to_tool_def()).collect();
        let limits = Limits::resolve(knobs, inactivity_budget_secs, turn_delay_ms, streaming);
        turn.note_tail_bytes = limits.one_call_bytes();
        Self {
            client: w.client,
            compactor_client: w.compactor_client,
            model: w.model,
            trajectory: w.trajectory,
            cfg: w.compaction_cfg,
            response_format: w.response_format,
            out_dir: w.out_dir,
            role_id: w.role_id,
            sleeper: w.sleeper,
            unproductive_compactions: crate::unproductive_compactions::UnproductiveCompactions::new(schema_chars(&tool_defs)),
            tool_defs,
            // A promoted plain-text call naming any other tool is rejected: #406.
            allowed_tool_names: w.tools.iter().map(|t| t.name().to_string()).collect(),
            limits,
            inactivity_bound,
            max_pause_ms,
            state: LoopState::seeded(resume_seed),
            messages,
            turn,
            last_proof_of_work,
            failed_to_run: Vec::new(),
            // Why `unbroken_repeat` ends a run the warning does not change: #418, #3707.
            cycle_detector: CycleDetector::new(),
            unbroken_repeat: crate::cycle_detector::UnbrokenRepeat::new(),
            cycle_unbroken: None,
            // Why: #419.
            failure_rate_detector: FailureRateDetector::new(),
            // Why: #461.
            reasoning_loop_detector: ReasoningLoopDetector::new(),
            // Why runtime telemetry reaches the model as a message, and per-role
            // templates: #457.
            feedback_injector: FeedbackInjector::with_templates(w.feedback_templates),
            // Why no latch: #2793, #2805.
            compaction_repeat: crate::compaction_repeat::CompactionRepeat::new(),
            // Read on demand, since the pace file changes mid-dispatch: #2114.
            pace_reader: pace::PaceReader::new(),
            // Fires once per abandoned-pause episode: #2114.
            pace_expiry_warned: false,
        }
    }

    pub(super) fn run(mut self) -> Result<LoopOutcome> {
        loop {
            if let Some(outcome) = self.iterate()? {
                return Ok(outcome);
            }
        }
    }

    /// One iteration: one model call and whatever its finish reason routes
    /// to. `Some` ends the dispatch.
    fn iterate(&mut self) -> Result<Option<LoopOutcome>> {
        self.watch_inactivity();
        self.drain_feedback();
        if let Some(stop) = budget_stop(&self.state, &self.limits) {
            return Ok(Some(self.stop_on_budget(stop)));
        }
        self.cross_turn_boundary();
        // The bound is picked before the request is built. Why a turn's first call
        // carries the generation bound until this dispatch has reasoned: #2164, #2171.
        let bound = call_bound(self.turn.in_answer_region(), self.state.dispatch_has_reasoned, &self.limits);
        // Why the bound is captured here: #1959. Why the wire carries only the ceiling: #2836.
        // Why an unfittable request is still sent: #3679.
        let unfit = self.enforce_pre_send_bound();
        let sent = match self.send(&bound) {
            Ok(sent) => sent,
            Err(e) => return self.after_failed_send(e, unfit.as_deref()),
        };
        let call = self.read_response(bound, sent)?;
        self.route(call)
    }


    /// (#3839) A failed call ends the dispatch, except when the endpoint
    /// ended the stream refusing the model's tool call: that ends the turn.
    fn after_failed_send(&mut self, e: anyhow::Error, unfit: Option<&str>) -> Result<Option<LoopOutcome>> {
        match e.downcast::<crate::lmstudio::EndpointRefusedToolCall>() {
            Ok(refusal) => Ok(self.recover_refused_tool_call(&refusal.message)),
            Err(e) => Err(with_unfit_reason(e, unfit)),
        }
    }

    /// Counted as a turn of only invalid tool names (same counter, bound and reason);
    /// short of the bound, the response is discarded and the note quotes the server: #3839.
    fn recover_refused_tool_call(&mut self, message: &str) -> Option<LoopOutcome> {
        let opened_a_new_turn = self.state.begin_call();
        if opened_a_new_turn {
            self.turn.begin(&mut self.messages);
        }
        let tally = tally_dispatch(&self.state, false, opened_a_new_turn);
        self.state.count_malformed(tally.consecutive_malformed_turns);
        let quoted = crate::feedback::capped_refusal_message(message);
        let (turn, consecutive) = (self.state.turns, tally.consecutive_malformed_turns);
        // Classified as LM Studio's structured call naming that tool would be: #3839.
        let reason = crate::lmstudio::unoffered_tool_name(message).map(classify_invalid_tool_call);
        self.trajectory.append_endpoint_tool_call_refused(
            turn,
            &quoted,
            consecutive,
            MAX_CONSECUTIVE_MALFORMED_TURNS,
            reason,
        );
        if tally.escalate {
            eprintln!(
                "darkmux-runtime: escalation_triggered: the endpoint refused the model's tool call \
                 on {consecutive} consecutive turns, none dispatched (last: \"{quoted}\"). Emitting \
                 EscalationTriggered for frontier handoff. (#3839)"
            );
            let final_answer = self.turn.pending_answer();
            return Some(self.escalate(self.state.blame_since(self.state.malformed_from, EscalationReason::MalformedToolCallsExhausted), final_answer));
        }
        // Why through `add_notes`, ahead of a live prefill: #3833.
        let note = Message::system(crate::feedback::endpoint_refused_tool_call_note(message));
        self.turn.add_notes(&mut self.messages, vec![note]);
        self.state.resuming_after_checkpoint = self.turn.has_prefill();
        eprintln!(
            "darkmux-runtime: ⏸ the endpoint refused the model's tool call on turn {turn} \
             (\"{quoted}\"); discarded the response and retrying with the server's message; \
             {consecutive}/{MAX_CONSECUTIVE_MALFORMED_TURNS} consecutive turns with no tool run. (#3839)"
        );
        None
    }


    fn finish(&mut self, final_answer: Option<String>, terminal_reason: TerminalReason) -> LoopOutcome {
        LoopOutcome {
            final_answer,
            terminal_reason,
            messages: std::mem::take(&mut self.messages),
            turn_delay_effective_ms: self.limits.turn_delay_ms,
            failed_to_run: self.failed_to_run.clone(),
        }
    }

    fn escalate(&mut self, reason: EscalationReason, final_answer: Option<String>) -> LoopOutcome {
        self.trajectory.append_escalation_triggered(
            self.state.turns,
            escalation_reason_str(reason),
            self.model,
            self.state.latest_prompt_tokens,
        );
        self.finish(final_answer, TerminalReason::EscalationTriggered(reason))
    }

    /// (#466/#469) A proof-of-work signal: restart the inactivity window.
    fn prove_work(&mut self) {
        self.last_proof_of_work = std::time::Instant::now();
        self.state.soft_warning_fired = false;
    }

    fn honor_pace(&mut self) {
        honor_pace_pause(
            &mut self.pace_reader,
            self.out_dir,
            self.max_pause_ms,
            self.limits.inactivity_budget_secs,
            &mut self.pace_expiry_warned,
            self.sleeper,
            self.trajectory,
            self.state.turns,
            &mut self.last_proof_of_work,
            &mut self.state.soft_warning_fired,
        );
    }

    /// Persist the thread and counters so a killed container can resume
    /// (#2114). Best-effort: a failed write loses resumability, not progress.
    fn write_checkpoint(
        &self,
        pending_hand_back: Option<checkpoint::PendingHandBack>,
        pending_tool_calls: Option<Vec<ToolCall>>,
        pending_tool_calls_seq_base: u32,
    ) {
        let snapshot = checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: self.role_id.to_string(),
            messages: self.messages.clone(),
            turns: self.state.turns,
            total_completion_tokens: self.state.total_completion_tokens,
            compactions: self.state.compactions,
            pending_hand_back,
            pending_tool_calls,
            pending_tool_calls_seq_base,
            pending_head_started: false,
            written_at_unix_ms: checkpoint::unix_ms(),
        };
        if let Err(e) = checkpoint::write_checkpoint(self.out_dir, &snapshot) {
            eprintln!(
                "darkmux-runtime: ⚠ failed to write checkpoint: {e} (continuing without one)"
            );
        }
    }

    fn tool_start<'s>(&'s self, pending: &'s [ToolCall], seq_base: u32) -> checkpoint::ToolStart<'s> {
        checkpoint::ToolStart {
            out_dir: self.out_dir,
            role_id: self.role_id,
            messages: &self.messages,
            turns: self.state.turns,
            total_completion_tokens: self.state.total_completion_tokens,
            compactions: self.state.compactions,
            pending,
            seq_base,
        }
    }


    // Finishes a checkpointed tool-call batch before the first new request, outside
    // the detectors and the feedback queue: #2114.
    pub(super) fn resume_catch_up(&mut self, seed: Option<&checkpoint::RunCheckpoint>) -> Option<LoopOutcome> {
        let pending_calls = seed.and_then(|c| c.pending_tool_calls.clone())?;
        // Why the first pending call continues the killed run's `tool_seq`: #2114.
        let catch_up = CatchUp {
            seed,
            pending: &pending_calls,
            seq_base: seed.map(|c| c.pending_tool_calls_seq_base).unwrap_or(0),
        };
        for (idx, call) in pending_calls.iter().cloned().enumerate() {
            self.catch_up_one(&catch_up, idx, call);
        }
        if let Some(outcome) = self.compact_after_resume() {
            return Some(outcome);
        }
        let total_pending = pending_calls.len();
        let turns = self.state.turns;
        eprintln!(
            "darkmux-runtime: ▶ resumed mid-turn — dispatched the {total_pending} tool call(s) \
             remaining from turn {turns} before requesting the next turn. (#2114)"
        );
        None
    }

    fn catch_up_one(&mut self, c: &CatchUp<'_>, idx: usize, call: ToolCall) {
        // Why a pace pause is honored before every catch-up call: #2114.
        if honors_pace(&self.state) {
            self.honor_pace();
        }
        let tool_seq = c.seq_base + idx as u32;
        let caught = catch_up_dispatch(c.seed, idx, &self.tool_start(&c.pending[idx..], tool_seq), &call, dispatch);
        let outcome = caught.outcome(&call.function.name);
        let run = caught.run;
        let result = run.result;
        let tool_ok = outcome.tool_worked();
        self.record_failed_to_run(&call, &result);
        self.trajectory.append_tool_completed(
            self.state.turns,
            tool_seq,
            &call.function.name,
            &call.function.arguments,
            &result,
            &outcome,
            run.emitted.as_ref(),
            run.emit_seq,
        );
        if tool_ok {
            self.prove_work();
        }
        self.push_tool_result(call.id, call.function.name, result);
        let (pending, seq_base) = pending_after(c.pending, idx, tool_seq + 1);
        self.write_checkpoint(None, pending, seq_base);
    }

    fn compact_after_resume(&mut self) -> Option<LoopOutcome> {
        // Why the estimate, with no reported count and no anchor: #2114, #2792.
        let resume_estimate_tokens = effective_prompt_occupancy(&self.messages, 0, None);
        if !compaction::compaction_is_due(resume_estimate_tokens, &self.messages, self.cfg) {
            return None;
        }
        let before_count = self.messages.len();
        // Why a refusal here is a recorded skip, not a kill: #2792.
        let installed = self.attempt_compaction("resume catch-up compaction");
        if let Some(summary) = installed {
            self.record_resume_compaction(summary, before_count, resume_estimate_tokens);
        }
        self.prove_work();
        if !compaction_bound_reached(self.state.compactions, self.cfg.bail_after_compactions) {
            return None;
        }
        let compactions = self.state.compactions;
        let bail = self.cfg.bail_after_compactions.unwrap_or_default();
        eprintln!(
            "darkmux-runtime: escalation_triggered — \
             compactions ({compactions}) reached bail_after_compactions ({bail}) \
             during resume catch-up; emitting EscalationTriggered terminal for \
             frontier handoff instead of requesting the next turn. (#2114)"
        );
        // `latest_prompt_tokens` is still 0 here: #2190.
        let final_answer = self.turn.pending_answer();
        Some(self.escalate(EscalationReason::CompactionLimitReached, final_answer))
    }

    fn record_resume_compaction(&mut self, (summary_chars, lexically_repaired): (usize, bool), before_count: usize, tokens_before: u32) {
        let after_count = self.messages.len();
        let (sys_chars_after, prompt_chars_after) = measure_request_context(&self.messages);
        let tokens_after = ((sys_chars_after + prompt_chars_after) / 4) as u32;
        self.trajectory.append_compaction(
            self.state.compactions,
            before_count,
            after_count,
            crate::trajectory::InstalledSummary { summary_chars, lexically_repaired },
            tokens_before,
            tokens_after,
        );
        eprintln!(
            "darkmux-runtime: compacted after the resume catch-up pass ({before_count} → \
             {after_count} messages) before the first post-resume request. (#2114)"
        );
        // The same consequences as a main-loop compaction (`compact_thread`): #2114.
        self.feedback_injector.queue_post_compaction(self.state.turns);
    }


    fn watch_inactivity(&mut self) {
        let budget = self.limits.inactivity_budget_secs;
        // Why a jump past 2x the budget re-anchors as a suspected sleep/wake: #2114.
        let elapsed_secs = self.last_proof_of_work.elapsed().as_secs();
        // A jump after the soft warning fired is a real stall, not a sleep: #2114.
        if reanchors_after_sleep(&self.state, elapsed_secs, budget) {
            let inactivity_budget_secs = budget;
            eprintln!(
                "darkmux-runtime: ⚠ suspected host sleep/wake — {elapsed_secs}s elapsed \
                 since the last proof-of-work signal, more than 2x the {inactivity_budget_secs}s \
                 inactivity budget in a single loop iteration. Re-anchoring the deadline \
                 instead of treating this as a stall."
            );
            self.prove_work();
        }
        // An edge-triggered soft warning past 75% of the budget: #466.
        let elapsed_secs = self.last_proof_of_work.elapsed().as_secs();
        if warns_of_inactivity(&self.state, elapsed_secs, budget) {
            eprintln!(
                "darkmux-runtime: ⚠ inactivity-approach — {}s elapsed without a \
                 proof-of-work signal, approaching {}, where the host ends the run. {}",
                elapsed_secs, self.inactivity_bound.describe(), self.feedback_injector.effect()
            );
            self.feedback_injector.queue_inactivity_approach(elapsed_secs, budget);
            self.state.soft_warning_fired = true;
        }
    }

    fn drain_feedback(&mut self) {
        // A signal queued on a turn that then ends the dispatch is never drained: #3894.
        let pending_feedback = self.feedback_injector.drain();
        if pending_feedback.is_empty() {
            return;
        }
        let count = pending_feedback.len();
        // Why per kind: #457.
        let kinds = self.feedback_injector.last_drained_kinds().to_vec();
        // (#3833) Ahead of a live prefill, never after it.
        self.turn.add_notes(&mut self.messages, pending_feedback);
        self.trajectory.append_feedback_injected(self.state.turns, count, &kinds);
    }

    fn stop_on_budget(&mut self, stop: BudgetStop) -> LoopOutcome {
        let final_answer = self.turn.pending_answer();
        match stop {
            BudgetStop::MaxTurns(cap) => {
                // Why: #325, #457.
                eprintln!(
                    "darkmux-runtime: loop hit max_turns={cap} without reaching stop; \
                     returning partial outcome"
                );
                self.finish(final_answer, TerminalReason::MaxTurns)
            }
            BudgetStop::CumulativeTokens(cap) => {
                // Why: #423, #457.
                let total_completion_tokens = self.state.total_completion_tokens;
                eprintln!(
                    "darkmux-runtime: cumulative completion_tokens={total_completion_tokens} \
                     reached cap max_tokens={cap}; escalating out of local tier with \
                     partial outcome (#423, #457)"
                );
                self.escalate(EscalationReason::CumulativeTokensExceeded, final_answer)
            }
        }
    }

    fn cross_turn_boundary(&mut self) {
        // Why no rest before the first request or on a checkpoint continuation: #2094.
        if rests_before_call(&self.state, &self.limits) {
            let turn_delay_ms = self.limits.turn_delay_ms;
            // (#2877) Recorded as the rest starts; see the duty-cycle rest.
            self.trajectory.append_rest(self.state.turns, turn_delay_ms);
            self.sleeper.sleep(turn_delay_ms);
        // A rest is harness time: extend the soft clock and clear the flag together: #2094.
            (self.last_proof_of_work, self.state.soft_warning_fired) =
                absorb_rest_into_soft_inactivity_clock(self.last_proof_of_work, turn_delay_ms);
        }
        // Why a checkpoint at every turn boundary, written before the pace pause: #2114.
        match boundary_checkpoint(&self.state) {
            BoundaryCheckpoint::Skip => {}
            BoundaryCheckpoint::Write => self.write_checkpoint(None, None, 0),
            BoundaryCheckpoint::WriteWithHandBack => {
                let hand_back = checkpoint::PendingHandBack {
                    thought: self.turn.thought.clone(),
                    answer: self.turn.answer.clone(),
                    think_closed: self.turn.think_closed,
                    is_reasoning: self.turn.is_reasoning,
                    carries_own_opener: self.turn.carries_own_opener,
                    unmarked: self.turn.unmarked.clone(),
                };
                self.write_checkpoint(Some(hand_back), None, 0);
            }
        }
        // Why a pause can hold the first request, in bounded increments, and only while
        // fresh: #2114.
        if honors_pace(&self.state) {
            self.honor_pace();
        }
    }


    fn enforce_pre_send_bound(&mut self) -> Option<String> {
        // Why a pre-send bound, and why it counts the tool schemas: #2792.
        let window = self.cfg.context_window?;
        // Serialized only when a window is declared: #2792.
        let tools_bytes = schema_chars(&self.tool_defs);
        let sent = self.turn.sent_chars(&self.messages);
        // Why the endpoint's own count, carried forward: #2792.
        let before_tokens = estimate_prompt_tokens(sent, tools_bytes, self.state.prompt_anchor);
        if before_tokens <= window {
            return None;
        }
        let prompt_anchor = self.state.prompt_anchor;
        // Inverts the same estimator, so the target measures as fitting: #2792.
        let (sys_c, prompt_c) = measure_request_context(&self.messages);
        // Why the target counts the held thought back in: #3866.
        let message_budget =
            (message_chars_budget(window, tools_bytes, prompt_anchor) + sys_c + prompt_c).saturating_sub(sent);
        // Why this floor: #2792. Why newest first: #3202.
        let stats = crate::tool_result_prune::hard_trim_to_fit(
            &mut self.messages,
            message_budget,
            HARD_TRIM_MIN_BODY_BYTES,
            crate::tool_result_prune::TrimOrder::NewestFirst,
        );
        let after_tokens = estimate_prompt_tokens(self.turn.sent_chars(&self.messages), tools_bytes, prompt_anchor);
        let fits = after_tokens <= window;
        if stats.results_trimmed > 0 {
            eprintln!(
                "darkmux-runtime: the next request was ~{before_tokens} tokens against \
                 the {window}-token window this profile DECLARES (including \
                 ~{} for the tool schemas) — hard-trimmed {} tool result(s), \
                 reclaiming {} bytes, to ~{after_tokens}. Each trimmed result keeps \
                 its head and tail around an elision marker. (#2792)",
                (tools_bytes as f64 / UNCOUNTED_CHARS_PER_TOKEN) as u32,
                stats.results_trimmed,
                stats.bytes_reclaimed
            );
        }
        let unfit = (!fits).then(|| self.report_unfittable_request(after_tokens, window, stats.results_trimmed));
        self.trajectory.append_pre_send_bound(
            // Why `request_seq`, not the raw turn count: #1221, #2792.
            request_seq(&self.state),
            before_tokens,
            after_tokens,
            window,
            stats.results_trimmed,
        );
        unfit
    }

    /// Say the request does not fit, and return the reason a failed send
    /// carries (#3679).
    fn report_unfittable_request(&self, after_tokens: u32, window: u32, results_trimmed: usize) -> String {
        // Why the reason names which fact is true: #2792.
        let trimmable = self
            .messages
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.content.as_ref())
            .filter(|b| b.len() > HARD_TRIM_MIN_BODY_BYTES)
            .count();
        let already_elided = self
            .messages
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.content.as_ref())
            .filter(|b| b.len() > HARD_TRIM_MIN_BODY_BYTES)
            .filter(|b| {
                b.contains(crate::tool_result_prune::TOOL_RESULT_TRIM_MARKER_SENTINEL)
            })
            .count();
        let why = why_the_bound_could_not_fit(
            results_trimmed,
            trimmable,
            already_elided,
        );
        eprintln!(
            // Why it reports an estimate, not a refusal: #2792.
            "darkmux-runtime: the next request ESTIMATES at ~{after_tokens} \
             tokens against the {window}-token window this profile DECLARES, \
             and nothing further can reduce it — {why}. This estimate errs \
             high on purpose so the bound never misses an overflow, so the \
             request may still fit; if the endpoint refuses it, raise the \
             profile's n_ctx or reduce what this role puts in context. (#2792)"
        );
        unfit_reason(after_tokens, window)
    }


    fn send(&mut self, bound: &CallBound) -> Result<Sent> {
        // Measured after the bound's trim; with this request's reported prompt tokens it
        // becomes the next anchor: #2792.
        let request_message_chars = self.turn.sent_chars(&self.messages);
        let request = ChatRequest {
            model: self.model.to_string(),
            // (#3833) The live prefill as a note where the endpoint would
            // restart it; the conversation as it is elsewhere.
            messages: self.turn.as_sent(&self.messages),
            tools: self.tool_defs.clone(),
            tool_choice: Some("auto".into()),
            temperature: CALL_TEMPERATURE,
            max_tokens: Some(bound.wire_max_tokens),
            response_format: self.response_format.clone(),
        };
        // Why the sequence comes from `request_seq`: #1221. Why `opened_a_new_turn` is
        // read before the latch clears: #2229.
        let next_seq = request_seq(&self.state);
        let (response, runtime_cut, cut_estimate) = if self.limits.streaming {
            let outcome = run_streaming_turn(
                self.client,
                &request,
                next_seq,
                self.trajectory,
                &mut self.last_proof_of_work,
                &mut self.state.soft_warning_fired,
                Watch {
                    interval: bound.per_call_cap,
                    carried: self.turn.carried(),
                    tick: STREAM_TICK,
                },
            )?;
            (outcome.response, outcome.cut, outcome.estimated_completion_tokens)
        } else {
            // Why: #2836.
            (self.client.chat(&request)?, CutSource::None, None)
        };
        // Why a checkpoint continuation does not consume a turn: #1221.
        let opened_a_new_turn = self.state.begin_call();
        if opened_a_new_turn {
            // Why `begin` drops the prefill message too: #1221.
            self.turn.begin(&mut self.messages);
        }
        Ok(Sent { response, runtime_cut, cut_estimate, request_message_chars, opened_a_new_turn })
    }


    fn read_response(&mut self, bound: CallBound, sent: Sent) -> Result<Call> {
        let Sent { mut response, runtime_cut, cut_estimate, request_message_chars, opened_a_new_turn } = sent;
        // Read before the promotions below move the text: #3074.
        let spent_estimate = cut_estimate.or_else(|| uncounted_cut_estimate(&response));
        self.promote_plain_text_calls(&mut response);
        let separate_field_reasoning_before_strip = self.take_reasoning(&mut response);
        let completion_tokens = self.fold_usage(&response, spent_estimate, request_message_chars);
        let plan = self.plan_calls(&response, runtime_cut, completion_tokens, &bound, cut_estimate);
        let choice = response
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("LMStudio returned no choices"))?;
        let mut assistant_message = choice.message;
        let finish_reason = choice.finish_reason;
        // `cut` and the salvage were read before `model.completed`: #2836, #2963.
        debug_assert_eq!(finish_reason, plan.finish_reason);
        let (per_turn_reasoning, call_had_dispatchable_output) =
            self.observe_reasoning(&assistant_message, separate_field_reasoning_before_strip.as_deref());
        // Why salvage a cap-cut turn with well-formed calls: #479. Why the cut is judged
        // against what was sent, tolerance-matched, an unproven one reading no: #1222, #1959, #2836.
        if plan.salvaged {
            self.salvage(&mut assistant_message, &bound, plan.cut, completion_tokens);
        }
        let effective_finish_reason =
            resolve_finish_reason(finish_reason.as_str(), has_tool_calls(&assistant_message), plan.salvaged)
                .to_string();
        self.land_message(&mut assistant_message, &effective_finish_reason, plan.salvaged);
        self.note_missing_reasoning_region(&per_turn_reasoning, call_had_dispatchable_output);
        Ok(Call {
            bound,
            opened_a_new_turn,
            cut: plan.cut,
            cut_estimate,
            completion_tokens,
            call_plan: plan.call_plan,
            planned_tool_calls: plan.tool_calls,
            assistant_message,
            effective_finish_reason,
        })
    }

    fn take_reasoning(&mut self, response: &mut crate::lmstudio::ChatResponse) -> Option<String> {
        self.turn.hear_reply(&response.choices.first()?.message);
        strip_reasoning(response, self.turn.has_begun_answering())
    }

    fn promote_plain_text_calls(&mut self, response: &mut crate::lmstudio::ChatResponse) {
        // Why a promoted call sets the finish reason to `tool_calls`: #406.
        let promotion = response.choices.first_mut().map(|choice| {
            let outcome = promote_plain_text_tool_calls(&mut choice.message, &self.allowed_tool_names);
            if outcome.info.is_some() {
                choice.finish_reason = "tool_calls".to_string();
            }
            outcome
        });
        // Why both arms are recorded: #2230.
        let Some(outcome) = promotion else {
            return;
        };
        match outcome.info {
            Some(info) => self.trajectory.append_tool_call_promoted(
                self.state.turns,
                info.source.as_str(),
                info.format.as_str(),
                info.call_count,
                outcome.xml_openers_skipped_as_fenced,
            ),
            None if outcome.xml_openers_skipped_as_fenced > 0 => self
                .trajectory
                .append_tool_call_promotion_suppressed(
                    self.state.turns,
                    outcome.xml_openers_skipped_as_fenced,
                ),
            None => {}
        }
    }

    /// Returns this call's completion-token count, when the endpoint gave one.
    fn fold_usage(
        &mut self,
        response: &crate::lmstudio::ChatResponse,
        spent_estimate: Option<u32>,
        request_message_chars: usize,
    ) -> Option<u32> {
        // An `Option`, so an absent count differs from zero: #414.
        let usage = response.usage.as_ref();
        let this_turn_completion_tokens: Option<u32> = usage.and_then(|u| u.completion).map(saturating_u32);
        // An uncounted cut call's tokens count at the runtime's estimate; the trajectory keeps
        // the two apart: #3018.
        self.state.fold_completion(this_turn_completion_tokens, spent_estimate);
        let prompt_tokens = usage.and_then(|u| u.prompt).map(saturating_u32);
        let counted = prompt_tokens.map(|tokens| PromptAnchor { chars: request_message_chars, tokens });
        self.unproductive_compactions.replied(counted, self.cfg.effective_trigger_tokens());
        if let Some(prompt_tokens) = prompt_tokens {
            // Why a usage-less turn neither counts nor resets the staleness run: #854. Why
            // the reported count anchors the next estimate: #2792.
            self.state.fold_prompt_count(prompt_tokens, request_message_chars);
            // Why: #557.
            self.trajectory.append_context_window(
                self.state.turns,
                self.state.latest_prompt_tokens,
                self.cfg.context_window,
            );
        }
        this_turn_completion_tokens
    }

    fn plan_calls(
        &mut self,
        response: &crate::lmstudio::ChatResponse,
        runtime_cut: CutSource,
        completion_tokens: Option<u32>,
        bound: &CallBound,
        cut_estimate: Option<u32>,
    ) -> Plan {
        let first = response.choices.first();
        let finish_reason = first.map(|c| c.finish_reason.clone()).unwrap_or_default();
        let tool_calls = first.and_then(|c| c.message.tool_calls.as_ref()).cloned();
        // Why one reading of who ended the call, against what was sent, read before
        // `model.completed`: #2836, #2963.
        let cut = match runtime_cut {
            CutSource::RuntimeAbort(_) => runtime_cut,
            _ => CutSource::classify(&finish_reason, completion_tokens, bound.wire_max_tokens),
        };
        // Why an unproven cut reads as no here: #479, #2836.
        let salvaged = finish_reason == "length"
            && cut.is_ours_confirmed()
            && first.is_some_and(|c| assistant_message_has_well_formed_tool_calls(&c.message));
        // Which calls run is decided once, here, so the record and the loop agree: #2963.
        let dispatches_tool_calls = resolve_finish_reason(
            &finish_reason,
            tool_calls.as_ref().is_some_and(|t| !t.is_empty()),
            salvaged,
        ) == "tool_calls";
        let call_plan = plan_tool_calls(
            tool_calls.as_deref().unwrap_or(&[]),
            dispatches_tool_calls,
            salvaged,
            &self.allowed_tool_names,
        );
        let call_runs: Vec<bool> = call_plan.iter().map(|f| *f == CallFate::Runs).collect();
        self.trajectory.append_model_completed(
            self.state.turns,
            &finish_reason,
            crate::trajectory::CallTokens {
                reported: response.usage.as_ref(),
                estimate: cut_estimate.map(u64::from),
            },
            tool_calls.as_deref(),
            Some(&call_runs),
            crate::trajectory::Answered { model: response.served_model(), fault: response.stream_fault },
        );
        if response.stream_fault.is_some() {
            self.state.broken_reply_turn = Some(self.state.turns);
        }
        Plan { finish_reason, tool_calls, cut, salvaged, call_plan }
    }

    /// Returns this call's reasoning text and whether it produced real,
    /// dispatchable output.
    fn observe_reasoning(&mut self, message: &Message, separate_field: Option<&str>) -> (String, bool) {
        // Why inline reasoning gets its own event while the content stays as it was: #204.
        let mut per_turn_reasoning = String::new();
        if let Some(content) = message.content.as_deref() {
            for reasoning_text in extract_think_blocks(content) {
                self.trajectory.append_model_reasoning(
                    self.state.turns,
                    &reasoning_text,
                    "inline-think-tags",
                );
                per_turn_reasoning.push_str(&reasoning_text);
                per_turn_reasoning.push('\n');
            }
        }
        if let Some(separate) = message.reasoning_content.as_deref() {
            per_turn_reasoning.push_str(separate);
        }
        // The one place this is set, only ever false to true, and the three shapes that
        // count as reasoning: #2164.
        if call_reasoned(&per_turn_reasoning, separate_field, message.content.as_deref()) {
            self.state.dispatch_has_reasoned = true;
        }
        // Captured before salvage clears `content`: #2164.
        let call_had_dispatchable_output = has_dispatchable_output(message);
        // Why: #461.
        if let Some(ReasoningLoopSignal::Suspected { count, window_size }) =
            self.reasoning_loop_detector.record(&per_turn_reasoning)
        {
            eprintln!(
                "darkmux-runtime: ⚠ reasoning-loop suspected — same reasoning content \
                 appeared {} times in {} turns. {}",
                count, window_size, self.feedback_injector.effect()
            );
            self.trajectory.append_reasoning_loop_suspected(self.state.turns, count, window_size);
            self.feedback_injector.queue_reasoning_loop(count, window_size);
        }
        (per_turn_reasoning, call_had_dispatchable_output)
    }

    fn salvage(&mut self, assistant_message: &mut Message, bound: &CallBound, cut: CutSource, completion_tokens: Option<u32>) {
        // Counts JSON well-formedness only, before the name partition; reconcile with the
        // turn's `dispatch.tool.malformed_names`: #2169.
        let salvaged_count = count_well_formed_tool_calls(assistant_message);
        let per_call_cap = bound.per_call_cap;
        let observed_tokens = completion_tokens.unwrap_or(per_call_cap);
        // Why: #2165.
        let cut_bound = bound.cut_bound(cut);
        eprintln!(
            "darkmux-runtime: ⚡ per-turn-cap salvage — completion_tokens=\
             {} hit {}; dispatching {} well-formed tool call(s) and \
             nudging the model to reduce per-call reasoning.",
            observed_tokens, cut_bound.describe(), salvaged_count
        );
        self.trajectory.append_per_turn_cap_salvaged(
            self.state.turns,
            observed_tokens,
            per_call_cap,
            salvaged_count,
            cut_bound,
        );
        // Why only an answer-bound cut nudges, never a routine check-in: #1221, #1959, #2171.
        if salvage_nudges(bound) {
            self.feedback_injector
                .queue_per_turn_cap_approach(observed_tokens, per_call_cap);
        }
        // Why the truncated content goes: #479.
        assistant_message.content = None;
        // Why the call the cap cut in half is dropped: #1959.
        retain_well_formed_tool_calls(assistant_message);
    }

    fn land_message(&mut self, assistant_message: &mut Message, effective_finish_reason: &str, salvaged: bool) {
        // Why a concluding turn folds the regions, only on a terminal finish and never
        // after a salvage: #1221, #1959.
        match turn_end(effective_finish_reason, salvaged) {
            TurnEnd::Fold => self.turn.fold(&mut self.messages, assistant_message),
            // Why the message goes and the accumulation stays: #1221, #3614.
            TurnEnd::Supersede => self.turn.supersede(&mut self.messages),
            TurnEnd::Continue => {}
        }
        self.messages.push(assistant_message.clone());
    }

    fn note_missing_reasoning_region(&mut self, per_turn_reasoning: &str, call_had_dispatchable_output: bool) {
        // Surfaced once, so the record says why the reasoning bound stops applying: #2164.
        if !reports_no_reasoning_region(&self.state, per_turn_reasoning, call_had_dispatchable_output) {
            return;
        }
        let turns = self.state.turns;
        eprintln!(
            "darkmux-runtime: this model has produced no reasoning region \
             in {turns} turn(s) so far — the reasoning check-in bound no \
             longer applies to a fresh turn's first call; only the answer \
             bound does. (#2164)"
        );
        self.trajectory.append_reasoning_bound_not_applied(turns);
        self.state.no_reasoning_region_logged = true;
    }

    fn route(&mut self, call: Call) -> Result<Option<LoopOutcome>> {
        match call.effective_finish_reason.as_str() {
            "stop" => {
                let final_answer = self.turn.pending_answer();
                Ok(Some(self.finish(final_answer, TerminalReason::Stop)))
            }
            "tool_calls" => Ok(self.handle_tool_calls(&call)),
            "length" => self.handle_length(&call),
            other => Err(anyhow!(
                "unexpected finish_reason: {other} — runtime doesn't know \
                 how to handle this. Aborting."
            )),
        }
    }


    fn handle_tool_calls(&mut self, call: &Call) -> Option<LoopOutcome> {
        let calls = call
            .assistant_message
            .tool_calls
            .clone()
            .unwrap_or_default();
        if calls.is_empty() {
            return self.handle_empty_tool_calls(call);
        }
        // Why calls are partitioned before any dispatch, into two invalid buckets: #2169.
        // Why by the plan made before `model.completed`: #2963.
        debug_assert_eq!(
            calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            call.planned_tool_calls
                .iter()
                .flatten()
                .zip(&call.call_plan)
                .filter(|(_, f)| **f != CallFate::Discarded)
                .map(|(c, _)| c.id.as_str())
                .collect::<Vec<_>>(),
            "the plan must cover exactly the calls this arm sees"
        );
        let (calls, ungranted_calls, not_a_tool_calls) =
            partition_by_plan(call.planned_tool_calls.clone().unwrap_or_default(), &call.call_plan);
        self.refuse_invalid_calls(&ungranted_calls, MalformedReason::RealToolNotGranted);
        self.refuse_invalid_calls(&not_a_tool_calls, MalformedReason::NotATool);
        // Why the malformed count resets but the stall budget decays per turn: #2169, #2229.
        let tally = tally_dispatch(&self.state, !calls.is_empty(), call.opened_a_new_turn);
        self.state.count_malformed(tally.consecutive_malformed_turns);
        self.state.stall_recoveries_used = tally.stall_recoveries_used;
        self.state.silent_stalls = self.state.silent_stalls.min(tally.stall_recoveries_used);
        if tally.escalate {
            let consecutive_malformed_turns = tally.consecutive_malformed_turns;
            eprintln!(
                "darkmux-runtime: escalation_triggered — {consecutive_malformed_turns} \
                 consecutive turns produced ONLY invalid/ungranted tool-call names, \
                 none dispatched, no progress possible. Emitting EscalationTriggered \
                 for frontier handoff. (#2169)"
            );
            let final_answer = self.turn.pending_answer();
            return Some(self.escalate(self.state.blame_since(self.state.malformed_from, EscalationReason::MalformedToolCallsExhausted), final_answer));
        }
        self.dispatch_calls(calls);
        // (#3707) A call repeated unbroken to the limit ends the dispatch:
        // the cycle warning already reached the model and changed nothing.
        if let Some((tool, repeats)) = self.cycle_unbroken.take() {
            announce_cycle_unbroken(&tool, repeats);
            let final_answer = self.turn.pending_answer();
            return Some(self.escalate(self.state.blame_since(self.unbroken_repeat.began_on(), EscalationReason::CycleUnbroken), final_answer));
        }
        self.compact_if_needed()
    }

    fn refuse_invalid_calls(&mut self, calls: &[ToolCall], reason: MalformedReason) {
        handle_invalid_tool_calls(
            calls,
            reason,
            &self.allowed_tool_names,
            self.model,
            self.state.turns,
            self.trajectory,
            &mut self.feedback_injector,
            &mut self.messages,
        );
    }

    fn handle_empty_tool_calls(&mut self, call: &Call) -> Option<LoopOutcome> {
        // Why its own detector kind and escalation reason, sharing the stall budget: #1123, #2190.
        if stall_budget_exhausted(&self.state, &self.limits) {
            return Some(self.escalate_empty_tool_calls());
        }
        // Only a wholly empty message is popped; one carrying text keeps its work: #1123, #1221.
        let useless = self.messages.last().is_some_and(has_no_text);
        if useless {
            self.messages.pop();
        }
        self.state.stall_recoveries_used = self.state.stall_recoveries_used.saturating_add(1);
        let bound = call.bound.cut_bound(call.cut);
        let (turns, stall_recoveries_used, stall_recovery_budget) =
            (self.state.turns, self.state.stall_recoveries_used, self.limits.stall_recovery_budget);
        self.trajectory.append_empty_tool_calls_recovered(
            turns,
            call.completion_tokens,
            stall_recoveries_used,
            stall_recovery_budget,
            bound,
        );
        // (#3833) Through `add_notes`, as every runtime note goes: a tool-calls
        // finish has folded the turn, so nothing is live and this appends.
        self.turn.add_notes(&mut self.messages, vec![Message::system(STALL_NUDGE_MESSAGE)]);
        let kept = if useless { "Dropped the useless turn" } else { "KEPT the turn's work" };
        eprintln!(
            "darkmux-runtime: ⏸ empty-tool-calls turn recovered — turn {turns} \
             returned finish_reason=tool_calls with no tool calls. {kept}, \
             injected a nudge; budget \
             {stall_recoveries_used}/{stall_recovery_budget} used, hit {}. (#2190)",
            bound.describe()
        );
        None
    }

    fn escalate_empty_tool_calls(&mut self) -> LoopOutcome {
        // Why the empty message goes before handing off: #1221.
        if self.messages.last().is_some_and(is_blank_assistant) {
            self.messages.pop();
        }
        let (stall_recoveries_used, stall_recovery_budget) =
            (self.state.stall_recoveries_used, self.limits.stall_recovery_budget);
        // Why the line says the budget decays: #2229.
        eprintln!(
            "darkmux-runtime: escalation_triggered — the model returned \
             finish_reason=tool_calls with no tool calls, and the empty- \
             tool-calls recovery budget \
             ({stall_recoveries_used}/{stall_recovery_budget}, decays by \
             one per productive turn) is exhausted; the nudge isn't \
             breaking the pattern. Emitting EscalationTriggered for \
             frontier handoff. (#2190/#2229)"
        );
        let final_answer = self.turn.pending_answer();
        self.escalate(stall_reason(self.state.silent_stalls, EscalationReason::EmptyToolCallsExhausted), final_answer)
    }

    fn dispatch_calls(&mut self, calls: Vec<ToolCall>) {
        // Why the snapshot: each result's checkpoint names the calls still undispatched: #2114.
        let calls_snapshot = calls.clone();
        self.compaction_repeat.record_turn(crate::compaction_repeat::inspected_set(&calls_snapshot));
        for (tool_seq, call) in calls.into_iter().enumerate() {
            self.dispatch_one(&calls_snapshot, tool_seq, call);
        }
    }

    fn dispatch_one(&mut self, calls_snapshot: &[ToolCall], tool_seq: usize, call: ToolCall) {
        self.watch_for_cycle(&call);
        let run = dispatch_marked(&self.tool_start(&calls_snapshot[tool_seq..], tool_seq as u32), &call, dispatch);
        let result = run.result;
        // Classified as the failure-rate detector does; a command that ran and failed is
        // still tool success: #469, #2008.
        let outcome =
            crate::failure_rate::classify_outcome(&call.function.name, &result);
        let tool_ok = outcome.tool_worked();
        self.record_failed_to_run(&call, &result);
        self.trajectory.append_tool_completed(
            self.state.turns,
            tool_seq as u32,
            &call.function.name,
            &call.function.arguments,
            &result,
            &outcome,
            run.emitted.as_ref(),
            run.emit_seq,
        );
        // Only a successful tool call proves work: #466, #469.
        if tool_ok {
            self.prove_work();
        }
        self.track_cadence(&call);
        self.watch_for_failure_cascade(&call, &result);
        if let Some(repeats) = self.unbroken_repeat.record(self.state.turns, &call.function.name, &call.function.arguments, &result) {
            self.cycle_unbroken.get_or_insert((call.function.name.clone(), repeats));
        }
        self.push_tool_result(call.id, call.function.name, result);
        // A checkpoint after every tool result, naming this turn's undispatched calls: #2114.
        let (pending, seq_base) = pending_after(calls_snapshot, tool_seq, tool_seq as u32 + 1);
        self.write_checkpoint(None, pending, seq_base);
    }

    fn watch_for_cycle(&mut self, call: &ToolCall) {
        // Recorded before dispatch so the event lands next to `tool.completed`: #418.
        let Some(CycleSignal::Suspected {
            tool_name,
            canonical_args,
            count,
            window_size,
        }) = self.cycle_detector.record(&call.function.name, &call.function.arguments)
        else {
            return;
        };
        eprintln!("{}", cycle_line(&tool_name, count, window_size, self.feedback_injector.effect()));
        // Why the target file's hash at firing time: #1001.
        let code_hash = detector_code_hash(&canonical_args);
        self.trajectory.append_cycle_suspected(
            self.state.turns,
            &tool_name,
            &canonical_args,
            code_hash.as_deref(),
            count,
            window_size,
        );
        self.feedback_injector.queue_cycle_suspected(
            &tool_name,
            count,
            window_size,
        );
    }

    /// A verifier that never ran is stamped, so a signoff claiming it passed can be
    /// contradicted at the gate: #799.
    fn record_failed_to_run(&mut self, call: &ToolCall, result: &str) {
        let Some(reason) = crate::failure_rate::classify_failed_to_run(&call.function.name, result) else {
            return;
        };
        // Display text only; the gate treats it as advisory: #799.
        let command = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            .ok()
            .and_then(|v| v.get("command").and_then(|c| c.as_str()).map(str::to_string))
            .unwrap_or_else(|| call.function.arguments.clone());
        self.failed_to_run.push(FailedExec {
            command,
            reason: reason.to_string(),
        });
    }

    fn track_cadence(&mut self, call: &ToolCall) {
        // Why same-file repetition: #465.
        let cadence = cadence_after_call(&self.state, &call.function.name, &call.function.arguments);
        self.state.last_edited_path = cadence.last_edited_path;
        self.state.consecutive_same_file_edits = cadence.consecutive_same_file_edits;
        if let Some(fired_path) = cadence.fired {
            eprintln!(
                "darkmux-runtime: ⚠ test-cadence drift — {} \
                 consecutive edits to `{}` without a bash \
                 verification call. {}",
                TEST_CADENCE_DRIFT_THRESHOLD, fired_path, self.feedback_injector.effect()
            );
            self.feedback_injector.queue_test_cadence_drift(
                TEST_CADENCE_DRIFT_THRESHOLD,
                &fired_path,
            );
        }
    }

    fn watch_for_failure_cascade(&mut self, call: &ToolCall, result: &str) {
        // Recorded after dispatch, so the result can be classified: #419.
        let Some(FailureCascadeSignal::Suspected {
            tool_name,
            failure_count,
            reason,
        }) = self.failure_rate_detector.record(
            &call.function.name,
            &call.function.arguments,
            result,
        )
        else {
            return;
        };
        eprintln!("{}", failure_cascade_line(&tool_name, failure_count as usize, self.feedback_injector.effect()));
        // Why the args and the firing-time hash: #1001.
        let code_hash = detector_code_hash(&call.function.arguments);
        self.trajectory.append_tool_repeated_failure(
            self.state.turns,
            &tool_name,
            &call.function.arguments,
            code_hash.as_deref(),
            failure_count,
        );
        self.feedback_injector.queue_tool_failure_cascade(
            &tool_name,
            failure_count as usize,
            &reason,
        );
    }


    /// Appended whole and never rewritten, so every engine keeps its prompt-prefix
    /// cache: #3202.
    fn push_tool_result(&mut self, call_id: String, tool_name: String, result: String) {
        self.messages.push(Message::tool_result(call_id, tool_name, result));
    }

    /// The context check after a tool turn. `Some` ends the dispatch.
    fn compact_if_needed(&mut self) -> Option<LoopOutcome> {
        // Why the estimate is computed every turn and the larger count decides: #854, #2792.
        let effective_prompt_tokens =
            effective_prompt_occupancy(&self.messages, self.state.latest_prompt_tokens, self.state.prompt_anchor);
        // Why a stale count is surfaced once, without gating compaction: #854.
        if stale_count_crossed(&self.state) {
            self.report_stale_prompt_count();
        }
        if !compaction::compaction_is_due(effective_prompt_tokens, &self.messages, self.cfg) {
            // A turn that needed no compaction ends the unproductive episode: #2793.
            self.unproductive_compactions.end_episode();
            return None;
        }
        // Why before another compaction: #3764.
        if let Some(outcome) = self.stop_if_unproductive() {
            return Some(outcome);
        }
        self.compact_thread(effective_prompt_tokens)
    }

    fn report_stale_prompt_count(&mut self) {
        let (latest_prompt_tokens, frozen_prompt_turns) =
            (self.state.latest_prompt_tokens, self.state.frozen_prompt_turns);
        let (sys_chars, prompt_chars) = measure_request_context(&self.messages);
        let estimate = ((sys_chars + prompt_chars) / 4) as u32;
        eprintln!(
            "darkmux-runtime: the endpoint's context token count has been frozen \
             at {latest_prompt_tokens} for {frozen_prompt_turns} turns while the \
             message thread grew — substituting a local estimate ({estimate}) for \
             the compaction decision (the reported count can't gate it). (#854)"
        );
        self.trajectory.append_stale_context_tokens(
            self.state.turns,
            latest_prompt_tokens,
            frozen_prompt_turns,
            estimate,
            self.messages.len(),
        );
    }

    fn compact_thread(&mut self, effective_prompt_tokens: u32) -> Option<LoopOutcome> {
        let before_count = self.messages.len();
        let installed_summary_chars = self.attempt_compaction("compaction");
        // Only an installed compaction is recorded; a refused one still proves work: #2792.
        if let Some(summary) = installed_summary_chars {
            if let Some(outcome) = self.after_installed_compaction(summary, before_count, effective_prompt_tokens) {
                return Some(outcome);
            }
        }
        // Why: #466, #468.
        self.prove_work();
        // Checked after the trajectory append, so the bound-crossing compaction persists: #377.
        if !compaction_bound_reached(self.state.compactions, self.cfg.bail_after_compactions) {
            return None;
        }
        let compactions = self.state.compactions;
        let bail = self.cfg.bail_after_compactions.unwrap_or_default();
        eprintln!(
            "darkmux-runtime: escalation_triggered — \
             compactions ({compactions}) reached bail_after_compactions ({bail}); \
             emitting EscalationTriggered terminal for frontier handoff"
        );
        let final_answer = self.turn.pending_answer();
        Some(self.escalate(EscalationReason::CompactionLimitReached, final_answer))
    }

    /// Returns the installed summary's `(chars, lexically_repaired)`, or `None` when the
    /// compactor's result was refused and skipped.
    fn attempt_compaction(&mut self, label: &str) -> Option<(usize, bool)> {
        // Counted only once a compaction installs: #2792.
        let attempted_generation = self.state.compactions.saturating_add(1);
        // Why two strategies: #352, #372. Why the attempt is announced before the call: #2915.
        self.trajectory.append_compaction_start(attempted_generation, self.cfg.compactor_model.as_deref());
        let summary_chars = match self.cfg.strategy {
            compaction::CompactionStrategy::Narrative => compaction::compact(
                self.compactor_client,
                &mut self.messages,
                attempted_generation,
                self.cfg,
                &mut RecordedCompactorCalls {
                    trajectory: &mut *self.trajectory,
                    inactivity_budget_secs: self.limits.inactivity_budget_secs,
                },
            )
            .map(|chars| (chars, false)),
            compaction::CompactionStrategy::StructuredSlot => {
                self.structured_compaction(attempted_generation)
            }
        };
        // Why a refused compaction is recorded and skipped, never a dispatch kill: #2792.
        match summary_chars {
            Ok(chars) => {
                self.state.compactions = attempted_generation;
                Some(chars)
            }
            Err(e) => {
                eprintln!(
                    "darkmux-runtime: {label} #{attempted_generation} was \
                     refused and SKIPPED, not installed — the conversation is \
                     unchanged and the dispatch continues: {e}"
                );
                self.trajectory.append_compaction_skipped(
                    self.state.turns,
                    attempted_generation,
                    self.messages.len(),
                    &e.to_string(),
                );
                // Not a `continue`: the liveness bookkeeping below must still run: #2792.
                None
            }
        }
    }

    fn structured_compaction(
        &mut self,
        attempted_generation: u32,
    ) -> Result<(usize, bool)> {
        // Why the compacted system message carries the remaining budget: #439.
        let budget = compaction::BudgetSnapshot {
            turns_used: self.state.turns,
            // Why: #457.
            max_turns: self.limits.max_turns,
            cumulative_completion_tokens_used: self.state.total_completion_tokens,
            max_cumulative_completion_tokens: self.limits.max_cumulative_tokens,
            // Why the answer ceiling, on every path: #3142.
            max_tokens_per_call: self.limits.answer_max_tokens,
        };
        compaction::structured_compact(
            self.compactor_client,
            &mut self.messages,
            attempted_generation,
            self.cfg,
            Some(budget),
            &mut RecordedCompactorCalls {
                trajectory: &mut *self.trajectory,
                inactivity_budget_secs: self.limits.inactivity_budget_secs,
            },
        )
        .map(|(parsed, summary_chars)| {
            // Best-effort, never fails the dispatch: #372.
            persist_structured_compaction_output(
                &crate::trajectory::runtime_dir(),
                attempted_generation,
                &parsed,
            );
            (summary_chars, parsed.compaction_metadata.lexically_repaired == Some(true))
        })
    }

    /// Everything that describes a compaction that ACTUALLY INSTALLED. `Some`
    /// ends the dispatch.
    fn after_installed_compaction(
        &mut self,
        (summary_chars, lexically_repaired): (usize, bool),
        before_count: usize,
        effective_prompt_tokens: u32,
    ) -> Option<LoopOutcome> {
        let after_count = self.messages.len();
        // Why the effective count before and an estimate after: #557, #854, #885.
        let tokens_before = effective_prompt_tokens;
        let (sys_chars, prompt_chars) = measure_request_context(&self.messages);
        let tokens_after = ((sys_chars + prompt_chars) / 4) as u32;
        self.trajectory.append_compaction(
            self.state.compactions,
            before_count,
            after_count,
            crate::trajectory::InstalledSummary { summary_chars, lexically_repaired },
            tokens_before,
            tokens_after,
        );
        // Why a successful compaction can still be a loop, named before the general case: #3013.
        self.compaction_repeat.compacted();
        if self.compaction_repeat.consecutive() == 0 {
            self.state.rereads_from = self.state.turns;
        }
        if reread_loop_escalates(self.compaction_repeat.consecutive()) {
            announce_reread_loop(self.compaction_repeat.consecutive());
            let final_answer = self.turn.pending_answer();
            return Some(self.escalate(self.state.blame_since(self.state.rereads_from, EscalationReason::CompactionRereadLoop), final_answer));
        }
        // Why a compaction that stays above its trigger is unproductive: #2793.
        self.unproductive_compactions
            .record(compacted(&self.messages, tokens_after), self.cfg.effective_trigger_tokens());
        if let Some(outcome) = self.stop_if_unproductive() {
            return Some(outcome);
        }
        // Why staleness tracking restarts: #854.
        self.state.frozen_prompt_turns = 0;
        self.state.prev_prompt_tokens = None;
        // Why a nudge after every compaction: #457.
        self.feedback_injector.queue_post_compaction(self.state.turns);
        None
    }

    /// Why no latch: #2805.
    fn stop_if_unproductive(&mut self) -> Option<LoopOutcome> {
        let consecutive_unproductive_compactions = self.unproductive_compactions.consecutive();
        if !unproductive_compactions_escalate(consecutive_unproductive_compactions) {
            return None;
        }
        let tokens_after = self.unproductive_compactions.left_tokens();
        let trigger = self.cfg.effective_trigger_tokens();
        eprintln!(
            "darkmux-runtime: {consecutive_unproductive_compactions} \
             compactions in a row have left the thread at \
             ~{tokens_after} tokens, still at or above the \
             {trigger}-token compaction trigger — the compactor \
             cannot reduce this thread below its own trigger, so \
             every remaining turn would pay a compactor dispatch \
             and none would buy a turn without one. ESCALATING to \
             the frontier rather than burning the difference. Raise \
             the profile's n_ctx or reduce per-turn tool output to \
             let this workload run locally. (#2805)"
        );
        self.trajectory.append_compaction_unproductive(
            self.state.turns,
            consecutive_unproductive_compactions,
            tokens_after,
            trigger,
        );
        // Why escalate rather than report, as a graceful terminal: #2805.
        let final_answer = self.turn.pending_answer();
        Some(self.escalate(EscalationReason::CompactionUnproductive, final_answer))
    }


    fn handle_length(&mut self, call: &Call) -> Result<Option<LoopOutcome>> {
        // Why the runaway-reasoning shape recovers and other length shapes do not: #414.
        let message = &call.assistant_message;
        let is_useless_stall = has_no_text(message) && !has_tool_calls(message);
        // Why a cap hit recovers, only a measured finish below the cap is an overflow, and
        // an unknown cut reads as ours: #1221, #2836.
        let cap_cliff = call.cut.is_ours_or_unknown();
        let content_slice = message.content.as_deref().unwrap_or("");
        // Why: #3856.
        let separate_reasoning = message.reasoning_content.as_deref().unwrap_or("");
        // Emptiness is judged on this call, not the turn: #1221, #3833.
        let slice = self.turn.slice_kind(separate_reasoning, content_slice, has_tool_calls(message));
        let effect = self.cut_effect(slice, is_useless_stall, cap_cliff);
        // Why this call is banked before any exit: #3866.
        self.turn.count(slice);
        self.turn.absorb_reply(separate_reasoning, content_slice);
        let ended = match effect {
            LengthEffect::Overflow => return Err(context_overflow(call)),
            LengthEffect::Escalate => {
                self.state.count_silence(call.cut, 1);
                Some(self.escalate_stall())
            }
            LengthEffect::Checkpoint => self.checkpoint(call),
            LengthEffect::RecoverStall => {
                self.recover_cut_stall(call, slice);
                None
            }
        };
        if ended.is_some() {
            return Ok(ended);
        }
        let tokens_str = completion_tokens_label(call.completion_tokens, call.cut_estimate);
        let shape = if is_useless_stall {
            "reasoning-only up to the cap"
        } else {
            "partial content truncated at the cap"
        };
        let (turns, stall_recoveries_used, stall_recovery_budget) =
            (self.state.turns, self.state.stall_recoveries_used, self.limits.stall_recovery_budget);
        eprintln!(
            "darkmux-runtime: ⏸ per-call budget reached — turn {turns} \
             emitted {tokens_str} ({shape}); the turn's \
             reasoning was NOT discarded. Recovery budget \
             {stall_recoveries_used}/{stall_recovery_budget}. (#1221)"
        );
        Ok(None)
    }

    /// Why rereads close an open thought and end a closed one: #3866.
    fn cut_effect(&self, slice: SliceKind, is_useless_stall: bool, cap_cliff: bool) -> LengthEffect {
        let stalled = self.turn.stalls(slice, self.limits.stall_recovery_budget);
        match length_effect(&self.state, &self.limits, is_useless_stall, cap_cliff, stalled) {
            LengthEffect::RecoverStall if slice == SliceKind::Reread && self.turn.think_closed => LengthEffect::Escalate,
            effect => effect,
        }
    }

    /// Why a reread spends none of the stall budget: #3866.
    fn recover_cut_stall(&mut self, call: &Call, slice: SliceKind) {
        if self.turn.replies_to_a_note() && self.turn.writing_thought() {
            self.turn.close_thought();
            self.turn.rereads_in_a_row = 0;
        }
        self.record_discarded_calls(call.cut);
        self.recover_stall(call, u32::from(slice != SliceKind::Reread));
        if self.turn.replies_to_a_note() {
            self.turn.hand_back(&mut self.messages);
        }
    }

    fn escalate_stall(&mut self) -> LoopOutcome {
        let (stall_recoveries_used, stall_recovery_budget) =
            (self.state.stall_recoveries_used, self.limits.stall_recovery_budget);
        // Why the line says the budget decays: #2229.
        eprintln!("{}", stall_escalation_line(stall_recoveries_used, stall_recovery_budget));
        let final_answer = self.turn.answer_at_escalation();
        self.escalate(stall_reason(self.state.silent_stalls, EscalationReason::IntraTurnStallExhausted), final_answer)
    }

    fn recover_stall(&mut self, call: &Call, spent: u32) {
        self.state.count_silence(call.cut, spent);
        self.state.stall_recoveries_used = self.state.stall_recoveries_used.saturating_add(spent);
        // Why an empty completion keeps the stall recovery and the accumulation: #1221.
        // Why the nudge goes ahead of the prefill: #3824, #3833.
        let bound = call.bound.cut_bound(call.cut);
        recover_intra_turn_stall(
            &mut self.messages,
            self.trajectory,
            self.state.turns,
            call.completion_tokens,
            self.state.stall_recoveries_used,
            self.limits.stall_recovery_budget,
            bound,
        );
        // Why the note stands alone: #3858.
        if !self.turn.replies_to_a_note() {
            self.turn.add_notes(&mut self.messages, vec![Message::system(STALL_NUDGE_MESSAGE)]);
        }
        // Only a turn with nothing banked starts fresh: #1221.
        self.state.resuming_after_checkpoint = self.turn.has_prefill();
        let (turns, stall_recoveries_used, stall_recovery_budget) =
            (self.state.turns, self.state.stall_recoveries_used, self.limits.stall_recovery_budget);
        eprintln!(
            "{}",
            stall_recovered_line(
                has_no_text(&call.assistant_message),
                turns,
                &format!("{stall_recoveries_used}/{stall_recovery_budget}"),
                &bound.describe(),
            )
        );
    }

    /// (#1221) CHECKPOINT, not a cap. `Some` ends the dispatch.
    fn checkpoint(&mut self, call: &Call) -> Option<LoopOutcome> {
        // Why the whole accumulation is handed back and judged: #1221.
        let writing_thought = self.turn.writing_thought();
        let carried = self.turn.carried().to_string();
        self.state.checkpoints_used = self.state.checkpoints_used.saturating_add(1);
        self.state.count_silence(call.cut, 0);
        // Why the generation budget is drawn here but acted on after the gate: #2171, #2633.
        let (drawn, generation_budget_exhausted) = draw_generation_budget(&self.state, &call.bound, &self.limits);
        self.state.generation_continuations_this_turn = drawn;
        // The continuation bound that does not depend on the kind of check-in: #3074.
        let window_filled = turn_fills_window(self.cfg.context_window, self.state.turn_completion_tokens);
        // The region being written is always judged, with a tail sized by the bound that
        // ended this call: #1221, #2258, #2836.
        let governing_interval = governing_interval(call.cut, &call.bound);
        let degenerate = self.judge_slice(call, &carried, governing_interval);
        // Why a repeating answer hands off with its work attached, and the budget stops after
        // the gate but before the remedies; repetition stops a turn, never deletes it: #1221, #2633.
        let limit = ContinuationLimit::reached(generation_budget_exhausted, window_filled);
        match checkpoint_remedy(degenerate, writing_thought, limit, self.turn.think_closed) {
            Remedy::HandOff => return Some(self.hand_off_repeating_answer()),
            Remedy::StopAt(limit) => return Some(self.stop_at_continuation_limit(limit)),
            Remedy::CloseThought => {
                let checkpoints_used = self.state.checkpoints_used;
                eprintln!(
                    "darkmux-runtime: ⏹ checkpoint {checkpoints_used} — the reasoning is \
                     repeating (degeneracy gate); closing the thought so the model \
                     answers from what it has. (#1221)"
                );
                // Written into the accumulation, so everything after it is the answer: #1221.
                self.turn.close_thought();
            }
            Remedy::ContinueClosed => {
                let checkpoints_used = self.state.checkpoints_used;
                eprintln!(
                    "darkmux-runtime: ⏵ checkpoint {checkpoints_used} — thought already \
                     closed; handing back the answer so far so the model finishes it. \
                     (#1221)"
                );
            }
            Remedy::ContinueOpen => {
                let checkpoints_used = self.state.checkpoints_used;
                eprintln!(
                    "darkmux-runtime: ⏵ checkpoint {checkpoints_used} — reasoning is not \
                     repeating; handing it back OPEN so the model continues. (#1221)"
                );
            }
        }
        self.record_discarded_calls(call.cut);
        // The prefill replaces its predecessor: one growing assistant message: #1221.
        self.messages.pop();
        self.turn.hand_back(&mut self.messages);
        None
    }

    /// Run the degeneracy gate over the carried region and record the
    /// checkpoint. Returns whether the verdict is to conclude.
    fn judge_slice(&mut self, call: &Call, carried: &str, governing_interval: u32) -> bool {
        // Detection applies to any output; only the remedy differs: #1221. Why measuring
        // and obeying are split: #2846.
        let policy = crate::detection::degeneracy_policy();
        let measured = policy.measures().then(|| crate::reasoning_loop::measure_and_judge(carried, governing_interval));
        let (tail_ratio, would_conclude) = (measured.and_then(|(ratio, _)| ratio), measured.map(|(_, judged)| judged));
        let degenerate = would_conclude.unwrap_or(false) && policy.acts();
        // Every continuation is the same logical turn, a conclude included: #1221.
        self.state.resuming_after_checkpoint = true;
        // A checkpoint can name either bound: #2165, #2171.
        let bound = call.bound.cut_bound(call.cut);
        self.trajectory.append_checkpoint(
            self.state.turns,
            self.state.checkpoints_used,
            crate::trajectory::CheckpointVerdict {
                slice_tokens: call.completion_tokens,
                tail_ratio,
                verdict: if degenerate { darkmux_trajectory::Verdict::Conclude } else { darkmux_trajectory::Verdict::Continue },
                judged_chars: carried.chars().count(),
                policy: policy.as_str(),
                would_conclude,
            },
            bound,
        );
        // The gate imposes no limit of its own; which e-stops bound a checkpointing turn:
        // #1221, #3074.
        degenerate
    }

    fn hand_off_repeating_answer(&mut self) -> LoopOutcome {
        let checkpoints_used = self.state.checkpoints_used;
        eprintln!(
            "darkmux-runtime: ⏹ checkpoint {checkpoints_used} — the ANSWER \
             region is repeating and there is no thought left to close. \
             Escalating for handoff with everything banked so far ATTACHED. \
             (#1221)"
        );
        let final_answer = self.turn.pending_answer();
        self.escalate(self.state.blame_since(self.state.turns, EscalationReason::IntraTurnStallExhausted), final_answer)
    }

    fn stop_at_continuation_limit(&mut self, limit: ContinuationLimit) -> LoopOutcome {
        let facts = ContinuationFacts {
            turns: self.state.turns,
            turn_tokens: self.state.turn_completion_tokens,
            checkpoints: self.state.checkpoints_used,
            model: self.model,
            latest_prompt_tokens: self.state.latest_prompt_tokens,
            turn_delay_ms: self.limits.turn_delay_ms,
            generation_interval: self.limits.generation_interval,
            generation_continuations: self.state.generation_continuations_this_turn,
            max_generation_continuations: self.limits.max_generation_continuations,
            answer_max_tokens: self.limits.answer_max_tokens,
            silent_cuts: self.state.silent_cuts_this_turn,
        };
        let final_answer = self.turn.pending_answer();
        continuation_limit_outcome(
            self.trajectory,
            limit,
            facts,
            final_answer,
            std::mem::take(&mut self.messages),
            self.failed_to_run.clone(),
        )
    }

    fn record_discarded_calls(&mut self, cut: CutSource) {
        // Records what the pop destroys, the one silent tool-call discard: #2836.
        let Some(dropped) = self.messages.last() else {
            return;
        };
        for tc in dropped.tool_calls.iter().flatten() {
            eprintln!(
                "darkmux-runtime: ✖ discarded tool call `{}` — the \
                 check-in cut it after {} characters of arguments, \
                 which do not parse. The call is NOT dispatched and \
                 NOT sent back. (#2836)",
                tc.function.name,
                tc.function.arguments.chars().count()
            );
            self.trajectory.append_tool_call_discarded(
                self.state.turns,
                &sanitize_sample_name_prefix(&tc.function.name),
                tc.function.arguments.chars().count(),
                cut.wire_label(),
            );
        }
    }
}

/// Strips `reasoning_content` (promoting it on a terminal turn with none) and returns
/// what the field held before: #406, #1050, #2164. Why never once `answering`: #3966.
fn strip_reasoning(response: &mut crate::lmstudio::ChatResponse, answering: bool) -> Option<String> {
    let choice = response.choices.first_mut()?;
    let finish = choice.finish_reason.clone();
    if answering && finish != "length" {
        return choice.message.reasoning_content.take();
    }
    promote_terminal_reasoning(&mut choice.message, &finish)
}

/// The calls still to run after `idx`, and the first one's `tool_seq`: #2114.
fn pending_after(batch: &[ToolCall], idx: usize, next_seq: u32) -> (Option<Vec<ToolCall>>, u32) {
    let remaining: Vec<ToolCall> = batch[idx + 1..].to_vec();
    if remaining.is_empty() {
        (None, 0)
    } else {
        (Some(remaining), next_seq)
    }
}

/// The hard error for a `length` finish below our own cap.
fn context_overflow(call: &Call) -> anyhow::Error {
    let wire_max_tokens = call.bound.wire_max_tokens;
    anyhow!(
        "model returned finish_reason=length with partial content \
         BELOW the per-call cap (completion_tokens {} < \
         max_tokens_per_call {wire_max_tokens}) — context overflow: \
         prompt_tokens crossed the model's loaded context window. \
         Compaction may need a smaller threshold or a larger n_ctx.",
        call.completion_tokens
            .map(|n| n.to_string())
            .unwrap_or_else(|| "<unknown>".to_string())
    )
}

fn stall_escalation_line(used: u32, budget: u32) -> String {
    let why = if used < budget {
        format!("{budget} calls in a row only reread the closed reasoning they were handed")
    } else {
        format!(
            "intra-turn stall recovery budget ({used}/{budget}, decays by one per productive turn) \
             is exhausted; the nudge isn't breaking the pattern"
        )
    };
    format!("darkmux-runtime: escalation_triggered — {why}. Emitting EscalationTriggered for frontier handoff. (#2229)")
}

fn stall_recovered_line(empty: bool, turns: u32, budget: &str, hit: &str) -> String {
    let what = if empty {
        "with an EMPTY completion, so there is nothing to resume. Dropped the useless turn"
    } else {
        "but only repeated what it had already written"
    };
    format!(
        "darkmux-runtime: ⏸ intra-turn stall recovered — turn {turns} hit \
         the boundary {what}; budget {budget} used, hit {hit}. (#1123/#1221)"
    )
}

fn schema_chars(tool_defs: &[crate::lmstudio::ToolDef]) -> usize {
    serde_json::to_string(tool_defs).map_or(0, |schemas| schemas.len())
}

fn cycle_line(tool_name: &str, count: usize, window_size: usize, effect: &str) -> String {
    format!(
        "darkmux-runtime: ⟳ cycle suspected — tool `{tool_name}` called {count} times in \
         the last {window_size} turns with the same canonical args. {effect}"
    )
}

fn failure_cascade_line(tool_name: &str, failure_count: usize, effect: &str) -> String {
    format!(
        "darkmux-runtime: ✕ tool-failure cascade — `{tool_name}` failed {failure_count} times \
         since it last succeeded. The tool or its environment may need operator attention. {effect}"
    )
}

#[cfg(test)]
mod line_tests {
    use super::*;

    /// Why: #3766.
    #[test]
    fn a_detector_line_ends_with_what_it_did() {
        let effect = FeedbackInjector::new().effect();
        for line in [cycle_line("read", 3, 10, effect), failure_cascade_line("edit", 3, effect)] {
            assert!(line.ends_with(effect) && !line.contains("  "), "{line}");
        }
    }

    /// (#3142 item 3) The line reads as one sentence: no run of spaces where
    /// a source line break used to be.
    #[test]
    fn the_empty_stall_line_has_no_broken_join() {
        let line = stall_recovered_line(true, 7, "1/3", "the generation check-in");
        assert!(!line.contains("  "), "{line}");
        assert!(line.contains("turn 7 hit the boundary with an EMPTY completion, so there is nothing to resume."), "{line}");
        assert!(line.contains("budget 1/3 used, hit the generation check-in."), "{line}");
    }

    #[test]
    fn an_escalation_says_whether_the_budget_or_the_rereads_ended_it() {
        assert!(stall_escalation_line(2, 2).contains("budget (2/2, decays by one per productive turn) is exhausted; the nudge"));
        let rereads = stall_escalation_line(0, 2);
        assert!(rereads.contains("2 calls in a row only reread") && !rereads.contains("exhausted"), "{rereads}");
    }

    /// Why: #3866.
    #[test]
    fn a_stall_that_wrote_text_is_not_called_empty() {
        let line = stall_recovered_line(false, 7, "1/3", "the generation check-in");
        assert!(line.contains("turn 7 hit the boundary but only repeated what it had already written; budget 1/3"), "{line}");
        assert!(!line.contains("EMPTY") && !line.contains("nudge") && !line.contains("  "), "{line}");
    }
}
