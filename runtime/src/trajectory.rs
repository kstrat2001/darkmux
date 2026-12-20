//! Trajectory recording.
//!
//! Writes a line-per-event JSONL trace to
//! `<RUNTIME_OUT_BASE>/.darkmux-runtime/trajectory.jsonl` (i.e.
//! `/darkmux-out/.darkmux-runtime/`, the out-dir, SEPARATE from the agent's
//! `/workspace`) as events happen. It is the execution's only record of its
//! turns, rests and per-call usage: the host tails it live and the lab reads
//! it after the container is gone, both through `darkmux_trajectory`'s one
//! fold. Every event is a [`darkmux_trajectory::TrajectoryEvent`], the one
//! definition the writer here and those readers share.
//!
//! Failure mode: if the trajectory directory can't be created or the
//! file can't be opened, the recorder degrades to a silent no-op so
//! the dispatch itself isn't blocked by an instrumentation problem.
//! Operator-visible stderr line announces success/failure.

use darkmux_trajectory as dt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::lmstudio::ToolCall;
use darkmux_trajectory::UsageCounts;

/// What one model call's tokens are known as: the endpoint's own count, and
/// the runtime's estimate for a call it cut (which never receives a count).
/// The two are never merged: an estimate is not a reported figure.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallTokens<'a> {
    pub reported: Option<&'a UsageCounts>,
    pub estimate: Option<u64>,
}

/// Container mount point for darkmux's OWN bookkeeping — SEPARATE from
/// /workspace so the runtime never writes its logs into the tree it's
/// operating on. dispatch_internal mounts a host tempdir here. An
/// unmounted manual `docker run` writes to the container-ephemeral path
/// (lost on --rm) but /workspace stays clean either way.
/// MUST match the mount point in darkmux-crew's dispatch_internal.rs.
pub const RUNTIME_OUT_BASE: &str = "/darkmux-out";

/// (#316) Env override of [`RUNTIME_OUT_BASE`]: set by a test driving the
/// real binary on a host that cannot create `/darkmux-out`, and (#3112 step
/// 2) by the host when its sandbox sees the out-dir at its own host path.
pub const OUT_DIR_ENV: &str = "DARKMUX_RUNTIME_OUT_DIR";

/// The out-dir this run writes its bookkeeping to: [`OUT_DIR_ENV`] when set
/// and non-empty, otherwise [`RUNTIME_OUT_BASE`].
pub fn out_base() -> std::path::PathBuf {
    match std::env::var_os(OUT_DIR_ENV) {
        Some(dir) if !dir.is_empty() => dir.into(),
        _ => RUNTIME_OUT_BASE.into(),
    }
}

/// Cap on the recorded tool-argument string. A search pattern, file path, or
/// shell command is far under this; only a `write`/`edit` file-content arg
/// exceeds it, and a truncated head is enough to recall what was attempted.
const MAX_TOOL_ARGS_CHARS: usize = 512;

/// (#2963) Bound on a `tool_calls[]` entry's `path`, in bytes: the host's
/// `MAX_TRAJ_FIELD_BYTES` for a short flow field. A longer path is left out
/// rather than clipped, since a clipped path names a different file.
const MAX_TOOL_PATH_BYTES: usize = 4 * 1024;

/// (#2963) The `path` argument of one tool call, for a tool that takes one
/// (`Tool::takes_path`). `None` for any other tool or an unknown name, when
/// the arguments are not a JSON object, when `path` is missing, empty, or
/// not a string, and when it is longer than `MAX_TOOL_PATH_BYTES`. Reads
/// that one key; no other argument leaves this function.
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

/// Truncate to at most `max` chars on a char boundary, appending an ellipsis
/// marker when truncation happened. Never splits a multi-byte char.
fn cap_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// The runtime's bookkeeping directory: `<RUNTIME_OUT_BASE>/.darkmux-runtime`.
/// Every runtime write site (the trajectory in `lib.rs`, structured
/// compaction output in `loop_runner.rs`, findings and mods in `tools`)
/// consumes this so they can't drift to different paths.
pub fn runtime_dir() -> std::path::PathBuf {
    out_base().join(dt::TRAJECTORY_SUBDIR)
}

/// What a compaction installed: the summary's length, and whether the
/// compactor's reply had to be lexically repaired first (#3074).
#[derive(Debug, Clone, Copy)]
pub struct InstalledSummary {
    pub summary_chars: usize,
    pub lexically_repaired: bool,
}

/// Trajectory recorder. Open at dispatch start; methods append events as
/// they occur.
pub struct Trajectory {
    /// `None` when recording is disabled (open() failed; degraded
    /// silently). All append methods become no-ops in that case.
    file: Option<File>,
    started: Instant,
    /// Set by whichever of the normal exit and the interrupt path writes the
    /// terminal `dispatch.complete` first, so a run never carries two.
    terminal_written: Arc<AtomicBool>,
}

/// A second handle on the trajectory file for the signal path (#3014): it can
/// write the terminal `interrupted` record while the main thread is stopped
/// mid-turn, and it never writes a terminal record the run already has.
pub struct InterruptWriter {
    file: File,
    started: Instant,
    terminal_written: Arc<AtomicBool>,
}

impl InterruptWriter {
    /// Write `dispatch.complete` with `result: "interrupted"`. `false` when
    /// the run had already written its terminal record (nothing is written).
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

/// (#2836) What a checkpoint verdict was, and what it was computed OVER.
///
/// Grouped because the emitter's argument list reached eight positional
/// values and four of them describe one thing.
///
/// `judged_chars` exists because the record could not distinguish a judge
/// that looked and found nothing wrong from a judge that had nothing to look
/// at. Live: a call emitting 32,001 characters of separate-field reasoning
/// produced `tail_ratio: null, verdict: continue` here, while the in-stream
/// gate judging the same turn called it degenerate. Both readings fit that
/// record — either the two slices differ, or one judge is being handed an
/// empty string — and nothing written down could tell them apart.
///
/// A `continue` over a near-empty slice is not evidence of health. It is a
/// vacuous pass, and this is the field that makes the difference visible.
pub struct CheckpointVerdict<'a> {
    pub slice_tokens: Option<u32>,
    pub tail_ratio: Option<f32>,
    pub verdict: dt::Verdict,
    pub judged_chars: usize,
    /// (#2846) Which detection policy this checkpoint ran under. Stamped so
    /// a run is self-describing: an artifact that does not say whether its
    /// gate was armed cannot be compared against one that does.
    pub policy: &'a str,
    /// (#2846) What the detector FOUND, independent of whether it was
    /// allowed to act. Under `conclude` this equals `verdict == Conclude`.
    /// Under `record` (and `warn`) it is the counterfactual the policy exists to
    /// provide. Under `off` nothing was measured, so it is `None`.
    pub would_conclude: Option<bool>,
}

impl Trajectory {
    /// Open a trajectory file at `<base_dir>/.darkmux-runtime/`. In
    /// production `base_dir` is `RUNTIME_OUT_BASE` (`/darkmux-out`, the
    /// out-dir — SEPARATE from the agent's `/workspace`); tests pass a
    /// tempdir. If the directory can't be created (permission, missing
    /// path, etc.) returns a degraded no-op recorder rather than failing.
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
                // (#3035) The file opens with its data-shape version.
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

