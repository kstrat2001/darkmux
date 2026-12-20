//! Per-dispatch feedback injection — routes runtime telemetry signals
//! (cycle warnings, tool-failure cascades, future signals) INTO the
//! model's next-turn prompt as synthetic system messages.
//!
//! ## Why
//!
//! The runtime already computes meta-signals about the model's
//! behavior (E13 cycle-detector, #419 failure-rate detector, post-
//! compaction events, budget-approach warnings). Pre-this-primitive
//! those signals were emitted **only** to operator stderr + trajectory
//! events — the MODEL itself never saw them. Operators (or frontier-
//! tier supervisors) could observe a local-AI dispatch spinning in a
//! diagnostic loop, but the model had no awareness it was stuck.
//!
//! The architectural pattern is established by frontier-tier coding
//! harnesses (Claude Code's `<system-reminder>` injection, etc.):
//! wrap telemetry in a synthetic system message, inject into next
//! prompt, model gets meta-awareness it can't compute on its own.
//! This primitive brings the same pattern to the local-AI runtime.
//!
//! ## Phase boundary
//!
//! **Step 1 (this scaffold)**: hardcoded generic templates per signal
//! kind. Producer-side primitive only. Operator-disable via the
//! `DARKMUX_FEEDBACK_INJECTION` env var.
//!
//! **Step 2 (queued)**: per-role `feedback_templates` field on the
//! Role manifest, operator-overridable at `~/.darkmux/roles/<id>.json`.
//! Templates support placeholder substitution (`{tool_name}`,
//! `{count}`, `{window_size}`). The producer-side primitive doesn't
//! change shape; only the template-resolution path moves from
//! hardcoded constants into the role lookup.
//!
//! **Step 3 (queued)**: generalize signal producers — wire compaction
//! events, budget-approach signals, etc. into the same injector.
//!
//! ## Pattern parallel
//!
//! Mirrors PR #441's `STALL_NUDGE_MESSAGE` injection: pushes a
//! `Message::system()` prefixed with `[darkmux-runtime]` so the model
//! recognizes the message as runtime telemetry, not user input.
//! Difference: stall recovery is an INTRA-TURN intervention (drops
//! the useless turn + nudges immediately), while feedback injection
//! is an INTER-TURN intervention (queues at signal-fire, drains at
//! top of next loop iteration).
//!
//! **May co-occur with `STALL_NUDGE_MESSAGE`** — if a stall is
//! recovered AND cycle/cascade fired in the same window, the next
//! prompt may carry two back-to-back `[darkmux-runtime]`-prefixed
//! system messages. Both are model-facing telemetry, both are
//! prefixed identically, both inform the next decision — safe to
//! stack. The model reads each independently as runtime context.

use crate::lmstudio::Message;
use std::collections::BTreeMap;

/// (#457 Step 2) Default template for the cycle-suspected signal —
/// used when no per-role override is supplied. Placeholders
/// `{tool_name}`, `{count}`, `{window_size}` substituted at injection.
const DEFAULT_CYCLE_SUSPECTED_TEMPLATE: &str =
    "[darkmux-runtime] You've called `{tool_name}` {count} times in \
     {window_size} turns with the same arguments. Regroup and \
     change the strategy. If no productive next step is available, \
     stop and summarize what you have so the operator can review.";

/// (#457 Step 2) Default template for the tool-failure-cascade signal.
/// Placeholders `{tool_name}`, `{count}` substituted at injection.
const DEFAULT_TOOL_FAILURE_CASCADE_TEMPLATE: &str =
    "[darkmux-runtime] `{tool_name}` could not run {count} times in a \
     row: {reason}. This is the tool or its environment failing, not the \
     work you asked it to do. Check the command and the environment — an \
     interpreter or binary that is missing, a path that does not exist, a \
     command that never completes. If the tool is wrong for the next step, \
     switch tools. If none of those apply, stop and summarize what you have \
     so the operator can review.";

/// (#457 Step 3) Default template for the post-compaction signal —
/// fires after a successful compaction event. Placeholder `{turn}`
/// is the current turn number when the compaction completed.
///
/// Compaction compresses the prior conversation into a synthetic
/// summary; the model's working state changes shape. Re-orientation
/// is the stall-prevention move: pick the smallest concrete next
/// step toward the goal and do that, rather than re-reading
/// everything to rebuild context (the Beat 45 retrace pattern).
const DEFAULT_POST_COMPACTION_TEMPLATE: &str =
    "[darkmux-runtime] Working memory was just compressed (compaction \
     fired after turn {turn}). Re-orient: identify the smallest \
     concrete next step toward the goal, and do that. Do not re-read \
     files you already have summarized state for; the summary is \
     load-bearing.";

