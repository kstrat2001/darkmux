//! Trajectory recording: one JSONL event per line under `<out-dir>/.darkmux-runtime/`.
//! An open failure degrades to a no-op so instrumentation never blocks a dispatch: #198.

use darkmux_trajectory as dt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::lmstudio::ToolCall;
use darkmux_trajectory::UsageCounts;

/// The endpoint's count, and the runtime's estimate for a call it cut; never merged: #3013.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallTokens<'a> {
    pub reported: Option<&'a UsageCounts>,
    pub estimate: Option<u64>,
}

/// What a reply said of itself and of its stream.
#[derive(Debug, Clone, Copy, Default)]
pub struct Answered<'a> {
    pub model: Option<&'a str>,
    pub fault: Option<dt::StreamFault>,
}

/// Why separate from /workspace: #611. Must match the mount in darkmux-crew's
/// dispatch_internal.rs.
pub const RUNTIME_OUT_BASE: &str = "/darkmux-out";

/// Why an override: #316, #3112.
pub const OUT_DIR_ENV: &str = "DARKMUX_RUNTIME_OUT_DIR";

pub fn out_base() -> std::path::PathBuf {
    match std::env::var_os(OUT_DIR_ENV) {
        Some(dir) if !dir.is_empty() => dir.into(),
        _ => RUNTIME_OUT_BASE.into(),
    }
}

/// Why 512: #1219.
const MAX_TOOL_ARGS_CHARS: usize = 512;

/// The host's `MAX_TRAJ_FIELD_BYTES`; a longer path is left out, never clipped: #2963.
const MAX_TOOL_PATH_BYTES: usize = 4 * 1024;

/// Only the `path` argument ever leaves this function: #2963.
fn tool_call_path(name: &str, arguments: &str) -> Option<String> {
    let tool = crate::tools::Tool::from_name(name)?;
    if !tool.takes_path() {
        return None;
    }
    let args: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let path = args.as_object()?.get("path")?.as_str()?;
    if path.is_empty() || path.len() > MAX_TOOL_PATH_BYTES {
        return None;
    }
    Some(path.to_string())
}

fn cap_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

pub fn runtime_dir() -> std::path::PathBuf {
    out_base().join(dt::TRAJECTORY_SUBDIR)
}

/// Why `lexically_repaired`: #3074.
#[derive(Debug, Clone, Copy)]
pub struct InstalledSummary {
    pub summary_chars: usize,
    pub lexically_repaired: bool,
}

pub struct Trajectory {
    file: Option<File>,
    started: Instant,
    /// Set by whichever exit writes `dispatch.complete` first: #3014.
    terminal_written: Arc<AtomicBool>,
}

/// The signal path's handle on the file: #3014.
pub struct InterruptWriter {
    file: File,
    started: Instant,
    terminal_written: Arc<AtomicBool>,
}

impl InterruptWriter {
    pub fn write_interrupted(&mut self) -> bool {
        if self.terminal_written.swap(true, Ordering::SeqCst) {
            return false;
        }
        let event = dt::TrajectoryEvent::DispatchComplete(dt::DispatchComplete {
            ts: unix_ms(),
            result: dt::RESULT_INTERRUPTED.to_string(),
            wall_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            turn_delay_effective_ms: None,
        });
        let mut line = serde_json::to_string(&event).unwrap_or_default();
        line.push('\n');
        self.file.write_all(line.as_bytes()).and_then(|()| self.file.sync_data()).is_ok()
    }
}

/// Why `judged_chars`: a `continue` over a near-empty slice is a vacuous pass: #2836.
pub struct CheckpointVerdict<'a> {
    pub slice_tokens: Option<u32>,
    pub tail_ratio: Option<f32>,
    pub verdict: dt::Verdict,
    pub judged_chars: usize,
    /// Why stamped: #2846.
    pub policy: &'a str,
    /// What the detector found, whether or not the policy let it act: #2846.
    pub would_conclude: Option<bool>,
}

impl Trajectory {
    pub fn open(base_dir: &Path) -> Self {
        let dir = base_dir.join(dt::TRAJECTORY_SUBDIR);
        let trajectory_path = dir.join(dt::TRAJECTORY_FILE);

        match try_open(&dir, &trajectory_path) {
            Ok(file) => {
                eprintln!(
                    "darkmux-runtime: trajectory → {}",
                    trajectory_path.display()
                );
                let mut recorder = Self {
                    file: Some(file),
                    started: Instant::now(),
                    terminal_written: Arc::new(AtomicBool::new(false)),
                };
                // The data-shape version comes first: #3035.
                recorder.write_event(dt::TrajectoryEvent::Header(dt::Header {
                    schema_version: dt::TRAJECTORY_SCHEMA_VERSION.to_string(),
                }));
                recorder
            }
            Err(e) => {
                eprintln!(
                    "darkmux-runtime: trajectory recording disabled ({e}); \
                     dispatch will continue without it"
                );
                Self {
                    file: None,
                    started: Instant::now(),
                    terminal_written: Arc::new(AtomicBool::new(false)),
                }
            }
        }
    }

    /// Why: #3014.
    pub fn interrupt_writer(&self) -> Option<InterruptWriter> {
        Some(InterruptWriter {
            file: self.file.as_ref()?.try_clone().ok()?,
            started: self.started,
            terminal_written: Arc::clone(&self.terminal_written),
        })
    }

    /// Why `tools` is the advertised list, not the requested one: #2268.
    pub fn append_dispatch_start(
        &mut self,
        model: &str,
        system_chars: usize,
        prompt_chars: usize,
        tools: &[&str],
        request: Option<dt::RequestSettings>,
    ) {
        self.write_event(dt::TrajectoryEvent::DispatchStart(dt::DispatchStart {
            ts: unix_ms(),
            model: model.to_string(),
            system_chars: system_chars as u64,
            prompt_chars: prompt_chars as u64,
            tools: tools.iter().map(|t| t.to_string()).collect(),
            request,
        }));
    }