    /// (#3014) A second handle on the open file for the signal path; `None`
    /// when recording is degraded to a no-op or the descriptor cannot be
    /// duplicated.
    pub fn interrupt_writer(&self) -> Option<InterruptWriter> {
        Some(InterruptWriter {
            file: self.file.as_ref()?.try_clone().ok()?,
            started: self.started,
            terminal_written: Arc::clone(&self.terminal_written),
        })
    }

    /// dispatch.start — first event in the trajectory.
    /// (#2268) `tools` is the ADVERTISED tool-name list — what the model was
    /// actually offered, after the allow-list — not what the host requested.
    pub fn append_dispatch_start(
        &mut self,
        model: &str,
        system_chars: usize,
        prompt_chars: usize,
        tools: &[&str],
    ) {
        self.write_event(dt::TrajectoryEvent::DispatchStart(dt::DispatchStart {
            ts: unix_ms(),
            model: model.to_string(),
            system_chars: system_chars as u64,
            prompt_chars: prompt_chars as u64,
            tools: tools.iter().map(|t| t.to_string()).collect(),
        }));
    }

    /// model.completed — one per chat-completion response. Mirrors
    /// openclaw's `model.completed` event shape (seq + finish_reason +
    /// usage) so trajectories can be diffed cross-runtime.
    pub fn append_model_completed(
        &mut self,
        seq: u32,
        finish_reason: &str,
        tokens: CallTokens<'_>,
        tool_calls: Option<&[ToolCall]>,
        // (#2963) Aligned with `tool_calls`: whether each call will run
        // (`loop_runner::plan_tool_calls`). A call that will not is marked
        // `runs: false`; one that will carries no key. `None`: unknown, no
        // marks (a caller with no plan).
        runs: Option<&[bool]>,
        reported_model: Option<&str>,
    ) {
        let tool_calls = tool_calls.map(|calls| {
            calls
                .iter()
                .enumerate()
                .map(|(i, c)| dt::ToolCallEntry {
                    id: c.id.clone(),
                    name: c.function.name.clone(),
                    arguments_chars: c.function.arguments.len() as u64,
                    // (#2963) The path argument only, never the content.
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
            // (#2902 step 1b) The model the server says answered this turn,
            // so the host's per-turn usage record can carry
            // `reported_model`. Never copied from the request.
            reported_model: reported_model.map(str::to_string),
            // (#2963) The calls carry their `runs` marks: the host lists them.
            calls_planned: runs.is_some(),
            completion_estimate: tokens.estimate,
        }));
    }

    /// (#2915) `compaction.start` — written BEFORE a compaction calls its
    /// compactor, once per attempt. Every other compaction event
    /// (`compaction.call`, `compaction`, `compaction.skipped`) is written
    /// after the calls return, so without this the host had nothing to show
    /// while a compaction ran and the viewer kept reading "processing
    /// prompt". The host maps it to a `utility.start` flow record (job
    /// `compaction`); the compactor calls' usage records mark the end.
    ///
    /// `requested_model` is the compactor model id the host resolved, ABSENT
    /// (never null) when the runtime was given none.
    pub fn append_compaction_start(&mut self, generation: u32, requested_model: Option<&str>) {
        self.write_event(dt::TrajectoryEvent::CompactionStart(dt::CompactionStart {
            generation: u64::from(generation),
            ts: unix_ms(),
            requested_model: requested_model.map(str::to_string),
        }));
    }

    /// (#2902 step 1b) `compaction.call` — one per compactor model call that
    /// got a reply, whether or not the compaction it served was installed.
    ///
    /// Its own event type, NOT a `model.completed`: every consumer of
    /// `model.completed` (the host's turn counter, `dispatch.turn`, the
    /// checkpoint fold) counts PRIMARY turns, and a compactor call is a
    /// sub-execution of a utility role, not a turn of the specialist
    /// (CLAUDE.md contract 8). The host maps each one to a `telemetry.tokens`
    /// record with `call_kind: "compaction"`, attributed to the compactor.
    ///
    /// `requested_model` is the model id sent on the wire, `reported_model`
    /// the reply's own `model` (absent when it had none), and `usage` the
    /// same object shape `model.completed` writes (`null` when the reply
    /// carried no usage block).
    pub fn append_compaction_call(&mut self, call: &crate::compaction::CompactorCall) {
        self.write_event(dt::TrajectoryEvent::CompactionCall(dt::CompactionCall {
            generation: u64::from(call.generation),
            ts: unix_ms(),
            requested_model: call.requested_model.clone(),
            usage: call.usage.as_ref().map(dt::Usage::from),
            reported_model: call.reported_model.clone(),
        }));
    }

    /// model.reasoning — one per turn where the model emitted reasoning
    /// content (parsed from inline `<think>...</think>` blocks in the
    /// assistant message content, OR from a separate `reasoning_content`
    /// field when the model uses that pattern). Schema 1.6 addition for
    /// flow stream richer events (#204).
    ///
    /// Carries the FULL reasoning text — flow viewer renders as a
    /// collapse/expand block per operator-discretion design. Reasoning
    /// can be 5-10× the size of the actual response on hard problems;
    /// expect trajectory.jsonl sizes to grow proportionally when
    /// thinking-mode models are used.
    ///
    /// `format` is one of `"inline-think-tags"` (parsed from content)
    /// or `"separate-field"` (extracted from a `reasoning_content`
    /// field). Lets downstream consumers know how to interpret the
    /// reasoning's relationship to the rest of the assistant message.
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

    /// dispatch.tool.repeated_failure — fires (edge-triggered) when
    /// one tool+args signature's failure counter crosses the threshold
    /// (#419). Sibling to dispatch.cycle.suspected: that catches
    /// repeated SUCCESS patterns; this catches repeated FAILURE
    /// patterns. Observability-only in the MVP — no behavioral
    /// change. Pattern observed empirically Beat 45: agent kept
    /// retrying gcc inside dispatch sandbox where it doesn't exist;
    /// burned ~20 turns before MAX_TURNS bailed.
    pub fn append_tool_repeated_failure(
        &mut self,
        seq: u32,
        tool_name: &str,
        // (#1001) The failing tool's args (so the host can derive the file the
        // cascade is on) + the file's firing-time content hash for staleness.
        // `code_hash` is omitted when the tool has no file target.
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

    /// dispatch.cycle.suspected — fires (edge-triggered) when the
    /// cycle detector observes the same tool_name+canonical_args
    /// hash appearing K times within the recent window of N tool
    /// calls (#418). Observability-only in the MVP — no behavioral
    /// change. The "model keeps reading the same file" pattern that
    /// MAX_TURNS catches LATE; this catches it EARLY for operator
    /// visibility. Hash collisions across compactions: yes, expected
    /// (the same file may legitimately be re-read after compaction
    /// evicts it from history); the warn is informational, not
    /// accusatory.
    /// (#414 PR A) dispatch.intra_turn_stall.recovered — recovery event
    /// when the loop caught a `finish_reason=length` response that had
    /// no content and no tool_calls (the runaway-reasoning shape from
    /// Beat 47 / N=5-post-#439 Run 1) and salvaged the dispatch by
    /// dropping the useless turn, injecting a nudge system message,
    /// and retrying. Records the per-turn completion-token count so
    /// trajectory replay can confirm the stall was per-call-cap-shaped
    /// (count ≈ MAX_TOKENS_PER_CALL) vs context-overflow-shaped (count
    /// well below cap), and the recovery budget consumption so
    /// repeated stalls in one dispatch are visible at a glance.
    /// (#1221) The harness checked in on a turn that hit the checkpoint
    /// interval, and either let it keep thinking or asked it to conclude.
    ///
    /// Its own event type on purpose. A checkpoint continuation is the SAME
    /// logical turn resuming, not a new one — but it IS a new API call, so
    /// without this the only trace was another `model.completed` and the
    /// stream read as N turns for what the operator watched as one unbroken
    /// thought. Twelve continuations of one turn produced twelve "turn"
    /// records and exactly one `model.reasoning`, because after a prefill the
    /// provider returns the continued thinking as ordinary `content` and no
    /// longer tags it as reasoning.
    ///
    /// This record says what the HARNESS did, which is a different fact from
    /// what the model did, and belongs in a different event.
    /// (#2165) `bound` names WHICH bound this checkpoint continuation
    /// judged against + its provenance — a checkpoint only ever fires on
    /// the reasoning check-in interval, so callers pass
    /// `BoundKind::ReasoningCheckpointInterval`.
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
            // `null` rather than a number when the slice was too short to
            // judge: a 0.0 would read as "maximally repetitive".
            tail_ratio: tail_ratio.map(f64::from),
            verdict,
            judged_chars: Some(judged_chars as u64),
            policy: Some(policy.to_string()),
            would_conclude,
            bound: Some(bound_value(bound)),
        }));
    }

    /// (#2165) `bound` names WHICH bound governed the request that stalled
    /// (the reasoning check-in interval or the per-call cap, whichever
    /// region was in force) + its provenance.
    pub fn append_intra_turn_stall_recovered(
        &mut self,
        seq: u32,
        completion_tokens: Option<u32>,
        recoveries_used: u32,
        recoveries_budget: u32,
        bound: crate::bounds::BoundRef,
    ) {
        // The event's analytic purpose is to discriminate per-call-cap
        // stalls (completion_tokens ≈ MAX_TOKENS_PER_CALL) from
        // context-overflow stalls (count well below cap). When the
        // upstream response omits `usage` (rare but possible), the field
        // is null so consumers see "unknown" rather than a misleading 0
        // that reads identical to a real small count.
        self.write_event(dt::TrajectoryEvent::IntraTurnStallRecovered(stall_recovered(
            seq,
            completion_tokens,
            recoveries_used,
            recoveries_budget,
            bound,
        )));
    }

    /// (#2190) dispatch.empty_tool_calls.recovered — sibling of
    /// `append_intra_turn_stall_recovered` above, for the shape that is NOT
    /// runaway reasoning: a turn returned `finish_reason=tool_calls` with an
    /// EMPTY `tool_calls` array. This is a protocol-shaped failure (the
    /// model claimed a tool call and produced none), so it gets its own
    /// event type rather than sharing the runaway-reasoning one — conflating
    /// the two sent a live diagnosis down the wrong path twice (measured:
    /// the dropped turns were 286-648 completion tokens, nowhere near any
    /// configured bound, so "runaway-reasoning turn dropped" was factually
    /// wrong for this shape).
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

    /// (#3839) dispatch.endpoint.tool_call_refused: the endpoint ended
    /// turn `seq`'s stream with an error event refusing the model's tool
    /// call. `message` is the server's own, already capped; the counter is
    /// the malformed-turn one after this turn, and `limit` the bound it
    /// escalates at. `reason` classifies a name the request did not offer as
    /// the runtime classifies a name it refuses itself; `None` for a call the
    /// endpoint could not parse.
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

    /// (#2190) dispatch.escalation.triggered — fires once, at the exact
    /// moment a dispatch terminates via `TerminalReason::EscalationTriggered`,
    /// for ANY escalation reason. Stamps `model` and the prompt-token count
    /// AT THAT MOMENT directly onto the record, so "which model, at what
    /// context, stopped producing calls" is answerable from this one line
    /// instead of joining `telemetry.lms` (model) and `telemetry.context`
    /// (token count) by hand — same shape as #2188's model/locality stamp.
    /// `reason` is the exact same snake_case string `lib.rs` emits as the
    /// JSON envelope's `result` field for this escalation (e.g.
    /// `"escalation_empty_tool_calls"`) — see [`escalation_reason_str`],
    /// the single source of truth both call sites read from, so the
    /// trajectory event and the envelope can never name the same
    /// termination two different ways.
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

    /// (#2094) One event per turn-delay rest the loop took — harness-owned
    /// idle time between inference turns, never a stall. `ms` is the actual
    /// sleep duration AFTER clamping (see `loop_runner.rs`'s clamp logic);
    /// the sum of `ms` over every `runtime.rest` event is the execution's
    /// rest total (`TrajectoryFold::rest_ms`).
    ///
    /// (2026-08-30 fleet-observability finding) `reason` is always
    /// `"turn_delay"` — every OTHER cause of a `runtime.rest` event routes
    /// through [`Self::append_paced_rest`] instead, which carries its own
    /// operator/governor-supplied reason. Before this, a plain turn-delay
    /// rest and a manual pace pause were indistinguishable on the fleet
    /// flow stream except by cadence (this one polls once per rest, at the
    /// configured `turn_delay_ms`; a paced rest polls every 2000ms while
    /// held) — a fragile, undocumented signal for a remote reader to have
    /// to reverse-engineer.
    pub fn append_rest(&mut self, seq: u32, ms: u64) {
        self.write_event(dt::TrajectoryEvent::Rest(dt::Rest {
            seq: u64::from(seq),
            ts: unix_ms(),
            ms,
            reason: dt::RestReason::TurnDelay,
            state: None,
        }));
    }

    /// (#2114) Same `runtime.rest` event `append_rest` writes, but with the
    /// operator/governor-supplied `reason` (`.darkmux/pace.json`'s own
    /// `reason` field, or `PaceFile::reason_or_default`'s `"paused"`
    /// fallback) instead of the fixed `"turn_delay"` — one event per bounded
    /// sleep increment the loop takes while the pace file holds `pause:
    /// true`. Kept as a distinct method (not an `Option<&str>` param bolted
    /// onto `append_rest`) so the #2094 turn-delay call site's signature
    /// never has to change for a feature it doesn't use.
    ///
    /// (2026-08-30 fleet-observability finding) `state` is the pace file's
    /// own `state` field (`PaceFile::state`, e.g. an OS thermal-state name
    /// when the thermal governor wrote the pause) — forwarded alongside
    /// `reason` so a remote reader can distinguish "the operator paused
    /// this by hand" from "the thermal governor paused this, and here is
    /// which state tripped it" without cross-referencing pace.json, which
    /// the flow stream has no access to. `None` (a hand-written pace file,
    /// or a writer that never set `state`) serializes to JSON `null` rather
    /// than omitting the key — the reader should never have to distinguish
    /// "not asked" from "genuinely unknown."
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
        // (#1001) Firing-time content hash of the tool's target file, for
        // staleness ranking. Omitted when the tool has no file target.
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

    /// dispatch.per_turn_cap.salvaged — fires when the runtime
    /// salvages tool call(s) on a `finish_reason=length` turn where
    /// `completion_tokens` hit `MAX_TOKENS_PER_CALL` but the tool
    /// call args were well-formed JSON. The truncated content is
    /// discarded; the tool call is dispatched as if `finish_reason`
    /// had been `tool_calls`. Companion to the feedback nudge so the
    /// model knows what happened. (#479)
    /// (#2165) `bound` names WHICH bound the cap that got salvaged was —
    /// the reasoning check-in interval or `max_tokens_per_call`, whichever
    /// region the salvaged turn was writing in — + its provenance. `cap`
    /// stays the numeric value already carried above; `bound.value` mirrors
    /// it so a consumer reading only `bound` still has the number.
    ///
    /// (#2169 merge-gate CONSIDER 6) `salvaged_tool_calls` counts JSON
    /// well-formedness ONLY (#479's own filter) — it does NOT mean that
    /// many calls actually reached `tools::dispatch`. A salvaged batch
    /// also passes through the SAME name-allowlist partition every other
    /// turn's calls do; a call counted here can still turn out to be
    /// invalid-name or ungranted. Reconcile against the same turn's
    /// `dispatch.tool.malformed_names` event(s) (matching `seq`):
    /// `salvaged_tool_calls` minus the sum of that turn's malformed
    /// `count` fields is what was actually dispatched.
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

    /// dispatch.tool_call.discarded — fires once per tool call that the
    /// runtime threw away without dispatching it (#2836).
    ///
    /// **Why this event exists.** A cut that lands inside a tool call's
    /// `arguments` leaves JSON that does not parse. #479's salvage declines
    /// to dispatch it, which is correct — malformed arguments sent back are
    /// what 400s the next request — and the turn then continues from a
    /// prefill, with the whole assistant message popped off the thread. Up
    /// to this event, NOTHING recorded that. A run that lost eighteen tool
    /// calls this way read, from its own trajectory, like a run that simply
    /// had not used tools: a `dispatch.checkpoint` saying "handing back the
    /// answer so far" and no trace of the work that went with it.
    ///
    /// `model.completed` does carry the turn's `tool_calls`, so the loss is
    /// *inferable* — by noticing that a reported call is never followed by
    /// a `tool.started`. That is a reconstruction, and nobody performed it
    /// for four months. This states it.
    ///
    /// `cut` is [`crate::stream_gate::CutSource::wire_label`] — who ended
    /// the call. Today that is always `server_length` (the check-in rides
    /// out as `max_tokens`); Stage 1 moves the check-in client-side and the
    /// same field starts reading `runtime_abort:*`, which is how a reader
    /// tells the two eras apart without guessing from a version number.
    ///
    /// `arguments_chars` is how much of the call had been written when the
    /// cut landed — 1 char in the run that proved this, i.e. the model had
    /// emitted `{` and nothing else.
    ///
    /// One event per discarded call, not coalesced like
    /// `dispatch.tool.malformed_names`. The count is bounded by the shape:
    /// this path is only reached when NO call in the turn was well-formed
    /// (one that was would have engaged the salvage instead), so in
    /// practice it is the single call that was in flight.
    ///
    /// `name` arrives pre-sanitized by
    /// `loop_runner::sanitize_sample_name_prefix` — the event rides into
    /// flow records and eventually an HTTP-header-bearing hook delivery.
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

    /// dispatch.gate.observation — one look at the stream, and what it
    /// measured (#2844).
    ///
    /// **Why every look and not just the cuts.** A detector threshold is
    /// only defensible against the distribution it was set on, and darkmux
    /// could not see its own. `tail_ratio` reached the trajectory only when
    /// a checkpoint FIRED, so an engine the gate never cuts contributed
    /// nothing: four clean runs on one engine produced zero samples while a
    /// second engine produced 58 — the exact inverse of what is needed to
    /// ask whether one threshold suits both.
    ///
    /// The concrete question this exists to answer: `DEGENERATE_TAIL_RATIO`
    /// is documented as sitting with "enormous margin" between real
    /// reasoning at 1.000 and synthetic loops at 0.013-0.015. That margin
    /// was measured on ONE engine's output. If another engine produces a
    /// continuous distribution across the threshold rather than two
    /// clusters around it, the margin does not exist for that engine and
    /// the threshold is cutting a population nobody characterized. This
    /// record is how that is checked with data instead of asserted.
    ///
    /// `ratio` is `None` when the slice was too short for the token metric;
    /// the char fallback may still have produced `degenerate`.
    ///
    /// (#2887 F3/F4) `policy` and `acted` are the regime this observation
    /// was judged under, stamped HERE rather than left for a downstream
    /// forwarder to reconstruct. The host previously re-resolved the
    /// degeneracy policy from its OWN environment at forward time — wrong
    /// whenever the record is read later than the env reflects (a fleet
    /// reader, a replay, an operator who flipped the config after the run),
    /// and it silently invented a value for any record the runtime never
    /// stamped at all. `policy` is the same string `degeneracy_policy()`
    /// resolved for THIS call — the runtime already computes it to build
    /// the gate itself, so this is the one true source, not a second
    /// resolution that can disagree with the first. `acted` says whether
    /// THIS observation's verdict is what ended the call: `false` for the
    /// `Observed` branch (which by construction never aborts, degenerate or
    /// not), `true` for the `Degenerate` branch's own observation (the one
    /// immediately followed by `append_gate_abort` for the same moment).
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

    /// dispatch.gate.abort — the in-stream observer ended a call itself
    /// (#2836).
    ///
    /// **Why its own record.** A runtime abort is the one cut in the system
    /// whose reason cannot otherwise be read back. It never receives a final
    /// chunk, so `usage` never arrives and the `dispatch.checkpoint` record
    /// that follows carries `slice_tokens: null`; and that record's
    /// `tail_ratio` belongs to the POST-HOC judge, which looks at a
    /// different slice than the gate did. Attributing that ratio to the gate
    /// is a mistake the data actively invites.
    ///
    /// `slice_chars` is everything the verdict saw — the turn's carried
    /// accumulation plus this call. `generated_chars` is how much of it this
    /// call produced. The pair separates a turn that has been repeating
    /// across four continuations from one that started looping inside this
    /// call, which is the difference between the gate working and the gate
    /// over-firing.
    #[allow(clippy::too_many_arguments)]
    pub fn append_gate_abort(
        &mut self,
        seq: u32,
        observation: u32,
        slice_chars: usize,
        generated_chars: usize,
        interval_tokens: u32,
        // (#2836) Was a tool call mid-`arguments` when this abort landed?
        //
        // It must always be false for a degeneracy abort — the gate
        // suspends judging for the rest of any call that starts emitting
        // one, which is the whole point of #2836 — so a `true` here is a
        // bug announcing itself rather than a statistic. It is the
        // load-bearing field for the SILENT abort, where a stream dying
        // mid-tool-call is exactly what the operator needs to know.
        tool_call_in_flight: bool,
        // (#2887 F3/F4) Same reasoning as `append_gate_observation`'s own
        // doc: the policy this call ran under, stamped by the runtime that
        // resolved it, not reconstructed by a downstream forwarder. `acted`
        // is not a parameter here — an abort's mere existence IS the acted
        // outcome (see `StreamGate::ingest`'s `Degenerate` variant, only
        // reachable when the policy's `acts()` allowed it) — but the field
        // is still written, literally `true`, so a consumer reading either
        // record type can check the SAME key rather than inferring it from
        // which event type arrived.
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

    /// dispatch.tool.malformed_names — fires ONCE per turn where the
    /// model's structured `tool_calls` carried one or more names that
    /// are not in the runtime's allowlist (#2169). Observed live:
    /// Devstral 2 quoting its own generated code around LM Studio's
    /// Mistral `[TOOL_CALLS]` marker, which the parser slices such
    /// that the preceding text becomes the call's `name` — 48 in one
    /// turn, each of which pre-#2169 was dispatched, failed with
    /// "tool doesn't exist", and burned a tool message. Post-#2169
    /// none of them are dispatched; this event is the ONLY trace of
    /// the whole turn's malformed batch, so `count` names how many
    /// were coalesced.
    ///
    /// `model` is the dispatch's model id, forwarded so the run record
    /// names the MODEL (not the tool layer) as the source of the
    /// pattern — the whole point of #2169 is that this reads as a
    /// model finding, not a broken-tools finding.
    ///
    /// `sample_name_prefix` is one representative offending name,
    /// already sanitized by `loop_runner::sanitize_sample_name_prefix`
    /// (≤ 40 chars, header-safe printable ASCII, no newlines) — this
    /// event rides into flow records and eventually an HTTP-header-
    /// bearing hook delivery (#2178's sanitizer covers that transport;
    /// this event carries an already-clean value into it).
    ///
    /// (merge-gate MUST FIX 1) `reason` discriminates the TWO distinct
    /// causes a bucket of these can have — `"not_a_tool"` (no darkmux tool
    /// is named this) or `"real_tool_not_granted"` (a real darkmux tool
    /// this dispatch's role wasn't granted). One event fires per
    /// reason-bucket per turn, never merged — see
    /// `loop_runner::handle_invalid_tool_calls`'s doc for why.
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

    /// dispatch.reasoning_loop.suspected — fires when the runtime's
    /// reasoning-loop detector (#461) flags that the same normalized
    /// reasoning content has appeared `count` times in a sliding window
    /// of `window_size` recent turns. Sibling of
    /// `dispatch.cycle.suspected` — same shape applied to reasoning
    /// instead of tools. Observability + feedback-injection (no bail
    /// in the MVP).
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

    /// dispatch.reasoning_bound.not_applied — fires ONCE per dispatch, the
    /// first time a call that carried real dispatchable output (an answer
    /// or tool calls) produces no reasoning region at all, cumulative over
    /// every turn so far. (#2164) A fresh turn's first call carries the
    /// `REASONING_CHECKPOINT_INTERVAL` bound only once the dispatch has
    /// proven, on some earlier call, that the model reasons — this event
    /// is the run record's explanation for why that stopped happening (or
    /// never started): the model this dispatch is talking to does not
    /// appear to emit a thinking region, so the reasoning check-in interval
    /// is not being applied to fresh turns' first calls; only the answer
    /// bound (`max_tokens_per_call`) is. Observability-only — nothing
    /// about the dispatch's behavior changes when this fires; it explains a
    /// decision the runtime already made.
    pub fn append_reasoning_bound_not_applied(&mut self, seq: u32) {
        self.write_event(dt::TrajectoryEvent::ReasoningBoundNotApplied(dt::ReasoningBoundNotApplied {
            seq: u64::from(seq),
            ts: unix_ms(),
        }));
    }

    /// dispatch.feedback.injected — fires when the runtime injects one
    /// or more synthetic system messages into the next-turn prompt as
    /// model-facing telemetry (cycle warnings, tool-failure cascades,
    /// future signal kinds). Companion to the existing per-signal
    /// trajectory events (`dispatch.cycle.suspected`,
    /// `dispatch.tool.repeated_failure`) which record that the SIGNAL
    /// fired; this event records that the message was DELIVERED to
    /// the model's prompt. Step-1 scaffold of the feedback-injection
    /// primitive — see `feedback.rs`.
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

    /// dispatch.context.stale_tokens — fires when the runtime detects the
    /// endpoint's reported `usage.prompt_tokens` has been frozen at
    /// `frozen_value` for `frozen_turns` consecutive turns while the message
    /// thread kept growing (#854). A healthy conversation strictly increases
    /// prompt_tokens turn-over-turn, so a frozen count is an endpoint misreport
    /// that can't gate compaction — the runtime substitutes the local size
    /// `estimate` for the compaction decision. Pure observability: surfaces WHY
    /// a compaction can fire (or occupancy be read) without the reported count
    /// crossing the threshold. eureka-detection.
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

    /// tool_call.promoted — recovery event when the runtime promoted
    /// plain-text tool-call markup back into structured tool_calls
    /// (#406). `source` is either `"content"` or `"reasoning"`
    /// indicating which message channel the markup was found in;
    /// `format` is one of `"bracket"`, `"harmony"`, or `"xml"`.
    /// Observability matters: every promotion is a model wire-format
    /// failure the runtime caught — operators monitoring bail rates
    /// want this rate visible alongside `dispatch.complete`.
    ///
    /// (#2230) `xml_openers_skipped_as_fenced` counts the `<tool_call>`
    /// openers the XML scan declined because they sat inside a markdown fence
    /// (quoted markup, not an emission). It counts OPENERS, not regions — one
    /// quoted block holding ten examples reports 10 — so the number bounds how
    /// much a wrong fence verdict cost.
    ///
    /// Non-zero HERE means PARTIAL suppression: this turn promoted some calls
    /// and dropped others. Two shapes produce it — a fence left unbalanced
    /// inside an earlier call's parameter value, which swallows every later
    /// call in the same emission; and the hull rule (three or more fence lines
    /// make the nesting ambiguous, so the span between the first and the last
    /// is read as quoted), which additionally declines a real call sandwiched
    /// between two separate quoted blocks. Either way a `promoted_call_count`
    /// of 1 beside a skip count of 1 is a turn that emitted two calls and ran
    /// one. Without the field that asymmetry is invisible.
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

    /// tool_call.promotion_suppressed — (#2230) the turn promoted NOTHING and
    /// the reason was the fence rule: every `<tool_call>` opener the XML scan
    /// found sat inside a markdown fence and was read as quoted markup.
    ///
    /// This is the event that exists purely so a wrong suppression is
    /// DIAGNOSABLE. `tool_call.promoted` cannot carry it — there is no
    /// promotion to hang it on — and without it a genuine call dropped as a
    /// false quotation is byte-for-byte indistinguishable in the trajectory
    /// from a model that simply emitted no call at all. Measured against this
    /// repo's own corpus (2,840 real `model.reasoning` emissions) the joint
    /// event is rare: 8.8% contain a fence, 0.035% have odd fence parity, and
    /// none would have had a call suppressed. Rare is not never, and the
    /// corpus contains ZERO emissions carrying both a fence and a tool call,
    /// so that measurement bounds the FREQUENCY of the failure and says
    /// nothing about its cost when it happens. Hence a record, not a silence.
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

    /// tool.completed — one per executed tool call. Records the tool name, the
    /// ARGUMENTS (capped by `MAX_TOOL_ARGS_CHARS`), and the RESULT.
    ///
    /// (#2007) The result used to be a size only, on the rationale that "a
    /// file read is large and re-derivable". That holds for `read` and not for
    /// `bash`: a test run's output cannot be re-derived later because the state
    /// it observed has moved on. The cost of that asymmetry was that a failed
    /// dispatch could not be diagnosed after the fact — the tool-failure
    /// cascade detector fired on three `bash` failures in the 3.0.0 release
    /// dogfood and the evidence for WHY was already discarded. Meanwhile
    /// `model.reasoning` persisted the model's thinking verbatim, so the
    /// trajectory kept one side of a two-sided conversation.
    ///
    /// Stored in FULL, deliberately (operator call): measured across 455 real
    /// tool calls the median result is 951 chars and the whole day's output is
    /// 1.2 MB, which is the "record exhaustively, display selectively" trade —
    /// a consumer can always truncate, and a consumer cannot un-discard.
    /// `result_chars` remains the TRUE length so that if a cap is ever
    /// introduced its truncation is visible rather than silent.
    // (#2272) Two more than the lint likes: `emitted` and `emit_seq` are one
    // event's worth of fields and folding them into a struct would only move
    // the count, not the shape. Same call as the 40-odd siblings in this crate.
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
        // `ok` discriminates success from failure (#469). Additive,
        // backward-compatible field: consumers predating it treat a
        // missing `ok` as success. The host-side watchdog reads it so a
        // model fast-failing with varying tool calls can't keep the
        // inactivity deadline alive with a stream of failed calls.
        let args_chars = args.chars().count();
        // The TRUE length, computed from the result itself — never passed in.
        // A caller-supplied length can drift from the text beside it, and this
        // field's whole job (#2007) is to make a future cap's truncation
        // visible rather than silent.
        let result_chars = result.chars().count();
        self.write_event(dt::TrajectoryEvent::ToolCompleted(dt::ToolCompleted {
            seq: u64::from(seq),
            ts: unix_ms(),
            tool_seq: u64::from(tool_seq),
            tool_name: tool_name.to_string(),
            // The actual arguments, char-boundary-safe truncation to keep a
            // pathological write/edit payload from bloating the trajectory
            // (search/read/exec args are tiny; only file-content args hit this).
            // A viewer PREVIEW, and only that: cut at MAX_TOOL_ARGS_CHARS.
            args: cap_chars(args, MAX_TOOL_ARGS_CHARS),
            args_chars: args_chars as u64,
            // (#2272) An accepted `create_finding`'s emission — the model's
            // arguments verbatim, an opaque value darkmux never interprets —
            // and its 1-based ordinal in this dispatch. `null` for every
            // other tool and every rejected report. The crawl's product
            // never rides the preview above.
            // (#3112) The standalone build's key order, in every build.
            emitted: emitted.cloned().map(crate::key_order::sorted),
            emit_seq: emit_seq.map(|n| n as u64),
            result_chars: result_chars as u64,
            result: result.to_string(),
            // (#2008) The three-way outcome beside the boolean. `ok` answers
            // "did the tool work" (true for a red test); `outcome`
            // distinguishes a clean run from one that reported non-zero from
            // one that never ran. `exit_code` is what lets a viewer render
            // "exit 1" instead of a bare cross.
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

    /// dispatch.context — per-turn context-window occupancy. `used` is the EXACT
    /// prompt-token count from the LMStudio API response (usage.prompt_tokens);
    /// `max` is the configured context window (n_ctx), None when unconfigured.
    /// The #557 Slice-3 sawtooth: occupancy climbs each turn, drops at compaction.
    pub fn append_context_window(&mut self, seq: u32, used: u32, max: Option<u32>) {
        self.write_event(dt::TrajectoryEvent::Context(dt::Context {
            seq: u64::from(seq),
            ts: unix_ms(),
            used: u64::from(used),
            // `None` renders as null; the viewer reads it as "unknown window".
            max: max.map(u64::from),
        }));
    }

    /// compaction — fires when middle-replace compaction runs. Records
    /// the size delta so the operator can verify compaction is actually
    /// shrinking the conversation.
    ///
    /// `tokens_before` / `tokens_after` (#557 Slice-3) carry the token
    /// occupancy across the compaction drop so the sawtooth's fall is
    /// quantified in tokens (not just message counts). `tokens_before`
    /// is the EXACT prompt-token count that triggered the compaction
    /// (`usage.prompt_tokens` from the prior turn); `tokens_after` is a
    /// chars/4 ESTIMATE of the compacted buffer (the runtime has no
    /// tokenizer) — the EXACT post-compaction count lands on the next
    /// turn's `dispatch.context` `used`.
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

    /// (#2792) `compaction.skipped` — a compaction was TRIGGERED and then
    /// REFUSED by the compactor's own guards, so nothing was installed and
    /// the conversation is byte-identical to before the attempt.
    ///
    /// Recorded as its own event type rather than as a `compaction` with a
    /// zero delta, because the two are different facts and a consumer
    /// summing `compaction` events must not count this one: no summary
    /// exists, no messages were replaced, and the generation number was not
    /// consumed. It is emitted so the attempt is not invisible — a run that
    /// silently declines to compact while occupancy stays high would
    /// otherwise look identical to one that never needed to.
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

    /// (#2793) `compaction.unproductive` — compaction ran, installed, and
    /// still left the thread ABOVE the occupancy that triggers compaction.
    ///
    /// Emitted once per episode after several consecutive turns of it, not
    /// per turn: the condition persists by construction, so a per-turn event
    /// would bury the run. It is the difference between "compaction is
    /// working" and "compaction is running" — in this state every turn pays a
    /// compactor dispatch and none of them buys a turn without one, which is
    /// invisible from the compaction records alone because each individual
    /// compaction looks successful.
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

    /// (#2792) `dispatch.pre_send_bound` — the assembled prompt exceeded the
    /// profile's DECLARED context window, and what darkmux did about it at the
    /// last point where it still could.
    ///
    /// `trimmed == 0` with `after > window` is the honest failure case: the
    /// weight was not in tool results, so nothing here could reduce it and the
    /// request goes out knowing it may be refused. Recorded either way, because
    /// "darkmux sent a request it had already computed was too big" is exactly
    /// the fact an operator needs and could not previously get from any
    /// surface.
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

    /// dispatch.complete — last event in the trajectory. Records the
    /// terminal outcome, wall time, and (#2094 finding 8) the POST-CLAMP
    /// turn delay the loop applied, which only the runtime knows (`None`
    /// when the loop returned an error).
    pub fn append_dispatch_complete(
        &mut self,
        result: &str,
        wall_ms: u128,
        turn_delay_effective_ms: Option<u64>,
    ) {
        // The interrupt path may have written the terminal record already.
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

    /// model.streaming.start — fires when an SSE-streamed turn begins,
    /// before any partial chunks arrive. (#205, #361)
    ///
    /// `system_chars` is the total character length of system-role
    /// messages in the request; `prompt_chars` is the total length of
    /// all non-system messages (the accumulated conversation context).
    /// Together they give per-turn context-size telemetry from the
    /// trajectory alone, independent of whether LMStudio's `usage`
    /// field came through on the SSE close. Surfaced as a Phase B
    /// dogfood finding (#361) — pre-fix the fields existed in the
    /// schema but the producer never populated them.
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

    /// model.partial — fires per SSE chunk during a streamed turn.
    /// Carries STATS ONLY, never the chunk content itself: a streaming
    /// 10K-token response would otherwise blow up `trajectory.jsonl` by
    /// orders of magnitude. Operators tailing the file get a steady
    /// line cadence (= dispatch is alive) plus a running byte count
    /// (= roughly how much has been produced so far). (#205)
    #[allow(clippy::too_many_arguments)]
    pub fn append_model_partial(
        &mut self,
        seq: u32,
        partial_index: u32,
        delta_chars: usize,
        cumulative_chars: usize,
        tool_calls_present: bool,
        // (#2877) Generated chars INCLUDING separate-field reasoning text —
        // `cumulative_chars` above stays answer-text-only for back-compat
        // (existing readers key on it), this is the additive field the
        // viewer's live token-rate scope derives Δchars/Δms from, so the
        // rate doesn't read as 0 tok/s while a model reasons before
        // answering. `ts` (already ms precision, unlike flow's whole-second
        // timestamps) rides this same event through to the flow layer as
        // `sampled_at_ms`.
        generated_chars: usize,
        // (#2889) The tool call the model is writing, once its name has
        // arrived. Stamps `phase: "writing_tool_call"` + `tool_name` so the
        // viewer switches at the chunk that named the call. Absent (not
        // null) while no call is named — the keys mean "writing", so their
        // absence is the "not writing" reading.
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

    /// model.tool_call.writing — (#2889) fires once per stream tick while the
    /// endpoint is SILENT and a tool call has been named. LM Studio sends a
    /// call's name at once and its arguments only when complete (measured: a
    /// 7s gap, then 3,455 chars in one chunk), so without this nothing is
    /// written while the model works and the viewer reads a stall.
    ///
    /// Its own type rather than a `model.partial`: no chunk arrived, and
    /// every `model.partial` reader (the lab's stats, the host's
    /// proof-of-work reset) treats one as a chunk. The counts are the last
    /// chunk's, unchanged — nothing new was generated that the runtime saw.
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

    /// model.prompt.progress — (#3210) the engine reported how much of the
    /// prompt it has processed, in tokens, before its first output
    /// (`mlx_lm.server` writes one report per prefill step). One event per
    /// report, as the engine paces them (seconds apart); the host coalesces
    /// them into the turn's heartbeats.
    pub fn append_prompt_progress(&mut self, seq: u32, processed: u64, total: u64) {
        self.write_event(dt::TrajectoryEvent::PromptProgress(dt::PromptProgress {
            seq: u64::from(seq),
            ts: unix_ms(),
            processed,
            total,
        }));
    }

    /// model.streaming.end — fires when the SSE stream terminates
    /// (either via `data: [DONE]` or EOF), before the `model.completed`
    /// summary event for the same turn. Records totals collected during
    /// the stream so the operator sees a one-line summary in
    /// `trajectory.jsonl` even without parsing all the partials. (#205)
    pub fn append_model_streaming_end(
        &mut self,
        seq: u32,
        partial_count: u32,
        total_content_chars: usize,
        tool_calls_count: usize,
        observations: u32,
        chars_per_token: Option<f32>,
    ) {
        // (#2836) `observations` is how many times the runtime looked at
        // this call's output WITHOUT touching it. Folded into the existing
        // per-call record rather than emitted per boundary on purpose: a
        // 2-second host sampler once grew to 66% of a day's flow records and
        // pushed every `dispatch.start` outside the 10k read window, so the
        // activity chart drew nothing while nine dispatches ran. An
        // observability record that evicts the work record is the observer
        // joining the observed. One field on a record that already fires
        // once per call costs nothing and answers the same question.
        //
        // `chars_per_token` is this call's MEASURED ratio (generated chars
        // over the endpoint's own `completion_tokens`). The observation
        // cadence is converted from the operator's token-denominated
        // interval using a constant; this is what makes that constant
        // checkable against reality instead of assumed. `None` when the
        // endpoint reported no usage, or on a runtime abort, where no final
        // usage chunk ever arrives.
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

    /// Wall time since the trajectory was opened. Useful for the
    /// dispatch.complete event.
    pub fn elapsed_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    /// Internal: append one event to the JSONL file. Silently drops
    /// the write if the file isn't open (recorder degraded to no-op).
    /// Append errors are emitted to stderr but don't propagate up —
    /// the dispatch shouldn't fail because of an instrumentation
    /// problem.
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

/// The bound a record names, as the opaque value the host forwards.
fn bound_value(bound: crate::bounds::BoundRef) -> serde_json::Value {
    // (#3112) A struct turned into a `Value`: the standalone build's key order.
    crate::key_order::sorted(serde_json::to_value(bound).unwrap_or_default())
}

/// The two stall-recovery events share one shape.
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

/// What a test's trajectory recorded, through the one fold every reader
/// uses: the counts a loop test asserts are the counts the host reports.
#[cfg(test)]
pub(crate) fn recorded(base_dir: &Path) -> dt::TrajectoryFold {
    dt::TrajectoryFold::from_path(&dt::trajectory_path(base_dir))
}

#[cfg(test)]
mod tests {
    /// (#3112 step 2) Findings, mods and compaction output land under the
    /// out-dir the run was told, not always `/darkmux-out`.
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

    /// A trajectory's lines past its `trajectory.header` (#3035): the events.
    fn events(body: &str) -> impl Iterator<Item = &str> {
        body.lines().filter(|l| !l.contains("\"trajectory.header\""))
    }

    /// (#3035) The file opens with its data-shape version, once, first.
    #[test]
    fn open_writes_the_schema_version_header_first() {
        let ws = tempfile::Builder::new().prefix("traj-test-header").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_dispatch_start("m", 1, 1, &[]);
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

    // (#2268) `dispatch.start` records the ADVERTISED tool names, so the
    // "the model never saw create_finding" class is a grep of the artifact.
    #[test]
    fn dispatch_start_records_the_advertised_tools() {
        let ws = tempfile::Builder::new().prefix("traj-test-tools").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_dispatch_start("m", 1, 1, &["search", "read", "bash", "create_finding"]);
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
        t.append_dispatch_start("test-model", 100, 50, &["read", "search"]);
        t.append_model_completed(1, "stop", CallTokens::default(), None, None, None);
        drop(t);

        let traj_file = ws
            .path()
            .join(TRAJECTORY_SUBDIR)
            .join(TRAJECTORY_FILE);
        let body = fs::read_to_string(&traj_file).unwrap();
        let lines: Vec<&str> = events(&body).collect();
        assert_eq!(lines.len(), 2);
        // Each line should parse as JSON
        for line in &lines {
            let parsed: serde_json::Value =
                serde_json::from_str(line).expect("each line is valid JSON");
            assert!(parsed["type"].is_string());
            assert!(parsed["ts"].is_number());
        }
    }

    /// (#2963) Each `tool_calls[]` entry of `model.completed` carries the
    /// call's `path` argument, and only that: for a tool that takes a path,
    /// when the arguments parse and name one within the bound. The host
    /// forwards the list as `dispatch.turn`'s `tool_paths`, so the viewer can
    /// name the file of the call running NOW. Never any other argument (the
    /// write's content must not appear anywhere in the event).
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
        t.append_model_completed(1, "tool_calls", CallTokens::default(), Some(&calls), None, None);
        drop(t);

        let body = fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        assert!(!body.contains("SECRET-CONTENT"), "no argument but the path is recorded: {body}");
        let ev: serde_json::Value = serde_json::from_str(events(&body).next().unwrap()).unwrap();
        // (#2963) The host forwards each entry's `name` as `tool_names`.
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

    /// (#2963 review) A record whose calls were planned says so at the turn
    /// level, and the host lists a turn's calls only when it does: a runtime
    /// older than the `runs` marks would otherwise read as "every call runs",
    /// the bug the marks exist to fix.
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
        t.append_model_completed(1, "tool_calls", CallTokens::default(), Some(&calls), Some(&[false]), None);
        t.append_model_completed(2, "tool_calls", CallTokens::default(), Some(&calls), None, None);
        drop(t);
        let body = fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let lines: Vec<serde_json::Value> = events(&body).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[0]["calls_planned"], true, "planned: {}", lines[0]);
        assert_eq!(lines[0]["tool_calls"][0]["runs"], false);
        assert!(lines[1].get("calls_planned").is_none(), "no plan, no marker: {}", lines[1]);
    }

    /// (#1444 review) Pins `append_model_completed`'s reasoning/cached
    /// emission. This writer is the ONLY producer of the two keys the host's
    /// `turn_tokens_payload` reads back, and the host-side test feeds a
    /// hand-written fixture — so without this assertion, deleting both keys
    /// here leaves the whole runtime suite green while every `telemetry.tokens`
    /// record silently loses the field. Red-proven by nulling both keys at
    /// the emission site.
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
        t.append_model_completed(1, "stop", CallTokens { reported: Some(&usage), estimate: None }, None, None, None);

        // A second turn whose provider reported NO details object at all —
        // both keys must be JSON `null`, never a fabricated `0`.
        let bare = UsageCounts { prompt: Some(10), completion: Some(2), total: Some(12), ..Default::default() };
        t.append_model_completed(2, "stop", CallTokens { reported: Some(&bare), estimate: None }, None, None, None);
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
        // The provider's own total must survive verbatim alongside them.
        assert_eq!(first["usage"]["total_tokens"], 700);
    }

    #[test]
    fn append_rest_writes_runtime_rest_event_with_ms() {
        // (#2094) One event per turn-delay rest; `ms` is the actual
        // (post-clamp) sleep duration.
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
            // (2026-08-30 fleet-observability finding) A plain turn-delay
            // rest must name itself as such — before this, it carried no
            // `reason` at all, indistinguishable on the flow stream from a
            // paced rest except by cadence.
            assert_eq!(parsed["reason"], "turn_delay");
        }
    }

    /// (2026-08-30 fleet-observability finding) `append_paced_rest` forwards
    /// BOTH `reason` and `state` — the pace file's own governor-supplied
    /// fields — verbatim onto the event, and `state` serializes to JSON
    /// `null` (not an absent key) when the pace file never set one.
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
        // (#2007) The result used to be recorded as a SIZE only. That made a
        // failed dispatch undiagnosable after the fact: the tool-failure
        // cascade detector would fire on three `bash` failures and the
        // evidence for WHY was already gone.
        //
        // The original rationale — "a file read is large and re-derivable" —
        // holds for `read` and not for `bash`: a test run's output cannot be
        // re-derived later, because the state it observed has moved on.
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
        // (#2272) `args` is a 512-char VIEWER PREVIEW and always was. A
        // `create_finding` call's arguments ARE the crawl's product, and
        // nine of nine findings on 2026-09-02 were lost because the only
        // wire copy was that preview, cut mid-JSON. The accepted emission
        // now rides the event verbatim as `emitted`, complete, beside the
        // preview it never should have depended on.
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
        // (#469) tool.completed carries `ok` so the host watchdog can
        // distinguish a successful tool call (proof-of-work, resets the
        // deadline) from a failed one (does not).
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
        // (args capture) the actual arguments are recorded so the operator can
        // recall WHAT the tool did, plus the char count.
        assert_eq!(lines[0]["args"], "{\"command\":\"ls\"}");
        assert_eq!(lines[0]["args_chars"], 16);
    }

    #[test]
    fn tool_completed_caps_oversized_args() {
        // A pathological write/edit file-content arg is truncated to the cap +
        // an ellipsis marker; search/read/exec args are far under the cap and
        // pass through whole.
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
        // args_chars reflects the TRUE length, not the truncated one.
        assert_eq!(line["args_chars"], (MAX_TOOL_ARGS_CHARS + 200) as u64);
    }

    #[test]
    fn append_context_window_writes_used_and_max() {
        // (#557 Slice-3) The per-turn sawtooth event carries the EXACT
        // prompt-token count (`used`) + the configured n_ctx (`max`).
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
        // (#557 Slice-3) An unconfigured context window (None) must
        // render as JSON null — the viewer treats null max as "unknown
        // window", distinct from a real numeric cap.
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

    /// (#2094 finding 8) The post-clamp turn delay rides the trajectory's
    /// closing event, the only record the host reads it from; `None` (an
    /// errored loop) is null, not a fabricated 0.
    #[test]
    fn dispatch_complete_carries_the_effective_turn_delay() {
        let ws = tempfile::Builder::new().prefix("traj-tdem").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_dispatch_complete("stop", 3000, Some(500));
        // A run has ONE terminal record: a second one is dropped.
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
        // Point at a path under root that we can't create (assuming
        // tests don't run as root). Recorder should degrade silently.
        let bad = Path::new("/proc/cannot-create-this/please");
        let mut t = Trajectory::open(bad);
        // This shouldn't panic or fail:
        t.append_dispatch_start("model", 0, 0, &[]);
        t.append_dispatch_complete("stop", 0, None);
    }

    /// (#2902 step 1b) A turn names the model that answered it, when the
    /// server said so; the key is ABSENT (not null) when it did not.
    #[test]
    fn model_completed_carries_the_reported_model_only_when_known() {
        let ws = tempfile::Builder::new().prefix("traj-reported").tempdir().unwrap();
        let mut t = Trajectory::open(ws.path());
        t.append_model_completed(1, "stop", CallTokens::default(), None, None, Some("served-a"));
        t.append_model_completed(2, "stop", CallTokens::default(), None, None, None);
        drop(t);
        let body =
            fs::read_to_string(ws.path().join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)).unwrap();
        let lines: Vec<serde_json::Value> =
            events(&body).map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines[0]["reported_model"], "served-a");
        assert!(lines[1].get("reported_model").is_none(), "{}", lines[1]);
    }

    /// (#2915) `compaction.start`: written BEFORE the compactor is called,
    /// carrying the generation it serves and the compactor model. It is the
    /// only compaction event written before the call; the host maps it to a
    /// `utility.start` flow record.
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

    /// (#2902 step 1b) One `compaction.call` event per compactor model call:
    /// its own type (a consumer counting `model.completed` as turns must not
    /// see it), the model sent on the wire, the served model when known, and
    /// the usage block in the same shape `model.completed` writes.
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