/// (#461) Default template for the reasoning-loop signal — fires
/// when the same normalized reasoning content appears N+ times in a
/// sliding window of recent turns. Placeholders `{count}` and
/// `{window_size}` substituted at injection.
///
/// Beat 54 Run 5 surfaced a case where the model produced heavy
/// reasoning across multiple turns while every tool call looked
/// unique. Zero tool-side detectors fired. The reasoning was
/// visibly stuck to the operator; nothing surfaced it to the model.
/// This signal is the runtime's reasoning-side equivalent of the
/// cycle detector — same shape, applied to thinking instead of tools.
const DEFAULT_REASONING_LOOP_TEMPLATE: &str =
    "[darkmux-runtime] You've revisited the same line of reasoning \
     {count} times in {window_size} turns. The prior attempts at this \
     line did not change the situation; another pass will not either. \
     Commit to a different approach. If no productive next step is \
     available, stop and summarize what you have so the user can review.";

/// (#479) Default template for the per-turn-cap-approach signal —
/// fires when the model hits `MAX_TOKENS_PER_CALL` ({cap} completion
/// tokens) in a single turn AND at least one well-formed tool call
/// survived the truncation. The runtime salvages the tool call(s)
/// and routes the dispatch through the standard tool-call path; this
/// nudge tells the model what just happened and how to avoid it.
///
/// Beat 55 Run 1 surfaced the case: 31,516 chars of reasoning in one
/// turn exhausted the 10,000-token per-call cap with one well-formed
/// tool call truncated mid-stream. Pre-#479 the runtime bailed with
/// `result: error` and threw the salvageable tool call away.
const DEFAULT_PER_TURN_CAP_APPROACH_TEMPLATE: &str =
    "[darkmux-runtime] You hit the per-turn token cap ({completion_tokens}/{cap}) \
     with truncated output but a well-formed tool call survived. The tool \
     call is being dispatched. \
     Reduce reasoning length before each tool call: emit at most one \
     short paragraph of reasoning per call. \
     If a complex plan is needed, split it across turns as a series of \
     smaller tool calls rather than packing the analysis into one turn. \
     \"Concise\" here means less reasoning per turn, not a shorter final \
     answer.";

/// (#466) Default template for the inactivity-approach signal —
/// fires when the dispatch has gone `{elapsed}`s without a proof-of-
/// work signal (compaction or tool.completed) and is approaching the
/// host-side hard watchdog kill at `{budget}`s.
///
/// The soft warning gives the model a chance to wrap up gracefully
/// before the hard kill. Beat 54 N=5 surfaced 4/5 runs that produced
/// 87-88 passing tests at the 600s killpoint but never emitted
/// `result: stop` in time — they had the work done but no chance
/// to declare it.
const DEFAULT_INACTIVITY_APPROACH_TEMPLATE: &str =
    "[darkmux-runtime] You've gone {elapsed}s of your {budget}s \
     inactivity budget without a proof-of-work signal (no successful \
     tool call, no compaction). The dispatch will be killed if no \
     progress lands soon. Wrap up: if your work is mostly done, emit \
     your final answer now. If you're truly stuck, escalate via \
     `BLOCKED: <reason>. Need decision on: <specifics>.`";

/// (#465) Default template for the test-cadence-drift signal —
/// fires when N CONSECUTIVE edits have hit the SAME FILE without an
/// intervening `bash` verification call. Placeholders `{path}` and
/// `{count}` substituted at injection.
///
/// Beat 54 N=5 surfaced that the prior "edits-since-last-bash COUNT"
/// detector mis-fired on productive multi-file work and missed
/// genuine drift. The redesign discriminates by REPETITION on a
/// single file — that pattern correlates with thrash-on-single-bug
/// behavior that should pause for verification.
const DEFAULT_TEST_CADENCE_DRIFT_TEMPLATE: &str =
    "[darkmux-runtime] You've edited `{path}` {count} times in a row \
     without running a verification command (bash). Repeated edits to \
     the same file without verification usually mean an earlier change \
     didn't land the way you expected. If your instructions name test \
     or lint commands, run them now. Otherwise re-read the file before \
     stacking another edit.";

/// (#2169) Default template for the malformed-tool-names signal —
/// fires ONCE per turn where one or more structured `tool_calls`
/// carried a `name` that isn't in the runtime's allowlist (Devstral 2
/// quoting its own generated code around LM Studio's Mistral
/// `[TOOL_CALLS]` marker is the observed cause; the runtime never
/// dispatches these). Placeholders `{count}` and `{tools}` (the
/// sorted, comma-joined list of real tool names) substituted at
/// injection.
const DEFAULT_MALFORMED_TOOL_NAMES_TEMPLATE: &str =
    "[darkmux-runtime] {count} tool call(s) in this turn carried names that are not \
     tools — they look like quoted code or the `[TOOL_CALLS]` marker, not a real tool \
     name. None were executed. Tools available: {tools}. Emit tool calls only through \
     the function-calling channel, never inside content or reasoning text.";