    pub fn append_model_completed(
        &mut self,
        seq: u32,
        finish_reason: &str,
        tokens: CallTokens<'_>,
        tool_calls: Option<&[ToolCall]>,
        // Why: #2963.
        runs: Option<&[bool]>,
        answered: Answered<'_>,
    ) {
        let tool_calls = tool_calls.map(|calls| {
            calls
                .iter()
                .enumerate()
                .map(|(i, c)| dt::ToolCallEntry {
                    id: c.id.clone(),
                    name: c.function.name.clone(),
                    arguments_chars: c.function.arguments.len() as u64,
                    // The path argument only, never the content: #2963.
                    path: tool_call_path(&c.function.name, &c.function.arguments),
                    runs: (runs.and_then(|r| r.get(i)) == Some(&false)).then_some(false),
                })
                .collect()
        });
        self.write_event(dt::TrajectoryEvent::ModelCompleted(dt::ModelCompleted {
            seq: u64::from(seq),
            ts: unix_ms(),
            finish_reason: finish_reason.to_string(),
            usage: tokens.reported.map(dt::Usage::from),
            tool_calls,
            // Never copied from the request: #2902.
            reported_model: answered.model.map(str::to_string),
            calls_planned: runs.is_some(),
            completion_estimate: tokens.estimate,
            stream_fault: answered.fault,
        }));
    }

    /// Written before the compactor call so a running compaction is visible: #2915.
    pub fn append_compaction_start(&mut self, generation: u32, requested_model: Option<&str>) {
        self.write_event(dt::TrajectoryEvent::CompactionStart(dt::CompactionStart {
            generation: u64::from(generation),
            ts: unix_ms(),
            requested_model: requested_model.map(str::to_string),
        }));
    }

    /// Why its own event, not a `model.completed`: #2902.
    pub fn append_compaction_call(&mut self, call: &crate::compaction::CompactorCall) {
        self.write_event(dt::TrajectoryEvent::CompactionCall(dt::CompactionCall {
            generation: u64::from(call.generation),
            ts: unix_ms(),
            requested_model: call.requested_model.clone(),
            usage: call.usage.as_ref().map(dt::Usage::from),
            reported_model: call.reported_model.clone(),
        }));
    }

    /// Carries the full reasoning text: #204.
    pub fn append_model_reasoning(
        &mut self,
        seq: u32,
        reasoning_text: &str,
        format: &str,
    ) {
        self.write_event(dt::TrajectoryEvent::Reasoning(dt::Reasoning {
            seq: u64::from(seq),
            ts: unix_ms(),
            reasoning_text: reasoning_text.to_string(),
            reasoning_chars: reasoning_text.chars().count() as u64,
            reasoning_format: Some(format.to_string()),
        }));
    }

    /// Why: #419.
    pub fn append_tool_repeated_failure(
        &mut self,
        seq: u32,
        tool_name: &str,
        // Why the args and the file's hash: #1001.
        canonical_args: &str,
        code_hash: Option<&str>,
        failure_count: u32,
    ) {
        self.write_event(dt::TrajectoryEvent::RepeatedToolFailure(dt::RepeatedToolFailure {
            seq: u64::from(seq),
            ts: unix_ms(),
            tool_name: tool_name.to_string(),
            canonical_args: canonical_args.to_string(),
            code_hash: code_hash.map(str::to_string),
            failure_count: u64::from(failure_count),
        }));
    }

    /// Why its own event type, not another `model.completed`: #1221. Why `bound`: #2165.
    pub fn append_checkpoint(
        &mut self,
        seq: u32,
        checkpoint: u32,
        v: CheckpointVerdict<'_>,
        bound: crate::bounds::BoundRef,
    ) {
        let CheckpointVerdict { slice_tokens, tail_ratio, verdict, judged_chars, policy, would_conclude } = v;
        self.write_event(dt::TrajectoryEvent::Checkpoint(dt::Checkpoint {
            seq: u64::from(seq),
            ts: unix_ms(),
            checkpoint: u64::from(checkpoint),
            slice_tokens: slice_tokens.map(u64::from),
            // `null`, not 0.0, for a slice too short to judge: #1221.
            tail_ratio: tail_ratio.map(f64::from),
            verdict,
            judged_chars: Some(judged_chars as u64),
            policy: Some(policy.to_string()),
            would_conclude,
            bound: Some(bound_value(bound)),
        }));
    }

    /// Why `bound`: #2165.
    pub fn append_intra_turn_stall_recovered(
        &mut self,
        seq: u32,
        completion_tokens: Option<u32>,
        recoveries_used: u32,
        recoveries_budget: u32,
        bound: crate::bounds::BoundRef,
    ) {
        // `null`, not 0, when the response carried no usage: #414.
        self.write_event(dt::TrajectoryEvent::IntraTurnStallRecovered(stall_recovered(
            seq,
            completion_tokens,
            recoveries_used,
            recoveries_budget,
            bound,
        )));
    }

    /// Why its own event type, not the runaway-reasoning one: #2190.
    pub fn append_empty_tool_calls_recovered(
        &mut self,
        seq: u32,
        completion_tokens: Option<u32>,
        recoveries_used: u32,
        recoveries_budget: u32,
        bound: crate::bounds::BoundRef,
    ) {
        self.write_event(dt::TrajectoryEvent::EmptyToolCallsRecovered(stall_recovered(
            seq,
            completion_tokens,
            recoveries_used,
            recoveries_budget,
            bound,
        )));
    }

    /// Why: #3839.
    pub fn append_endpoint_tool_call_refused(
        &mut self,
        seq: u32,
        message: &str,
        consecutive_malformed_turns: u32,
        limit: u32,
        reason: Option<dt::MalformedReason>,
    ) {
        self.write_event(dt::TrajectoryEvent::EndpointToolCallRefused(dt::EndpointToolCallRefused {
            seq: u64::from(seq),
            ts: unix_ms(),
            message: message.to_string(),
            consecutive_malformed_turns: u64::from(consecutive_malformed_turns),
            limit: u64::from(limit),
            reason,
        }));
    }

    /// Stamps the model and prompt tokens at the moment of escalation: #2190. `reason` is
    /// [`escalation_reason_str`], shared with the envelope.
    pub fn append_escalation_triggered(
        &mut self,
        seq: u32,
        reason: &str,
        model: &str,
        prompt_tokens: u32,
    ) {
        self.write_event(dt::TrajectoryEvent::EscalationTriggered(dt::EscalationTriggered {
            seq: u64::from(seq),
            ts: unix_ms(),
            reason: reason.to_string(),
            model: model.to_string(),
            prompt_tokens: u64::from(prompt_tokens),
        }));
    }

    /// One event per turn-delay rest, after clamping: #2094. Every other rest goes through
    /// [`Self::append_paced_rest`]: #2165.
    pub fn append_rest(&mut self, seq: u32, ms: u64) {
        self.write_event(dt::TrajectoryEvent::Rest(dt::Rest {
            seq: u64::from(seq),
            ts: unix_ms(),
            ms,
            reason: dt::RestReason::TurnDelay,
            state: None,
        }));
    }

