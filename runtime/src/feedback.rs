//! Runtime signals injected into the model's next turn as `[darkmux-runtime]` system
//! messages, disabled by `DARKMUX_FEEDBACK_INJECTION`: #454; per-role templates: #457.

use crate::lmstudio::Message;
use std::collections::BTreeMap;

/// Placeholders `{tool_name}`, `{count}`, `{window_size}`.
const DEFAULT_CYCLE_SUSPECTED_TEMPLATE: &str =
    "[darkmux-runtime] You've called `{tool_name}` {count} times in \
     {window_size} turns with the same arguments. Regroup and \
     change the strategy. If no productive next step is available, \
     stop and summarize what you have so the operator can review.";

/// Placeholders `{tool_name}`, `{count}`.
const DEFAULT_TOOL_FAILURE_CASCADE_TEMPLATE: &str =
    "[darkmux-runtime] `{tool_name}` could not run {count} times in a \
     row: {reason}. This is the tool or its environment failing, not the \
     work you asked it to do. Check the command and the environment — an \
     interpreter or binary that is missing, a path that does not exist, a \
     command that never completes. If the tool is wrong for the next step, \
     switch tools. If none of those apply, stop and summarize what you have \
     so the operator can review.";

/// Placeholder `{turn}`. Why re-orient to the smallest next step after a compaction: #457.
const DEFAULT_POST_COMPACTION_TEMPLATE: &str =
    "[darkmux-runtime] Working memory was just compressed (compaction \
     fired after turn {turn}). Re-orient: identify the smallest \
     concrete next step toward the goal, and do that. Do not re-read \
     files you already have summarized state for; the summary is \
     load-bearing.";

/// Placeholders `{count}`, `{window_size}`: #461.
const DEFAULT_REASONING_LOOP_TEMPLATE: &str =
    "[darkmux-runtime] You've revisited the same line of reasoning \
     {count} times in {window_size} turns. The prior attempts at this \
     line did not change the situation; another pass will not either. \
     Commit to a different approach. If no productive next step is \
     available, stop and summarize what you have so the user can review.";

/// A turn hit the cap and a well-formed tool call survived: #479.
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

/// Placeholders `{elapsed}`, `{budget}`; a chance to wrap up before the hard kill: #466.
const DEFAULT_INACTIVITY_APPROACH_TEMPLATE: &str =
    "[darkmux-runtime] You've gone {elapsed}s of your {budget}s \
     inactivity budget without a proof-of-work signal (no successful \
     tool call, no compaction). The dispatch will be killed if no \
     progress lands soon. Wrap up: if your work is mostly done, emit \
     your final answer now. If you're truly stuck, escalate via \
     `BLOCKED: <reason>. Need decision on: <specifics>.`";

/// Placeholders `{path}`, `{count}`. Why same-file repetition: #465.
const DEFAULT_TEST_CADENCE_DRIFT_TEMPLATE: &str =
    "[darkmux-runtime] You've edited `{path}` {count} times in a row \
     without running a verification command (bash). Repeated edits to \
     the same file without verification usually mean an earlier change \
     didn't land the way you expected. If your instructions name test \
     or lint commands, run them now. Otherwise re-read the file before \
     stacking another edit.";

/// A structured call named a tool outside the allowlist. Placeholders `{count}`,
/// `{tools}`: #2169.
const DEFAULT_MALFORMED_TOOL_NAMES_TEMPLATE: &str =
    "[darkmux-runtime] {count} tool call(s) in this turn carried names that are not \
     tools — they look like quoted code or the `[TOOL_CALLS]` marker, not a real tool \
     name. None were executed. Tools available: {tools}. Emit tool calls only through \
     the function-calling channel, never inside content or reasoning text.";

/// A real tool this role was not granted, worded apart from the malformed case.
/// Placeholders `{count}`, `{offending}`, `{tools}`: #2169.
const DEFAULT_TOOL_NOT_GRANTED_TEMPLATE: &str =
    "[darkmux-runtime] {count} tool call(s) in this turn named a real tool this role is \
     not granted — {offending}. None were executed. Tools available to you: {tools}. \
     Use only the tools in that list.";