/// (#2169 merge-gate MUST FIX 1) Default template for the
/// tool-not-granted signal — the SIBLING of the malformed-tool-names
/// signal above, for the OTHER cause: the call named a REAL darkmux tool
/// that this dispatch's role simply was not granted. Distinct wording is
/// the point — telling a model "that looks like quoted code" when it
/// correctly named `bash` is false and does not correct the actual
/// mistake (calling a tool outside its granted set). Placeholders
/// `{count}`, `{offending}` (the sorted, comma-joined REAL tool name(s) it
/// called without a grant), and `{tools}` (the sorted, comma-joined list
/// of tools it DOES have) substituted at injection.
const DEFAULT_TOOL_NOT_GRANTED_TEMPLATE: &str =
    "[darkmux-runtime] {count} tool call(s) in this turn named a real tool this role is \
     not granted — {offending}. None were executed. Tools available to you: {tools}. \
     Use only the tools in that list.";

/// (#3839) The note a turn is retried with after the endpoint ended the
/// stream over the model's tool call (Genie 0.4.0 parses tool calls itself
/// and refuses a malformed one instead of returning it). Placeholder
/// `{message}` is the server's own error message, capped. NOT routed through
/// [`FeedbackInjector`]: like `STALL_NUDGE_MESSAGE` it is the recovery itself,
/// pushed right after the discarded call, so `DARKMUX_FEEDBACK_INJECTION`
/// does not remove it and no per-role template overrides it. Directive and
/// literal: it says what happened (the server rejected the call, nothing ran,
/// the response is gone) and what to do next, in terms a model knows from
/// function calling.
const ENDPOINT_REFUSED_TOOL_CALL_TEMPLATE: &str =
    "[darkmux-runtime] The server rejected the tool call in your previous response \
     with this error: \"{message}\". No tool was executed, and that response was \
     discarded. Make the tool call again through the function-calling channel: name \
     only a tool you were offered, and give no argument more than once.";

/// (#3839) The most characters of the server's message the note and the
/// trajectory quote. The messages Genie sends are 65 to 84 characters; the
/// cap keeps an endpoint that sends an error event up to the 1 MiB SSE line
/// limit (`MAX_SSE_LINE_BYTES`) from putting that much into the model's
/// context on every retry, while leaving room for a message that lists the
/// offered tools.
pub(crate) const MAX_QUOTED_REFUSAL_CHARS: usize = 500;

/// (#3839) The server's message as quoted: whole up to
/// [`MAX_QUOTED_REFUSAL_CHARS`], else cut at a character boundary and marked.
pub(crate) fn capped_refusal_message(message: &str) -> String {
    match message.char_indices().nth(MAX_QUOTED_REFUSAL_CHARS) {
        None => message.to_string(),
        Some((at, _)) => format!("{}…", &message[..at]),
    }
}

/// (#3839) The retry note for a refused tool call, quoting `message`.
pub(crate) fn endpoint_refused_tool_call_note(message: &str) -> String {
    ENDPOINT_REFUSED_TOOL_CALL_TEMPLATE.replace("{message}", &capped_refusal_message(message))
}

/// Per-dispatch state — queue of pending feedback messages to inject
/// at the top of the next loop iteration.
///
/// Construction reads `DARKMUX_FEEDBACK_INJECTION` once; when set to
/// `0`/`off`/`false`/`no`, `queue_*` is a no-op and `drain` returns
/// empty. Default (env var unset or any other value) is enabled.
///
/// (#457 Step 2) Accepts a per-role template override map at
/// construction. Keys are signal-kind names (`cycle_suspected`,
/// `tool_failure_cascade`); values are template strings with
/// `{placeholder}` substitution. Missing keys fall back to the
/// hardcoded defaults shipped in PR #455. Empty map = all defaults.
pub struct FeedbackInjector {
    pending: Vec<String>,
    /// (#457 Step 3) Parallel vec to `pending` — each queued message
    /// also pushes its signal-kind name here. Allows the trajectory
    /// event to discriminate per-kind instead of Step 1's combined
    /// `cycle_or_cascade` bucket. Drained alongside `pending`.
    pending_kinds: Vec<&'static str>,
    /// (#457 Step 3) Snapshot of the kinds from the most recent
    /// `drain()` call. Caller reads via `last_drained_kinds()`
    /// AFTER drain — pattern that keeps the existing
    /// `drain() -> Vec<Message>` signature stable across the API
    /// expansion.
    drained_kinds: Vec<&'static str>,
    enabled: bool,
    templates: BTreeMap<String, String>,
}

impl FeedbackInjector {
    pub fn new() -> Self {
        Self::with_templates(BTreeMap::new())
    }