    /// Why a separate method: #2114. Why `state` is forwarded, `null` when unset: #2165.
    pub fn append_paced_rest(&mut self, seq: u32, ms: u64, reason: &str, state: Option<&str>) {
        self.write_event(dt::TrajectoryEvent::Rest(dt::Rest {
            seq: u64::from(seq),
            ts: unix_ms(),
            ms,
            reason: dt::RestReason::from(reason.to_string()),
            state: state.map(str::to_string),
        }));
    }

    pub fn append_cycle_suspected(
        &mut self,
        seq: u32,
        tool_name: &str,
        canonical_args: &str,
        // Why: #1001.
        code_hash: Option<&str>,
        count: usize,
        window_size: usize,
    ) {
        self.write_event(dt::TrajectoryEvent::CycleSuspected(dt::CycleSuspected {
            seq: u64::from(seq),
            ts: unix_ms(),
            tool_name: tool_name.to_string(),
            canonical_args: canonical_args.to_string(),
            code_hash: code_hash.map(str::to_string),
            count: count as u64,
            window_size: window_size as u64,
        }));
    }

    /// Why: #479; `bound`: #2165. `salvaged_tool_calls` counts well-formed JSON, not calls
    /// dispatched: #2169.
    pub fn append_per_turn_cap_salvaged(
        &mut self,
        seq: u32,
        completion_tokens: u32,
        cap: u32,
        salvaged_tool_calls: usize,
        bound: crate::bounds::BoundRef,
    ) {
        self.write_event(dt::TrajectoryEvent::PerTurnCapSalvaged(dt::PerTurnCapSalvaged {
            seq: u64::from(seq),
            ts: unix_ms(),
            completion_tokens: u64::from(completion_tokens),
            cap: u64::from(cap),
            salvaged_tool_calls: salvaged_tool_calls as u64,
            bound: Some(bound_value(bound)),
        }));
    }

    /// Why this event exists: #2836. `name` arrives sanitized by
    /// `loop_runner::sanitize_sample_name_prefix`.
    pub fn append_tool_call_discarded(
        &mut self,
        seq: u32,
        name: &str,
        arguments_chars: usize,
        cut: &str,
    ) {
        self.write_event(dt::TrajectoryEvent::ToolCallDiscarded(dt::ToolCallDiscarded {
            seq: u64::from(seq),
            ts: unix_ms(),
            name: name.to_string(),
            arguments_chars: arguments_chars as u64,
            cut: cut.to_string(),
        }));
    }

    /// Why every look, not just the cuts: #2844. Why `policy` and `acted` are stamped here: #2887.
    #[allow(clippy::too_many_arguments)]
    pub fn append_gate_observation(
        &mut self,
        seq: u32,
        observation: u32,
        slice_chars: usize,
        ratio: Option<f32>,
        interval_tokens: u32,
        degenerate: bool,
        policy: &str,
        acted: bool,
    ) {
        self.write_event(dt::TrajectoryEvent::GateObservation(dt::GateObservation {
            seq: u64::from(seq),
            ts: unix_ms(),
            observation: u64::from(observation),
            slice_chars: slice_chars as u64,
            tail_ratio: ratio.map(f64::from),
            interval_tokens: u64::from(interval_tokens),
            degenerate,
            policy: Some(policy.to_string()),
            acted: Some(acted),
        }));
    }

    /// Why its own record: #2836.
    #[allow(clippy::too_many_arguments)]
    pub fn append_gate_abort(
        &mut self,
        seq: u32,
        observation: u32,
        slice_chars: usize,
        generated_chars: usize,
        interval_tokens: u32,
        // Always false for a degeneracy abort; `true` is a bug announcing itself: #2836.
        tool_call_in_flight: bool,
        // Why stamped here, and always `true`: #2887.
        policy: &str,
    ) {
        self.write_event(dt::TrajectoryEvent::GateAbort(dt::GateAbort {
            seq: u64::from(seq),
            ts: unix_ms(),
            observation: u64::from(observation),
            slice_chars: slice_chars as u64,
            generated_chars: generated_chars as u64,
            interval_tokens: u64::from(interval_tokens),
            tool_call_in_flight,
            policy: Some(policy.to_string()),
            acted: true,
        }));
    }

    /// One event per turn and reason bucket: #2169. `sample_name_prefix` arrives sanitized: #2178.
    pub fn append_malformed_tool_names(
        &mut self,
        seq: u32,
        count: u32,
        model: &str,
        sample_name_prefix: &str,
        reason: dt::MalformedReason,
    ) {
        self.write_event(dt::TrajectoryEvent::MalformedToolNames(dt::MalformedToolNames {
            seq: u64::from(seq),
            ts: unix_ms(),
            count: u64::from(count),
            model: model.to_string(),
            sample_name_prefix: sample_name_prefix.to_string(),
            reason,
        }));
    }

    /// Why: #461.
    pub fn append_reasoning_loop_suspected(
        &mut self,
        seq: u32,
        count: usize,
        window_size: usize,
    ) {
        self.write_event(dt::TrajectoryEvent::ReasoningLoopSuspected(dt::ReasoningLoopSuspected {
            seq: u64::from(seq),
            ts: unix_ms(),
            count: count as u64,
            window_size: window_size as u64,
        }));
    }

    /// Why: #2164.
    pub fn append_reasoning_bound_not_applied(&mut self, seq: u32) {
        self.write_event(dt::TrajectoryEvent::ReasoningBoundNotApplied(dt::ReasoningBoundNotApplied {
            seq: u64::from(seq),
            ts: unix_ms(),
        }));
    }

    /// Records that the feedback message was delivered, beside the signal's own event: #454.
    pub fn append_feedback_injected(
        &mut self,
        seq: u32,
        message_count: usize,
        signal_kinds: &[&str],
    ) {
        self.write_event(dt::TrajectoryEvent::FeedbackInjected(dt::FeedbackInjected {
            seq: u64::from(seq),
            ts: unix_ms(),
            message_count: message_count as u64,
            signal_kinds: signal_kinds.iter().map(|k| k.to_string()).collect(),
        }));
    }