/// The retry note after the endpoint refused the model's tool call. The recovery
/// itself, so never routed through [`FeedbackInjector`]: #3839.
const ENDPOINT_REFUSED_TOOL_CALL_TEMPLATE: &str =
    "[darkmux-runtime] The server rejected the tool call in your previous response \
     with this error: \"{message}\". No tool was executed, and that response was \
     discarded. Make the tool call again through the function-calling channel: name \
     only a tool you were offered, and give no argument more than once.";

/// Genie's messages are 65 to 84 characters; the cap keeps a 1 MiB error event out of
/// the model's context on every retry: #3839.
pub(crate) const MAX_QUOTED_REFUSAL_CHARS: usize = 500;

/// (#3839) The server's message as quoted: whole up to
/// [`MAX_QUOTED_REFUSAL_CHARS`], else cut at a character boundary and marked.
pub(crate) fn capped_refusal_message(message: &str) -> String {
    match message.char_indices().nth(MAX_QUOTED_REFUSAL_CHARS) {
        None => message.to_string(),
        Some((at, _)) => format!("{}…", &message[..at]),
    }
}

pub(crate) fn endpoint_refused_tool_call_note(message: &str) -> String {
    ENDPOINT_REFUSED_TOOL_CALL_TEMPLATE.replace("{message}", &capped_refusal_message(message))
}

/// `DARKMUX_FEEDBACK_INJECTION=0|off|false|no` disables it; per-role templates override
/// the defaults by signal kind: #457.
pub struct FeedbackInjector {
    pending: Vec<String>,
    /// Each queued message's signal kind, for the trajectory event: #457.
    pending_kinds: Vec<&'static str>,
    /// The kinds the last `drain()` returned.
    drained_kinds: Vec<&'static str>,
    enabled: bool,
    templates: BTreeMap<String, String>,
}

impl FeedbackInjector {
    pub fn new() -> Self {
        Self::with_templates(BTreeMap::new())
    }

    /// Keys with no producer are stored and never looked up.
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

    pub fn last_drained_kinds(&self) -> &[&'static str] {
        &self.drained_kinds
    }

    /// An operator override wins over the built-in default.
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

    /// Tests only; the loop relies on `drain()` returning empty when disabled.
    #[cfg(test)]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// What a detector's stderr line says it did to the run: #3766.
    pub fn effect(&self) -> &'static str {
        if self.enabled {
            "A nudge is queued for the model's next turn."
        } else {
            "The model is not told: feedback injection is off."
        }
    }

    /// Directive and literal wording, per `templates/builtin/CLAUDE.md`.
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

    /// Why "re-read affected files" comes first: #3894.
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

    pub fn queue_post_compaction(&mut self, turn: u32) {
        if !self.enabled {
            return;
        }
        let template = self.template_for("post_compaction");
        let message = template.replace("{turn}", &turn.to_string());
        self.pending.push(message);
        self.pending_kinds.push("post_compaction");
    }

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

    /// Unlike the stall nudge, this case has a tool call to salvage: #479.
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

    /// Edge-triggered by the loop, once per stuck window; the hard kill stays the host's: #466.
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

    /// One message per turn; the loop coalesces `count`: #2169.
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

    /// `offending`: the real tools called without a grant; `tools`: the ones it has: #2169.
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

    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Resets the queue and records the drained kinds for `last_drained_kinds()`.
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

    // Env-mutating tests are `#[serial_test::serial]`.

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
        // System role, so the model reads it as runtime telemetry.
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
        assert_eq!(f.effect(), "A nudge is queued for the model's next turn.");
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
        assert_eq!(f.effect(), "The model is not told: feedback injection is off.");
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
        f.queue_tool_failure_cascade("bash", 3, "command not found");
        let third = f.drain();
        assert_eq!(third.len(), 1);
    }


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
        assert_eq!(f.last_drained_kinds(), &["inactivity_approach"]);
    }

    #[test]
    #[serial_test::serial]
    fn inactivity_approach_is_noop_when_disabled_via_env_var() {
        // Every queue_* respects the master disable.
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
        // The injector is permissive; edge-triggering is the loop's job.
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

    /// Model-facing text, pinned byte for byte: #3839.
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