    /// (#457 Step 2) Construct with per-role template overrides.
    /// The dispatcher serializes `Role.feedback_templates` to JSON
    /// and passes via `--feedback-templates-json` CLI flag; the
    /// runtime parses and supplies the map here. Keys with no
    /// matching producer (typos, future-only signal kinds) are
    /// stored but never looked up — harmless.
    pub fn with_templates(templates: BTreeMap<String, String>) -> Self {
        let enabled = std::env::var("DARKMUX_FEEDBACK_INJECTION")
            .map(|v| !matches!(v.as_str(), "0" | "off" | "false" | "no"))
            .unwrap_or(true);
        Self {
            pending: Vec::new(),
            pending_kinds: Vec::new(),
            drained_kinds: Vec::new(),
            enabled,
            templates,
        }
    }

    /// (#457 Step 3) Returns the signal-kind names that were drained
    /// by the most recent call to `drain()`. Caller reads after drain
    /// to populate the trajectory event's `signal_kinds` field with
    /// per-signal discrimination instead of Step 1's combined bucket.
    pub fn last_drained_kinds(&self) -> &[&'static str] {
        &self.drained_kinds
    }

    /// Resolve a template by signal-kind key — operator override
    /// wins; built-in default is the fallback. Substitution caller's
    /// responsibility (placeholder vocab differs per signal).
    fn template_for(&self, key: &str) -> &str {
        self.templates
            .get(key)
            .map(String::as_str)
            .unwrap_or_else(|| match key {
                "cycle_suspected" => DEFAULT_CYCLE_SUSPECTED_TEMPLATE,
                "tool_failure_cascade" => DEFAULT_TOOL_FAILURE_CASCADE_TEMPLATE,
                "post_compaction" => DEFAULT_POST_COMPACTION_TEMPLATE,
                "test_cadence_drift" => DEFAULT_TEST_CADENCE_DRIFT_TEMPLATE,
                "inactivity_approach" => DEFAULT_INACTIVITY_APPROACH_TEMPLATE,
                "reasoning_loop" => DEFAULT_REASONING_LOOP_TEMPLATE,
                "per_turn_cap_approach" => DEFAULT_PER_TURN_CAP_APPROACH_TEMPLATE,
                "malformed_tool_names" => DEFAULT_MALFORMED_TOOL_NAMES_TEMPLATE,
                "tool_not_granted" => DEFAULT_TOOL_NOT_GRANTED_TEMPLATE,
                _ => "",
            })
    }