    /// Why: #854.
    pub fn append_stale_context_tokens(
        &mut self,
        seq: u32,
        frozen_value: u32,
        frozen_turns: u32,
        estimate: u32,
        message_count: usize,
    ) {
        self.write_event(dt::TrajectoryEvent::StaleContextTokens(dt::StaleContextTokens {
            seq: u64::from(seq),
            ts: unix_ms(),
            frozen_value: u64::from(frozen_value),
            frozen_turns: u64::from(frozen_turns),
            estimate: u64::from(estimate),
            message_count: message_count as u64,
        }));
    }

    /// Why: #406. Why `xml_openers_skipped_as_fenced`, and what a non-zero count means: #2230.
    pub fn append_tool_call_promoted(
        &mut self,
        seq: u32,
        source: &str,
        format: &str,
        promoted_call_count: usize,
        xml_openers_skipped_as_fenced: usize,
    ) {
        self.write_event(dt::TrajectoryEvent::ToolCallPromoted(dt::ToolCallPromoted {
            seq: u64::from(seq),
            ts: unix_ms(),
            source: source.to_string(),
            format: format.to_string(),
            promoted_call_count: promoted_call_count as u64,
            xml_openers_skipped_as_fenced: xml_openers_skipped_as_fenced as u64,
        }));
    }

    /// Why: #2230.
    pub fn append_tool_call_promotion_suppressed(
        &mut self,
        seq: u32,
        xml_openers_skipped_as_fenced: usize,
    ) {
        self.write_event(dt::TrajectoryEvent::PromotionSuppressed(dt::PromotionSuppressed {
            seq: u64::from(seq),
            ts: unix_ms(),
            xml_openers_skipped_as_fenced: xml_openers_skipped_as_fenced as u64,
        }));
    }

    /// Why the result is stored in full: #2007.
    // Why `too_many_arguments`: #2272.
    #[allow(clippy::too_many_arguments)]
    pub fn append_tool_completed(
        &mut self,
        seq: u32,
        tool_seq: u32,
        tool_name: &str,
        args: &str,
        result: &str,
        outcome: &crate::failure_rate::ToolOutcome,
        emitted: Option<&serde_json::Value>,
        emit_seq: Option<usize>,
    ) {
        let args_chars = args.chars().count();
        // The true length, from the result itself: #2007.
        let result_chars = result.chars().count();
        self.write_event(dt::TrajectoryEvent::ToolCompleted(dt::ToolCompleted {
            seq: u64::from(seq),
            ts: unix_ms(),
            tool_seq: u64::from(tool_seq),
            tool_name: tool_name.to_string(),
            args: cap_chars(args, MAX_TOOL_ARGS_CHARS),
            args_chars: args_chars as u64,
            // Why: #2272. Key order: #3112.
            emitted: emitted.cloned().map(crate::key_order::sorted),
            emit_seq: emit_seq.map(|n| n as u64),
            result_chars: result_chars as u64,
            result: result.to_string(),
            // Why: #2008.
            outcome: Some(outcome.kind()),
            exit_code: match outcome {
                crate::failure_rate::ToolOutcome::Reported { exit_code } => Some(i64::from(*exit_code)),
                crate::failure_rate::ToolOutcome::Ok | crate::failure_rate::ToolOutcome::Failed { .. } => None,
            },
            failure_reason: match outcome {
                crate::failure_rate::ToolOutcome::Failed { reason } => Some(reason.clone()),
                crate::failure_rate::ToolOutcome::Ok | crate::failure_rate::ToolOutcome::Reported { .. } => None,
            },
            ok: outcome.tool_worked(),
        }));
    }

    /// `used` is the endpoint's exact prompt tokens, `max` the configured window: #557.
    pub fn append_context_window(&mut self, seq: u32, used: u32, max: Option<u32>) {
        self.write_event(dt::TrajectoryEvent::Context(dt::Context {
            seq: u64::from(seq),
            ts: unix_ms(),
            used: u64::from(used),
            max: max.map(u64::from),
        }));
    }

    /// `tokens_after` is a chars/4 estimate; the exact count is the next `dispatch.context`: #557.
    pub fn append_compaction(
        &mut self,
        generation: u32,
        before_message_count: usize,
        after_message_count: usize,
        installed: InstalledSummary,
        tokens_before: u32,
        tokens_after: u32,
    ) {
        let InstalledSummary { summary_chars, lexically_repaired } = installed;
        self.write_event(dt::TrajectoryEvent::Compaction(dt::Compaction {
            generation: u64::from(generation),
            ts: unix_ms(),
            before_messages: before_message_count as u64,
            after_messages: after_message_count as u64,
            summary_chars: summary_chars as u64,
            tokens_before: Some(u64::from(tokens_before)),
            tokens_after: Some(u64::from(tokens_after)),
            lexically_repaired,
        }));
    }

    /// Why its own event, not a zero-delta `compaction`: #2792.
    pub fn append_compaction_skipped(
        &mut self,
        turn: u32,
        attempted_generation: u32,
        message_count: usize,
        reason: &str,
    ) {
        self.write_event(dt::TrajectoryEvent::CompactionSkipped(dt::CompactionSkipped {
            turn: u64::from(turn),
            attempted_generation: u64::from(attempted_generation),
            ts: unix_ms(),
            messages: message_count as u64,
            reason: reason.to_string(),
        }));
    }

    /// Once per episode, not per turn: #2793.
    pub fn append_compaction_unproductive(
        &mut self,
        turn: u32,
        consecutive: u32,
        tokens_after: u32,
        trigger_tokens: u32,
    ) {
        self.write_event(dt::TrajectoryEvent::CompactionUnproductive(dt::CompactionUnproductive {
            turn: u64::from(turn),
            ts: unix_ms(),
            consecutive: u64::from(consecutive),
            tokens_after: u64::from(tokens_after),
            trigger_tokens: u64::from(trigger_tokens),
        }));
    }

    /// Recorded even when nothing could be trimmed: #2792.
    pub fn append_pre_send_bound(
        &mut self,
        turn: u32,
        tokens_before: u32,
        tokens_after: u32,
        window: u32,
        trimmed: usize,
    ) {
        self.write_event(dt::TrajectoryEvent::PreSendBound(dt::PreSendBound {
            turn: u64::from(turn),
            ts: unix_ms(),
            tokens_before: u64::from(tokens_before),
            tokens_after: u64::from(tokens_after),
            declared_window: u64::from(window),
            results_trimmed: trimmed as u64,
            fits: tokens_after <= window,
        }));
    }

    /// The post-clamp turn delay: #2094.
    pub fn append_dispatch_complete(
        &mut self,
        result: &str,
        wall_ms: u128,
        turn_delay_effective_ms: Option<u64>,
    ) {
        // The interrupt path may have written it first: #3014.
        if self.terminal_written.swap(true, Ordering::SeqCst) {
            return;
        }
        self.write_event(dt::TrajectoryEvent::DispatchComplete(dt::DispatchComplete {
            ts: unix_ms(),
            result: result.to_string(),
            wall_ms: u64::try_from(wall_ms).unwrap_or(u64::MAX),
            turn_delay_effective_ms,
        }));
    }

    /// Why the char counts: #361.
    pub fn append_model_streaming_start(
        &mut self,
        seq: u32,
        system_chars: usize,
        prompt_chars: usize,
    ) {
        self.write_event(dt::TrajectoryEvent::StreamingStart(dt::StreamingStart {
            seq: u64::from(seq),
            ts: unix_ms(),
            system_chars: system_chars as u64,
            prompt_chars: prompt_chars as u64,
        }));
    }

    /// Stats only, never chunk content: #205.
    #[allow(clippy::too_many_arguments)]
    pub fn append_model_partial(
        &mut self,
        seq: u32,
        partial_index: u32,
        delta_chars: usize,
        cumulative_chars: usize,
        tool_calls_present: bool,
        // Includes separate-field reasoning, unlike `cumulative_chars`: #2877.
        generated_chars: usize,
        // Absent, not null, while no call is named: #2889.
        writing_tool: Option<&str>,
    ) {
        self.write_event(dt::TrajectoryEvent::Partial(dt::Partial {
            seq: u64::from(seq),
            ts: unix_ms(),
            partial_index: u64::from(partial_index),
            delta_chars: delta_chars as u64,
            cumulative_chars: cumulative_chars as u64,
            tool_calls_present,
            generated_chars: Some(generated_chars as u64),
            phase: writing_tool.map(|_| dt::StreamPhase::WritingToolCall),
            tool_name: writing_tool.map(str::to_string),
        }));
    }

    /// Why, and why its own type rather than a `model.partial`: #2889.
    pub fn append_tool_call_writing(
        &mut self,
        seq: u32,
        partial_index: u32,
        cumulative_chars: usize,
        generated_chars: usize,
        tool_name: &str,
    ) {
        self.write_event(dt::TrajectoryEvent::ToolCallWriting(dt::ToolCallWriting {
            seq: u64::from(seq),
            ts: unix_ms(),
            partial_index: u64::from(partial_index),
            cumulative_chars: cumulative_chars as u64,
            generated_chars: Some(generated_chars as u64),
            phase: dt::StreamPhase::WritingToolCall,
            tool_name: tool_name.to_string(),
        }));
    }

    /// Why: #3210.
    pub fn append_prompt_progress(&mut self, seq: u32, processed: u64, total: u64) {
        self.write_event(dt::TrajectoryEvent::PromptProgress(dt::PromptProgress {
            seq: u64::from(seq),
            ts: unix_ms(),
            processed,
            total,
        }));
    }

    pub fn append_model_streaming_end(
        &mut self,
        seq: u32,
        partial_count: u32,
        total_content_chars: usize,
        tool_calls_count: usize,
        observations: u32,
        chars_per_token: Option<f32>,
    ) {
        // Why `observations` rides this record, not its own: #2836.
        self.write_event(dt::TrajectoryEvent::StreamingEnd(dt::StreamingEnd {
            seq: u64::from(seq),
            ts: unix_ms(),
            partial_count: u64::from(partial_count),
            total_content_chars: total_content_chars as u64,
            tool_calls_count: tool_calls_count as u64,
            observations: Some(u64::from(observations)),
            chars_per_token: chars_per_token.map(f64::from),
        }));
    }

    pub fn elapsed_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    fn write_event(&mut self, event: dt::TrajectoryEvent) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        let mut line = serde_json::to_string(&event).unwrap_or_default();
        line.push('\n');
        if let Err(e) = file.write_all(line.as_bytes()) {
            eprintln!("darkmux-runtime: trajectory write failed: {e}");
        }
    }
}

fn try_open(dir: &Path, path: &Path) -> std::io::Result<File> {
    fs::create_dir_all(dir)?;
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
}

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn bound_value(bound: crate::bounds::BoundRef) -> serde_json::Value {
    // (#3112) A struct turned into a `Value`: the standalone build's key order.
    crate::key_order::sorted(serde_json::to_value(bound).unwrap_or_default())
}

fn stall_recovered(
    seq: u32,
    completion_tokens: Option<u32>,
    recoveries_used: u32,
    recoveries_budget: u32,
    bound: crate::bounds::BoundRef,
) -> dt::StallRecovered {
    dt::StallRecovered {
        seq: u64::from(seq),
        ts: unix_ms(),
        completion_tokens: completion_tokens.map(u64::from),
        recoveries_used: u64::from(recoveries_used),
        recoveries_budget: u64::from(recoveries_budget),
        bound: Some(bound_value(bound)),
    }
}

/// Through the one fold every reader uses, so a loop test asserts what the host reports.
#[cfg(test)]
pub(crate) fn recorded(base_dir: &Path) -> dt::TrajectoryFold {
    dt::TrajectoryFold::from_path(&dt::trajectory_path(base_dir))
}

#[cfg(test)]
mod tests {
    /// Output lands under the out-dir the run was told: #3112.
    #[test]
    #[serial_test::serial(runtime_out_dir_env)]
    fn the_runtime_dir_follows_the_out_dir_override() {
        std::env::set_var(super::OUT_DIR_ENV, "/Users/op/out");
        let moved = super::runtime_dir();
        std::env::remove_var(super::OUT_DIR_ENV);
        assert!(moved.starts_with("/Users/op/out"), "{moved:?}");
        assert!(super::runtime_dir().starts_with(super::RUNTIME_OUT_BASE));
    }
    use super::*;
    use crate::failure_rate::ToolOutcome;
    use darkmux_trajectory::{TRAJECTORY_FILE, TRAJECTORY_SUBDIR};

    fn events(body: &str) -> impl Iterator<Item = &str> {
        body.lines().filter(|l| !l.contains("\"trajectory.header\""))
    }