    /// True if `DARKMUX_FEEDBACK_INJECTION` is enabled. Tests only; the
    /// loop runner relies on `drain()` returning empty when disabled.
    #[cfg(test)]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Queue a cycle-suspected feedback message. Called by the loop
    /// runner alongside the existing `eprintln!` + trajectory event
    /// when the cycle detector fires. The message will be injected
    /// into the model's next-turn prompt as a system-role message.
    ///
    /// Wording uses imperative verbs and concrete nouns ("regroup
    /// and change the strategy") rather than colloquial phrases
    /// ("try a different angle"). Words with ambiguous interpretation
    /// in technical contexts (angle, approach, lens) risk being read
    /// as domain references rather than figurative directives.
    ///
    /// Step-1 template is terse on purpose — one template serves
    /// every role until Step 2 ships per-role customization.
    pub fn queue_cycle_suspected(
        &mut self,
        tool_name: &str,
        count: usize,
        window_size: usize,
    ) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("cycle_suspected");
        let message = template
            .replace("{tool_name}", tool_name)
            .replace("{count}", &count.to_string())
            .replace("{window_size}", &window_size.to_string());
        self.pending.push(message);
        self.pending_kinds.push("cycle_suspected");
    }

    /// Queue a tool-failure-cascade feedback message. Called when the
    /// failure-rate detector fires (e.g., 3 failures of the same
    /// `(tool, args)` signature since it last succeeded).
    ///
    /// **Wording — directive and literal** (same doctrine as the
    /// cycle template). Imperative verbs ("re-read", "change",
    /// "stop") and concrete next actions. Beat 51 observed an
    /// `edit`-cascade where the operator-stale `old_string` was
    /// the root cause; calling out "re-read affected files" first
    /// targets that common case before listing the broader fallbacks.
    pub fn queue_tool_failure_cascade(
        &mut self,
        tool_name: &str,
        failure_count: usize,
        reason: &str,
    ) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("tool_failure_cascade");
        let message = template
            .replace("{tool_name}", tool_name)
            .replace("{count}", &failure_count.to_string())
            .replace("{reason}", reason);
        self.pending.push(message);
        self.pending_kinds.push("tool_failure_cascade");
    }

    /// (#457 Step 3) Queue a post-compaction nudge. Called by the
    /// loop runner immediately after a compaction event lands —
    /// model's working state was just compressed; the nudge orients
    /// it toward the smallest concrete next step rather than the
    /// Beat 45 retrace pattern (re-read everything to rebuild context).
    pub fn queue_post_compaction(&mut self, turn: u32) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("post_compaction");
        let message = template.replace("{turn}", &turn.to_string());
        self.pending.push(message);
        self.pending_kinds.push("post_compaction");
    }

    /// (#461) Queue a reasoning-loop nudge. Called by the loop runner
    /// when the reasoning-loop detector flags that the same
    /// normalized reasoning content has appeared `count` times in a
    /// sliding window of `window_size` recent turns. Sibling of
    /// `queue_cycle_suspected` — same shape applied to thinking
    /// instead of tools.
    pub fn queue_reasoning_loop(&mut self, count: usize, window_size: usize) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("reasoning_loop");
        let message = template
            .replace("{count}", &count.to_string())
            .replace("{window_size}", &window_size.to_string());
        self.pending.push(message);
        self.pending_kinds.push("reasoning_loop");
    }

    /// (#479) Queue a per-turn-cap-approach nudge. Called by the loop
    /// runner when the model hit `MAX_TOKENS_PER_CALL` on a turn AND
    /// at least one well-formed tool call survived the truncation.
    /// The runtime salvages the tool call(s); this nudge tells the
    /// model what happened so it can adjust pacing.
    ///
    /// Different from the empty-content + no-tool-calls stall (PR
    /// #441 / `STALL_NUDGE_MESSAGE`) — that case has nothing to
    /// salvage; this case has at least one tool call surviving.
    pub fn queue_per_turn_cap_approach(&mut self, completion_tokens: u32, cap: u32) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("per_turn_cap_approach");
        let message = template
            .replace("{completion_tokens}", &completion_tokens.to_string())
            .replace("{cap}", &cap.to_string());
        self.pending.push(message);
        self.pending_kinds.push("per_turn_cap_approach");
    }

    /// (#466) Queue an inactivity-approach soft warning. Called by
    /// the loop runner when the dispatch has gone `elapsed_secs`
    /// without a proof-of-work signal (compaction or tool.completed)
    /// AND the elapsed crossed the soft-warning threshold (75% of
    /// `budget_secs`).
    ///
    /// Edge-triggered upstream: the loop runner fires once per
    /// deadline window — each proof-of-work signal resets both the
    /// deadline AND the "already-warned" flag, so a long-running but
    /// productive dispatch may see the warning multiple times across
    /// its lifetime (once per stuck window between productive bursts).
    ///
    /// Hard kill (the 100% deadline) remains the host-side watchdog's
    /// responsibility; the soft warning is the runtime-side wrap-up
    /// chance that precedes it.
    pub fn queue_inactivity_approach(&mut self, elapsed_secs: u64, budget_secs: u64) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("inactivity_approach");
        let message = template
            .replace("{elapsed}", &elapsed_secs.to_string())
            .replace("{budget}", &budget_secs.to_string());
        self.pending.push(message);
        self.pending_kinds.push("inactivity_approach");
    }

    /// (#465) Queue a test-cadence-drift nudge. Called by the loop
    /// runner when N CONSECUTIVE edits hit the SAME `path` without an
    /// intervening `bash` tool call. Edge-triggered upstream: the
    /// loop runner fires once per threshold crossing, then resets its
    /// counter.
    ///
    /// Pre-#465 this took a count of "edits since last bash" across
    /// any files; that mis-fired on productive multi-file work (Beat
    /// 54 N=5). Same-file repetition is the discriminator that
    /// correlates with single-bug thrash patterns.
    pub fn queue_test_cadence_drift(&mut self, consecutive_count: u32, path: &str) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("test_cadence_drift");
        let message = template
            .replace("{count}", &consecutive_count.to_string())
            .replace("{path}", path);
        self.pending.push(message);
        self.pending_kinds.push("test_cadence_drift");
    }

    /// (#2169) Queue a malformed-tool-names nudge — ONE message per
    /// turn regardless of how many invalid-name calls the turn
    /// carried (`count` is coalesced upstream by the loop runner
    /// before this is called; this method never fires more than once
    /// per turn). `tools` is the pre-joined, sorted list of real tool
    /// names so the model has something concrete to call instead.
    pub fn queue_malformed_tool_names(&mut self, count: usize, tools: &str) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("malformed_tool_names");
        let message = template
            .replace("{count}", &count.to_string())
            .replace("{tools}", tools);
        self.pending.push(message);
        self.pending_kinds.push("malformed_tool_names");
    }

    /// (#2169 merge-gate MUST FIX 1) Queue a tool-not-granted nudge — the
    /// SIBLING of `queue_malformed_tool_names` above for the OTHER cause:
    /// the call named a real darkmux tool, just not one this role was
    /// granted. `offending` is the pre-joined, sorted, deduplicated list
    /// of the real tool name(s) it called without a grant; `tools` is the
    /// pre-joined, sorted list of tools it DOES have.
    pub fn queue_tool_not_granted(&mut self, count: usize, offending: &str, tools: &str) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("tool_not_granted");
        let message = template
            .replace("{count}", &count.to_string())
            .replace("{offending}", offending)
            .replace("{tools}", tools);
        self.pending.push(message);
        self.pending_kinds.push("tool_not_granted");
    }

    /// Number of pending messages waiting to be drained. Tests use
    /// this to verify queue state; loop runner uses `drain()`'s
    /// returned `Vec::len()` instead (cheaper than two calls).
    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Drain all pending messages, returning them as ready-to-append
    /// `Message::system()` instances. Resets the queue. Call at the
    /// top of each loop iteration; if the queue is empty, returns an
    /// empty Vec (no message injected, no work done).
    ///
    /// (#457 Step 3) Also moves `pending_kinds` into `drained_kinds`
    /// so the caller can read which signal kinds were drained via
    /// `last_drained_kinds()`. API for the existing `drain() -> Vec<Message>`
    /// caller surface unchanged.
    pub fn drain(&mut self) -> Vec<Message> {
        if !self.enabled {
            self.pending.clear();
            self.pending_kinds.clear();
            self.drained_kinds.clear();
            return Vec::new();
        }
        self.drained_kinds = std::mem::take(&mut self.pending_kinds);
        self.pending.drain(..).map(Message::system).collect()
    }
}