    /// The data-shape version comes once, first: #3035.
    #[test]
    fn open_writes_the_schema_version_header_first() {
        let ws = tempfile::Builder::new().prefix("traj-test-header").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_dispatch_start("m", 1, 1, &[], None);
        drop(t);
        let body = fs::read_to_string(dt::trajectory_path(ws.path())).unwrap();
        let first: serde_json::Value = serde_json::from_str(body.lines().next().unwrap()).unwrap();
        assert_eq!(first["type"], "trajectory.header");
        assert_eq!(first["schema_version"], dt::TRAJECTORY_SCHEMA_VERSION);
        assert_eq!(body.matches("trajectory.header").count(), 1);
        let fold = recorded(ws.path());
        assert_eq!(fold.schema_version.as_deref(), Some(dt::TRAJECTORY_SCHEMA_VERSION));
        assert_eq!(fold.events, 1, "the header is not an execution event");
    }

    #[test]
    fn open_creates_dot_dir_and_file() {
        let ws = tempfile::Builder::new().prefix("traj-test").tempdir().unwrap();
        let _t = Trajectory::open(ws.path());
        let traj_file = ws
            .path()
            .join(TRAJECTORY_SUBDIR)
            .join(TRAJECTORY_FILE);
        assert!(traj_file.exists(), "trajectory file should be created");
    }

    // Why: #2268.
    #[test]
    fn dispatch_start_records_the_advertised_tools() {
        let ws = tempfile::Builder::new().prefix("traj-test-tools").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_dispatch_start("m", 1, 1, &["search", "read", "bash", "create_finding"], None);
        drop(t);
        let traj_file = ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE);
        let body = fs::read_to_string(&traj_file).unwrap();
        let first: serde_json::Value = serde_json::from_str(events(&body).next().unwrap()).unwrap();
        assert_eq!(first["type"], "dispatch.start");
        assert_eq!(first["tools"], serde_json::json!(["search", "read", "bash", "create_finding"]));
    }

    #[test]
    fn append_events_writes_jsonl() {
        let ws = tempfile::Builder::new().prefix("traj-test-2").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_dispatch_start("test-model", 100, 50, &["read", "search"], None);
        t.append_model_completed(1, "stop", CallTokens::default(), None, None, Answered::default());
        drop(t);

        let traj_file = ws
            .path()
            .join(TRAJECTORY_SUBDIR)
            .join(TRAJECTORY_FILE);
        let body = fs::read_to_string(&traj_file).unwrap();
        let lines: Vec<&str> = events(&body).collect();
        assert_eq!(lines.len(), 2);
        for line in &lines {
            let parsed: serde_json::Value =
                serde_json::from_str(line).expect("each line is valid JSON");
            assert!(parsed["type"].is_string());
            assert!(parsed["ts"].is_number());
        }
    }

    /// Only the `path` argument, within the bound: #2963.
    #[test]
    fn model_completed_tool_calls_carry_the_path_argument_only() {
        use crate::lmstudio::FunctionCall;
        let call = |id: &str, name: &str, args: &str| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall { name: name.into(), arguments: args.into() },
            extra_content: None,
        };
        let long = format!("src/{}.rs", "d/".repeat(MAX_TOOL_PATH_BYTES));
        let calls = vec![
            call("c1", "read", r#"{"path":"/workspace/src/a.rs","offset":1,"limit":20}"#),
            call("c2", "bash", r#"{"command":"cat /workspace/src/a.rs","path":"src/a.rs"}"#),
            call("c3", "write", r#"{"path":"src/b.rs","content":"SECRET-CONTENT"}"#),
            call("c4", "edit", r#"{"path":"src/c.rs","edits":[{"old_string":"x""#),
            call("c5", "search", r#"{"pattern":"p","path":"src"}"#),
            call("c6", "write", r#"{"path":"","content":"x"}"#),
            call("c7", "edit", r#"{"path":7,"edits":[]}"#),
            call("c8", "read", &serde_json::json!({ "path": long, "offset": 1, "limit": 1 }).to_string()),
            call("c9", "not_a_tool", r#"{"path":"src/z.rs"}"#),
        ];
        let ws = tempfile::Builder::new().prefix("traj-paths").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_model_completed(1, "tool_calls", CallTokens::default(), Some(&calls), None, Answered::default());
        drop(t);

        let body = fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        assert!(!body.contains("SECRET-CONTENT"), "no argument but the path is recorded: {body}");
        let ev: serde_json::Value = serde_json::from_str(events(&body).next().unwrap()).unwrap();
        let names: Vec<&str> = ev["tool_calls"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["read", "bash", "write", "edit", "search", "write", "edit", "read", "not_a_tool"]);
        let paths: Vec<Option<&str>> = ev["tool_calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.get("path").map(|p| p.as_str().expect("a path is a string")))
            .collect();
        assert_eq!(
            paths,
            vec![Some("/workspace/src/a.rs"), None, Some("src/b.rs"), None, Some("src"), None, None, None, None],
            "read/write/edit/search name their path; bash, unparsable args, an empty or \
             non-string path, an over-bound path, and an unknown tool name none"
        );
    }

    /// Why `calls_planned`: #2963.
    #[test]
    fn model_completed_says_its_calls_were_planned() {
        use crate::lmstudio::FunctionCall;
        let calls = vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "read".into(), arguments: r#"{"path":"a"}"#.into() },
            extra_content: None,
        }];
        let ws = tempfile::Builder::new().prefix("traj-planned").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_model_completed(1, "tool_calls", CallTokens::default(), Some(&calls), Some(&[false]), Answered::default());
        t.append_model_completed(2, "tool_calls", CallTokens::default(), Some(&calls), None, Answered::default());
        drop(t);
        let body = fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let lines: Vec<serde_json::Value> = events(&body).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[0]["calls_planned"], true, "planned: {}", lines[0]);
        assert_eq!(lines[0]["tool_calls"][0]["runs"], false);
        assert!(lines[1].get("calls_planned").is_none(), "no plan, no marker: {}", lines[1]);
    }

    /// The only producer of the reasoning/cached keys the host reads back: #1444.
    #[test]
    fn model_completed_usage_carries_reasoning_and_cached_tokens() {
        let ws = tempfile::Builder::new().prefix("traj-reasoning").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        let usage = UsageCounts {
            prompt: Some(100),
            completion: Some(600),
            total: Some(700),
            reasoning: Some(500),
            cached: Some(20),
            cache_write: Some(8),
        };
        t.append_model_completed(1, "stop", CallTokens { reported: Some(&usage), estimate: None }, None, None, Answered::default());

        // No details object: both keys `null`, never a fabricated 0.
        let bare = UsageCounts { prompt: Some(10), completion: Some(2), total: Some(12), ..Default::default() };
        t.append_model_completed(2, "stop", CallTokens { reported: Some(&bare), estimate: None }, None, None, Answered::default());
        drop(t);

        let body =
            fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let lines: Vec<&str> = events(&body).collect();
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["type"], "model.completed");
        assert_eq!(
            first["usage"]["reasoning_tokens"], 500,
            "the reported reasoning tokens must reach the trajectory — this is the only producer"
        );
        assert_eq!(first["usage"]["cached_tokens"], 20);
        assert_eq!(first["usage"]["cache_write_tokens"], 8, "#3168: cache writes reach the trajectory as their own count");

        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert!(
            second["usage"]["reasoning_tokens"].is_null(),
            "a provider that named no details object must serialize null, never 0"
        );
        assert!(second["usage"]["cached_tokens"].is_null());
        assert!(second["usage"].get("cache_write_tokens").is_none(), "an unreported write is omitted, so non-caching events read as before");
        assert_eq!(first["usage"]["total_tokens"], 700);
    }

    #[test]
    fn append_rest_writes_runtime_rest_event_with_ms() {
        // Why: #2094.
        let ws = tempfile::Builder::new().prefix("traj-rest").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_rest(1, 500);
        t.append_rest(2, 500);
        drop(t);

        let traj_file = ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE);
        let body = fs::read_to_string(&traj_file).unwrap();
        let lines: Vec<&str> = events(&body).collect();
        assert_eq!(lines.len(), 2, "one runtime.rest event per rest");
        for line in &lines {
            let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(parsed["type"], "runtime.rest");
            assert_eq!(parsed["ms"], 500);
            // Why: #2165.
            assert_eq!(parsed["reason"], "turn_delay");
        }
    }

    /// Why: #2165.
    #[test]
    fn append_paced_rest_forwards_reason_and_state() {
        let ws = tempfile::Builder::new().prefix("traj-paced-rest").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_paced_rest(1, 2000, "thermal", Some("critical"));
        t.append_paced_rest(2, 2000, "paused", None);
        drop(t);

        let traj_file = ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE);
        let body = fs::read_to_string(&traj_file).unwrap();
        let lines: Vec<serde_json::Value> =
            events(&body).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["reason"], "thermal");
        assert_eq!(lines[0]["state"], "critical");
        assert_eq!(lines[1]["reason"], "paused");
        assert_eq!(lines[1]["state"], serde_json::Value::Null, "no state -> JSON null, not an absent key");
    }

    #[test]
    fn tool_completed_persists_the_result_not_just_its_length() {
        // Why: #2007.
        let ws = tempfile::Builder::new().prefix("traj-test-result").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        let failure = "exit: 1\n--- stdout ---\nTests: 2 failed, 86 passed\n--- stderr ---\n";
        t.append_tool_completed(1, 0, "bash", "{\"command\":\"npm test\"}", failure, &ToolOutcome::Reported { exit_code: 1 }, None, None);
        drop(t);

        let body = fs::read_to_string(
            ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE),
        )
        .unwrap();
        let line: serde_json::Value = serde_json::from_str(events(&body).next().unwrap()).unwrap();

        assert_eq!(
            line["result"], serde_json::json!(failure),
            "the result text must be persisted verbatim, not summarized"
        );
        assert_eq!(
            line["result_chars"],
            serde_json::json!(failure.chars().count()),
            "result_chars stays the TRUE length, so a future cap is visible rather than silent"
        );
        assert!(
            line["result"].as_str().unwrap().contains("2 failed"),
            "the diagnosis has to survive: {}", line["result"]
        );
    }

    #[test]
    fn tool_completed_carries_the_emission_whole_while_args_stays_a_preview() {
        // Why: #2272.
        let ws = tempfile::Builder::new().prefix("traj-test-finding").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        let why = "w".repeat(2_000);
        let raw_args = serde_json::json!({
            "file": "/workspace/x/src/a.ts", "line": 82, "pattern": "unnamed-predicate",
            "evidence": "  enabled: !a && b !== null && c,", "why": why,
        })
        .to_string();
        let emitted: serde_json::Value = serde_json::from_str(&raw_args).unwrap();
        t.append_tool_completed(
            2, 0, "create_finding", &raw_args,
            "Recorded. 1 finding(s) so far, 39 remaining in this run's budget.",
            &ToolOutcome::Ok, Some(&emitted), Some(1),
        );
        t.append_tool_completed(
            2, 1, "read", "{\"path\":\"/workspace/x/src/a.ts\"}", "line one\n",
            &ToolOutcome::Ok, None, None,
        );
        drop(t);

        let body = fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let mut lines = events(&body).map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap());
        let reported = lines.next().unwrap();
        let read = lines.next().unwrap();

        assert_eq!(reported["emitted"], emitted, "the emission rides the event whole, verbatim");
        assert_eq!(reported["emitted"]["why"].as_str().unwrap().len(), 2_000);
        assert_eq!(reported["emit_seq"], serde_json::json!(1));
        assert!(
            reported["args"].as_str().unwrap().chars().count() <= MAX_TOOL_ARGS_CHARS + 1,
            "args stays the capped preview it always was"
        );
        assert_eq!(reported["args_chars"], serde_json::json!(raw_args.chars().count()));
        let read = read.as_object().unwrap();
        assert!(
            read.contains_key("emitted") && read["emitted"].is_null()
                && read.contains_key("emit_seq") && read["emit_seq"].is_null(),
            "every other tool emits nothing — as an EXPLICIT null, key present: the host \
             reads a missing key as \"this runtime predates the field\": {read:?}"
        );
    }

    #[test]
    fn tool_completed_emits_ok_discriminator() {
        // Why: #469.
        let ws = tempfile::Builder::new().prefix("traj-test-ok").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_tool_completed(1, 0, "bash", "{\"command\":\"ls\"}", "a.txt\nb.txt\n", &ToolOutcome::Ok, None, None);
        t.append_tool_completed(2, 1, "bash", "{\"command\":\"cat x\"}", "exit: 1\n--- stderr ---\nno such file\n", &ToolOutcome::Failed { reason: "no such file".into() }, None, None);
        drop(t);

        let body = fs::read_to_string(
            ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE),
        )
        .unwrap();
        let lines: Vec<serde_json::Value> = events(&body)
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], "tool.completed");
        assert_eq!(lines[0]["ok"], serde_json::json!(true));
        assert_eq!(lines[1]["ok"], serde_json::json!(false));
        assert_eq!(lines[0]["args"], "{\"command\":\"ls\"}");
        assert_eq!(lines[0]["args_chars"], 16);
    }

    #[test]
    fn tool_completed_caps_oversized_args() {
        let ws = tempfile::Builder::new().prefix("traj-test-cap").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        let big = "x".repeat(MAX_TOOL_ARGS_CHARS + 200);
        t.append_tool_completed(1, 0, "write", &big, "", &ToolOutcome::Ok, None, None);
        drop(t);
        let body = fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let line: serde_json::Value = serde_json::from_str(events(&body).next().unwrap()).unwrap();
        let recorded = line["args"].as_str().unwrap();
        assert_eq!(recorded.chars().count(), MAX_TOOL_ARGS_CHARS + 1); // cap + '…'
        assert!(recorded.ends_with('…'));
        assert_eq!(line["args_chars"], (MAX_TOOL_ARGS_CHARS + 200) as u64);
    }

    #[test]
    fn append_context_window_writes_used_and_max() {
        // Why: #557.
        let ws = tempfile::Builder::new().prefix("traj-test-ctx").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_context_window(3, 42000, Some(101000));
        drop(t);

        let body = fs::read_to_string(
            ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE),
        )
        .unwrap();
        let line: serde_json::Value =
            serde_json::from_str(events(&body).next().unwrap()).unwrap();
        assert_eq!(line["type"], "dispatch.context");
        assert_eq!(line["seq"], 3);
        assert_eq!(line["used"], 42000);
        assert_eq!(line["max"], 101000);
        assert!(line["ts"].is_number());
    }

    #[test]
    fn append_context_window_renders_none_max_as_json_null() {
        // Why: #557.
        let ws = tempfile::Builder::new().prefix("traj-test-ctx-null").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_context_window(1, 5000, None);
        drop(t);

        let body = fs::read_to_string(
            ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE),
        )
        .unwrap();
        let line: serde_json::Value =
            serde_json::from_str(events(&body).next().unwrap()).unwrap();
        assert_eq!(line["used"], 5000);
        assert!(line["max"].is_null(), "None max must serialize as JSON null");
    }

    /// Why: #2094.
    #[test]
    fn dispatch_complete_carries_the_effective_turn_delay() {
        let ws = tempfile::Builder::new().prefix("traj-tdem").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_dispatch_complete("stop", 3000, Some(500));
        t.append_dispatch_complete("error", 10, None);
        drop(t);
        let body = fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let lines: Vec<serde_json::Value> = events(&body).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 1, "{body}");
        assert_eq!(lines[0]["type"], "dispatch.complete");
        assert_eq!(lines[0]["turn_delay_effective_ms"], 500);
        assert_eq!(lines[0]["wall_ms"], 3000);
        let ws2 = tempfile::Builder::new().prefix("traj-tdem2").tempdir().unwrap();
        let mut errored = Trajectory::open(ws2.path());
        errored.append_dispatch_complete("error", 10, None);
        drop(errored);
        let body = fs::read_to_string(ws2.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let line: serde_json::Value = serde_json::from_str(events(&body).next().unwrap()).unwrap();
        assert!(line["turn_delay_effective_ms"].is_null(), "{line}");
    }

    #[test]
    fn open_no_op_when_dir_unwritable() {
        // Assumes tests do not run as root.
        let bad = Path::new("/proc/cannot-create-this/please");
        let mut t = Trajectory::open(bad);
        t.append_dispatch_start("model", 0, 0, &[], None);
        t.append_dispatch_complete("stop", 0, None);
    }

    /// Why: #2902.
    #[test]
    fn model_completed_carries_the_reported_model_only_when_known() {
        let ws = tempfile::Builder::new().prefix("traj-reported").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_model_completed(1, "stop", CallTokens::default(), None, None, Answered { model: Some("served-a"), fault: None });
        t.append_model_completed(2, "stop", CallTokens::default(), None, None, Answered::default());
        drop(t);
        let body =
            fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let lines: Vec<serde_json::Value> =
            events(&body).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[0]["reported_model"], "served-a");
        assert!(lines[1].get("reported_model").is_none(), "{}", lines[1]);
    }

    /// Why: #2915.
    #[test]
    fn compaction_start_event_names_generation_and_model() {
        let ws = tempfile::Builder::new().prefix("traj-compaction-start").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_compaction_start(4, Some("darkmux:compactor-4b"));
        t.append_compaction_start(5, None);
        drop(t);
        let body =
            fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let lines: Vec<serde_json::Value> =
            events(&body).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], "compaction.start");
        assert_eq!(lines[0]["generation"], 4);
        assert_eq!(lines[0]["requested_model"], "darkmux:compactor-4b");
        assert!(lines[0]["ts"].is_number());
        assert!(lines[1].get("requested_model").is_none(), "absent, never null: {}", lines[1]);
    }

    /// Why its own type: #2902.
    #[test]
    fn compaction_call_event_records_one_compactor_call() {
        let ws = tempfile::Builder::new().prefix("traj-compaction-call").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        let usage = UsageCounts { prompt: Some(500), completion: Some(80), total: Some(580), ..Default::default() };
        t.append_compaction_call(&crate::compaction::CompactorCall {
            generation: 3,
            requested_model: "darkmux:compactor-4b".into(),
            reported_model: Some("compactor-4b".into()),
            usage: Some(usage),
        });
        t.append_compaction_call(&crate::compaction::CompactorCall {
            generation: 3,
            requested_model: "darkmux:compactor-4b".into(),
            reported_model: None,
            usage: None,
        });
        drop(t);
        let body =
            fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let lines: Vec<serde_json::Value> =
            events(&body).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        let e = &lines[0];
        assert_eq!(e["type"], "compaction.call");
        assert_eq!(e["generation"], 3);
        assert_eq!(e["requested_model"], "darkmux:compactor-4b");
        assert_eq!(e["reported_model"], "compactor-4b");
        assert_eq!(e["usage"]["prompt_tokens"], 500);
        assert_eq!(e["usage"]["total_tokens"], 580);
        assert!(e["usage"]["reasoning_tokens"].is_null(), "never a fabricated 0: {e}");
        assert!(e["ts"].is_number());
        let bare = &lines[1];
        assert!(bare["usage"].is_null(), "no usage block is recorded as null: {bare}");
        assert!(bare.get("reported_model").is_none(), "{bare}");
    }
}