impl Default for FeedbackInjector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Env-var-mutating tests are marked `#[serial_test::serial]` per
    // the project convention (see `loop_runner.rs` tests). serial_test
    // serializes all `#[serial]` tests project-wide so the global env
    // var state isn't raced. Tests that don't mutate env vars don't
    // need the attribute.

    #[test]
    #[serial_test::serial]
    fn new_starts_with_empty_queue() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let f = FeedbackInjector::new();
        assert_eq!(f.pending_count(), 0);
        assert!(f.enabled());
    }

    #[test]
    #[serial_test::serial]
    fn queue_cycle_suspected_grows_queue() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_cycle_suspected("read", 3, 10);
        assert_eq!(f.pending_count(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn queue_tool_failure_cascade_grows_queue() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_tool_failure_cascade("edit", 3, "command not found");
        assert_eq!(f.pending_count(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn drain_returns_messages_and_clears_queue() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_cycle_suspected("read", 3, 10);
        f.queue_tool_failure_cascade("bash", 3, "command not found");
        let msgs = f.drain();
        assert_eq!(msgs.len(), 2);
        assert_eq!(f.pending_count(), 0);
        // Drained messages must be system-role for the model to read
        // them as runtime telemetry rather than user instruction.
        for m in &msgs {
            assert_eq!(m.role, "system", "feedback must inject as system role");
        }
    }

    #[test]
    #[serial_test::serial]
    fn drain_returns_empty_when_no_pending() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        let msgs = f.drain();
        assert!(msgs.is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn cycle_message_includes_tool_name_count_and_window() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_cycle_suspected("read", 5, 12);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("`read`"), "should name the tool: {content}");
        assert!(content.contains("5 times"), "should name the count: {content}");
        assert!(content.contains("12 turns"), "should name the window: {content}");
    }

    #[test]
    #[serial_test::serial]
    fn cycle_message_has_runtime_prefix() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_cycle_suspected("read", 3, 10);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(
            content.starts_with("[darkmux-runtime]"),
            "must prefix as runtime telemetry so the model recognizes the \
             message is not user input: {content}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn failure_message_includes_tool_name_and_count() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_tool_failure_cascade("edit", 3, "command not found");
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("`edit`"), "should name the tool: {content}");
        assert!(content.contains("3 times"), "should name the count: {content}");
    }

    #[test]
    #[serial_test::serial]
    fn disabled_via_env_var_makes_queue_noop() {
        std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "0");
        let mut f = FeedbackInjector::new();
        assert!(!f.enabled(), "env var `0` must disable");
        f.queue_cycle_suspected("read", 3, 10);
        f.queue_tool_failure_cascade("edit", 3, "command not found");
        assert_eq!(f.pending_count(), 0, "queuing must be no-op when disabled");
        let msgs = f.drain();
        assert!(msgs.is_empty(), "drain must be empty when disabled");
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
    }

    #[test]
    #[serial_test::serial]
    fn disabled_via_env_var_off() {
        std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "off");
        let f = FeedbackInjector::new();
        assert!(!f.enabled());
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
    }

    #[test]
    #[serial_test::serial]
    fn disabled_via_env_var_false() {
        std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "false");
        let f = FeedbackInjector::new();
        assert!(!f.enabled());
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
    }

    #[test]
    #[serial_test::serial]
    fn unrecognized_env_var_value_treats_as_enabled() {
        std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "yes-please");
        let f = FeedbackInjector::new();
        assert!(
            f.enabled(),
            "any non-disable-keyword value must keep the feature enabled \
             (defensive: an operator typo shouldn't silently disable the feature)"
        );
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
    }

    #[test]
    #[serial_test::serial]
    fn multiple_drains_independent() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_cycle_suspected("read", 3, 10);
        let first = f.drain();
        assert_eq!(first.len(), 1);
        // Second drain on an emptied injector is a no-op.
        let second = f.drain();
        assert!(second.is_empty());
        // After re-queue, drain works again — verifies the queue
        // isn't somehow permanently drained.
        f.queue_tool_failure_cascade("bash", 3, "command not found");
        let third = f.drain();
        assert_eq!(third.len(), 1);
    }

    // ─── (#465) test-cadence-drift v2: same-file repetition semantics ────

    #[test]
    #[serial_test::serial]
    fn cadence_drift_message_includes_path_and_count() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_test_cadence_drift(3, "/workspace/src/main.rs");
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(
            content.contains("`/workspace/src/main.rs`"),
            "must name the repeatedly-edited path so the model knows which file: {content}"
        );
        assert!(
            content.contains("3 times"),
            "must name the repeat count so the model has the right calibration: {content}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn cadence_drift_message_has_runtime_prefix() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_test_cadence_drift(3, "/workspace/x.rs");
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(
            content.starts_with("[darkmux-runtime]"),
            "runtime telemetry prefix is the boundary marker that tells the model \
             this is system-internal, not user input: {content}"
        );
    }

    // ─── (#461) reasoning-loop signal ────────────────────────────────

    #[test]
    #[serial_test::serial]
    fn reasoning_loop_message_includes_count_and_window() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_reasoning_loop(3, 10);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("3 times"), "must name count: {content}");
        assert!(content.contains("10 turns"), "must name window: {content}");
    }

    #[test]
    #[serial_test::serial]
    fn reasoning_loop_message_has_runtime_prefix() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_reasoning_loop(3, 10);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.starts_with("[darkmux-runtime]"), "{content}");
    }

    #[test]
    #[serial_test::serial]
    fn reasoning_loop_drain_kinds_discriminates_signal() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_reasoning_loop(3, 10);
        let _ = f.drain();
        assert_eq!(f.last_drained_kinds(), &["reasoning_loop"]);
    }

    #[test]
    #[serial_test::serial]
    fn reasoning_loop_is_noop_when_disabled_via_env_var() {
        std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "0");
        let mut f = FeedbackInjector::new();
        f.queue_reasoning_loop(3, 10);
        assert_eq!(f.pending_count(), 0);
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
    }

    #[test]
    #[serial_test::serial]
    fn reasoning_loop_per_role_override_substitutes_both_placeholders() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut templates = BTreeMap::new();
        templates.insert(
            "reasoning_loop".to_string(),
            "[darkmux-runtime] Override: reasoning repeated {count}/{window_size}.".to_string(),
        );
        let mut f = FeedbackInjector::with_templates(templates);
        f.queue_reasoning_loop(3, 10);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("3/10"), "{content}");
        assert!(content.starts_with("[darkmux-runtime] Override:"), "{content}");
    }

    // ─── (#479) per-turn-cap-approach salvage signal ────────────────

    #[test]
    #[serial_test::serial]
    fn per_turn_cap_message_includes_tokens_and_cap() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_per_turn_cap_approach(10000, 10000);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("10000/10000"), "must name tokens/cap: {content}");
    }

    #[test]
    #[serial_test::serial]
    fn per_turn_cap_message_has_runtime_prefix() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_per_turn_cap_approach(10000, 10000);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.starts_with("[darkmux-runtime]"), "{content}");
    }

    #[test]
    #[serial_test::serial]
    fn per_turn_cap_drain_kinds_discriminates_signal() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_per_turn_cap_approach(10000, 10000);
        let _ = f.drain();
        assert_eq!(f.last_drained_kinds(), &["per_turn_cap_approach"]);
    }

    #[test]
    #[serial_test::serial]
    fn per_turn_cap_is_noop_when_disabled_via_env_var() {
        std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "0");
        let mut f = FeedbackInjector::new();
        f.queue_per_turn_cap_approach(10000, 10000);
        assert_eq!(f.pending_count(), 0);
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
    }

    #[test]
    #[serial_test::serial]
    fn per_turn_cap_per_role_override_substitutes_both_placeholders() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut templates = BTreeMap::new();
        templates.insert(
            "per_turn_cap_approach".to_string(),
            "[darkmux-runtime] Override: {completion_tokens}/{cap} cap hit. Be concise.".to_string(),
        );
        let mut f = FeedbackInjector::with_templates(templates);
        f.queue_per_turn_cap_approach(9999, 10000);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("9999/10000"), "{content}");
        assert!(content.starts_with("[darkmux-runtime] Override:"), "{content}");
    }

    // ─── (#466) inactivity-approach soft warning ────────────────────

    #[test]
    #[serial_test::serial]
    fn inactivity_approach_message_includes_elapsed_and_budget() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_inactivity_approach(450, 600);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("450s"), "must name elapsed seconds: {content}");
        assert!(content.contains("600s"), "must name budget seconds: {content}");
    }

    #[test]
    #[serial_test::serial]
    fn inactivity_approach_message_has_runtime_prefix() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_inactivity_approach(450, 600);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(
            content.starts_with("[darkmux-runtime]"),
            "runtime telemetry prefix is the boundary marker: {content}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn inactivity_approach_drain_kinds_discriminates_signal() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_inactivity_approach(450, 600);
        let _ = f.drain();
        // Per-signal-kind discrimination so the trajectory event can
        // distinguish this from cycle / cascade / cadence-drift firings.
        assert_eq!(f.last_drained_kinds(), &["inactivity_approach"]);
    }

    #[test]
    #[serial_test::serial]
    fn inactivity_approach_is_noop_when_disabled_via_env_var() {
        // Per-signal invariant: every queue_* must respect the
        // operator's master disable. Documented at PR #473 review.
        std::env::set_var("DARKMUX_FEEDBACK_INJECTION", "0");
        let mut f = FeedbackInjector::new();
        f.queue_inactivity_approach(450, 600);
        assert_eq!(f.pending_count(), 0);
        let msgs = f.drain();
        assert!(msgs.is_empty());
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
    }

    #[test]
    #[serial_test::serial]
    fn inactivity_approach_two_queues_without_drain_both_land() {
        // FeedbackInjector is permissive by design — once-per-window
        // edge-trigger enforcement is the loop runner's job, not the
        // injector's. This test documents the contract: if the loop
        // runner ever fails to set its edge-trigger flag and calls
        // queue twice, BOTH queue. The model would see two stacked
        // warnings, which is recoverable but noisy.
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut f = FeedbackInjector::new();
        f.queue_inactivity_approach(450, 600);
        f.queue_inactivity_approach(460, 600);
        assert_eq!(f.pending_count(), 2);
        let msgs = f.drain();
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    #[serial_test::serial]
    fn inactivity_approach_per_role_override_substitutes_both_placeholders() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut templates = BTreeMap::new();
        templates.insert(
            "inactivity_approach".to_string(),
            "[darkmux-runtime] Override: {elapsed}/{budget}. Finish or escalate.".to_string(),
        );
        let mut f = FeedbackInjector::with_templates(templates);
        f.queue_inactivity_approach(450, 600);
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("450/600"), "{content}");
        assert!(content.starts_with("[darkmux-runtime] Override:"), "{content}");
    }

    #[test]
    #[serial_test::serial]
    fn cadence_drift_per_role_override_substitutes_both_placeholders() {
        std::env::remove_var("DARKMUX_FEEDBACK_INJECTION");
        let mut templates = BTreeMap::new();
        templates.insert(
            "test_cadence_drift".to_string(),
            "[darkmux-runtime] Override: {path} edited {count} times. \
             Stop and verify before editing again."
                .to_string(),
        );
        let mut f = FeedbackInjector::with_templates(templates);
        f.queue_test_cadence_drift(4, "/workspace/lib.rs");
        let msgs = f.drain();
        let content = msgs[0].content.as_ref().expect("system message has content");
        assert!(content.contains("/workspace/lib.rs"), "{content}");
        assert!(content.contains("4 times"), "{content}");
        assert!(content.starts_with("[darkmux-runtime] Override:"), "{content}");
    }

    /// (#3839) The note a turn is retried with after the endpoint refused the
    /// model's tool call. Model-facing text: pinned byte for byte, so a
    /// wording change is a reviewed golden change, never a drift.
    #[test]
    fn the_endpoint_refusal_note_is_pinned() {
        let note = endpoint_refused_tool_call_note(
            "The model produced a malformed tool call: parameter 'offset' appears more than once",
        );
        assert_eq!(
            note,
            "[darkmux-runtime] The server rejected the tool call in your previous response \
             with this error: \"The model produced a malformed tool call: parameter 'offset' \
             appears more than once\". No tool was executed, and that response was discarded. \
             Make the tool call again through the function-calling channel: name only a tool \
             you were offered, and give no argument more than once."
        );
    }

    /// (#3839) The server's message is quoted whole up to the cap, and cut
    /// at a character boundary past it, marked as cut.
    #[test]
    fn the_quoted_refusal_is_capped_at_a_character_boundary() {
        let short = "The model called 'read_file' which is not among the offered tools";
        assert_eq!(capped_refusal_message(short), short);
        let exact = "é".repeat(MAX_QUOTED_REFUSAL_CHARS);
        assert_eq!(capped_refusal_message(&exact), exact, "at the cap nothing is cut");
        let long = format!("{exact}tail");
        let capped = capped_refusal_message(&long);
        assert_eq!(capped, format!("{exact}…"));
        assert!(endpoint_refused_tool_call_note(&long).contains(&format!("{exact}…\".")));
    }
}
