//! Flags one `(tool, args)` signature that keeps failing to run, warn-only: #419;
//! keyed per signature: #484.

use std::collections::{HashMap, HashSet};

/// Default threshold — failures of one `(tool, args)` signature before warning.
pub const DEFAULT_WARN_THRESHOLD: u32 = 3;

/// Warn-only, no bail: #419.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureCascadeSignal {
    /// Edge-triggered; re-arms when that signature next succeeds.
    Suspected {
        tool_name: String,
        failure_count: u32,
        /// Why it could not run, quoted by the nudge: #2008.
        reason: String,
    },
}

/// Failures of a signature since it last succeeded, not consecutive across tools: #419.
#[derive(Debug)]
pub struct FailureRateDetector {
    counters: HashMap<String, u32>,
    threshold: u32,
    /// Cleared on that signature's success, so a re-emerging cascade fires again.
    warned: HashSet<String>,
}

impl FailureRateDetector {
    pub fn new() -> Self {
        Self::with_threshold(DEFAULT_WARN_THRESHOLD)
    }

    pub fn with_threshold(threshold: u32) -> Self {
        Self {
            counters: HashMap::new(),
            threshold,
            warned: HashSet::new(),
        }
    }

    /// `Some` only on the edge where this signature first crosses the threshold. Keyed on
    /// canonical args, so distinct commands are distinct signatures: #484.
    pub fn record(
        &mut self,
        tool_name: &str,
        raw_args: &str,
        result: &str,
    ) -> Option<FailureCascadeSignal> {
        let sig = signature(tool_name, raw_args);
        // Only a broken instrument cascades; a command that ran and reported non-zero
        // is the cycle detector's: #2008.
        if !classify_outcome(tool_name, result).tool_worked() {
            let count = self.counters.entry(sig.clone()).or_insert(0);
            *count += 1;
            let count_now = *count;
            if count_now >= self.threshold && !self.warned.contains(&sig) {
                self.warned.insert(sig);
                let reason = match classify_outcome(tool_name, result) {
                    ToolOutcome::Failed { reason } => reason,
                    // Unreachable (only `Failed` gets here); total rather than a panic.
                    _ => "the tool did not complete".to_string(),
                };
                return Some(FailureCascadeSignal::Suspected {
                    tool_name: tool_name.to_string(),
                    failure_count: count_now,
                    reason,
                });
            }
            None
        } else {
            self.counters.remove(&sig);
            self.warned.remove(&sig);
            None
        }
    }
}

impl Default for FailureRateDetector {
    fn default() -> Self {
        Self::new()
    }
}

/// The cycle detector's canonical args, so both detectors agree on "the same call": #484.
fn signature(tool_name: &str, raw_args: &str) -> String {
    format!(
        "{tool_name}|{}",
        crate::cycle_detector::canonical_args(tool_name, raw_args)
    )
}

/// Ran and succeeded, ran and reported non-zero, or never ran: #2008.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutcome {
    /// Ran, reported success. `bash` exit 0, or any other tool's `Ok`.
    Ok,
    /// Ran and reported non-zero (a red test, `grep` with no matches): work, never a cascade.
    Reported { exit_code: i32 },
    /// Did not run or could not complete (127/126, a load failure, a timeout).
    Failed { reason: String },
}

impl ToolOutcome {
    /// True for `Ok` and `Reported`: what the record's `ok` field means.
    pub fn tool_worked(&self) -> bool {
        !matches!(self, Self::Failed { .. })
    }

    pub fn kind(&self) -> darkmux_trajectory::ToolOutcomeKind {
        match self {
            Self::Ok => darkmux_trajectory::ToolOutcomeKind::Ok,
            Self::Reported { .. } => darkmux_trajectory::ToolOutcomeKind::Reported,
            Self::Failed { .. } => darkmux_trajectory::ToolOutcomeKind::Failed,
        }
    }
}

/// Non-bash tools fail through `Err`, so a tool that returns `Ok(error text)` must add
/// its prefix here. Why the timeout branch is needed: #2008, #905.
pub fn classify_outcome(tool_name: &str, result: &str) -> ToolOutcome {
    let generic_marker = format!("tool '{tool_name}' returned error:");
    if result.starts_with(&generic_marker) {
        return ToolOutcome::Failed { reason: "the tool returned an error".to_string() };
    }
    let unknown_marker = format!("tool '{tool_name}' is not available");
    if result.starts_with(&unknown_marker) {
        return ToolOutcome::Failed { reason: "no such tool".to_string() };
    }

    // `create_finding` never returns `Err`, so its refusal text is classified here: #1959.
    if tool_name == "create_finding" && (result.starts_with("REJECTED:") || result.starts_with("NOT RECORDED")) {
        return ToolOutcome::Failed { reason: "the finding's citation did not verify".to_string() };
    }
    // The same for `create_mod`: #2265.
    if tool_name == "create_mod" && (result.starts_with("REJECTED:") || result.starts_with("NOT RECORDED")) {
        return ToolOutcome::Failed { reason: "the mod was refused and recorded nothing".to_string() };
    }
    if let Some(outcome) = classify_refused_write(tool_name, result) {
        return outcome;
    }

    if tool_name == "bash" {
        if let Some(rest) = result.strip_prefix("exit: ") {
            let code_token = rest.split_whitespace().next().unwrap_or("");
            let code: i32 = code_token.parse().unwrap_or(-1);
            if code == 0 {
                return ToolOutcome::Ok;
            }
            if rest.lines().next().unwrap_or("").contains("(TIMED OUT") {
                return ToolOutcome::Failed {
                    reason: "the command timed out before completing".to_string(),
                };
            }
            if let Some(reason) = classify_failed_to_run(tool_name, result) {
                return ToolOutcome::Failed { reason: reason.to_string() };
            }
            return ToolOutcome::Reported { exit_code: code };
        }
    }
    ToolOutcome::Ok
}

/// `write`/`edit` refuse an echoed `read` prefix with Ok text; the file was not changed.
fn classify_refused_write(tool_name: &str, result: &str) -> Option<ToolOutcome> {
    if tool_name == "write" && result.starts_with("NOT WRITTEN") {
        return Some(ToolOutcome::Failed {
            reason: "the write was refused and the file was not changed".to_string(),
        });
    }
    if tool_name == "edit" && result.starts_with("NOT EDITED") {
        return Some(ToolOutcome::Failed {
            reason: "the edit was refused and the file was not changed".to_string(),
        });
    }
    None
}

/// A command that never ran, as distinct from one that exited non-zero: a soft signal
/// surfaced for review, never acted on: #799.
pub fn classify_failed_to_run(tool_name: &str, result: &str) -> Option<&'static str> {
    if tool_name != "bash" {
        return None;
    }
    let rest = result.strip_prefix("exit: ")?;
    let code = rest.split_whitespace().next().unwrap_or("");
    // Exit 0 ran by definition, so a stderr mention of a load failure is moot: #974.
    if code == "0" {
        return None;
    }
    if code == "127" {
        return Some("command not found (exit 127) — the verifier never ran");
    }
    if code == "126" {
        return Some("command not executable (exit 126) — the verifier never ran");
    }
    // Only the last stderr segment. Bare "command not found" is app-reachable, so exit
    // 127 alone catches the shell case.
    let stderr = result.rsplit("--- stderr ---").next().unwrap_or("");
    const LOAD_FAILURE_MARKERS: &[&str] = &[
        "Failed to load native binding",
        "Cannot find native binding",
        "error while loading shared libraries",
    ];
    for m in LOAD_FAILURE_MARKERS {
        if stderr.contains(m) {
            return Some("toolchain failed to load — the verifier could not run");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn failure_when_generic_dispatch_error() {
        let r = "tool 'read' returned error: path traversal rejected";
        assert!(!classify_outcome("read", r).tool_worked());
    }

    fn bash(exit: &str, stderr: &str) -> String {
        format!("exit: {exit}\n--- stdout ---\n\n--- stderr ---\n{stderr}")
    }

    #[test]
    fn failed_to_run_on_command_not_found() {
        assert!(classify_failed_to_run("bash", &bash("127", "tsc: not found")).is_some());
    }

    #[test]
    fn failed_to_run_on_not_executable() {
        assert!(classify_failed_to_run("bash", &bash("126", "")).is_some());
    }

    #[test]
    fn ran_and_failed_is_not_failed_to_run() {
        // Exit 1 ran and found a real failure.
        assert!(classify_failed_to_run("bash", &bash("1", "3 type errors")).is_none());
        assert!(classify_failed_to_run("bash", &bash("2", "test failures")).is_none());
    }

    #[test]
    fn passing_run_is_not_failed_to_run() {
        assert!(classify_failed_to_run("bash", &bash("0", "")).is_none());
    }

    #[test]
    fn passing_run_with_load_phrase_in_stderr_is_none() {
        // Exit 0 ran: a stderr mention must not flag it (#974).
        let r = bash("0", "optional tool foo: command not found, skipping");
        assert!(classify_failed_to_run("bash", &r).is_none());
    }

    #[test]
    fn failed_to_run_on_native_binding_load_failure() {
        // The #799 dogfood case: swc's native binding could not load.
        let r = bash("1", "Error: Failed to load native binding\n  at Object..");
        assert!(classify_failed_to_run("bash", &r).is_some());
    }

    #[test]
    fn failed_to_run_on_shared_library_load_failure() {
        let r = bash("127", "error while loading shared libraries: libfoo.so");
        assert!(classify_failed_to_run("bash", &r).is_some());
    }

    #[test]
    fn ambiguous_app_error_not_overflagged() {
        // An app-level message not in the curated list is not flagged.
        let r = bash("1", "AssertionError: expected 5 got 4");
        assert!(classify_failed_to_run("bash", &r).is_none());
    }

    #[test]
    fn non_bash_tool_never_failed_to_run() {
        assert!(classify_failed_to_run("read", "exit: 127\n").is_none());
    }

    #[test]
    fn failure_when_unknown_tool_dispatch() {
        let r = "tool 'wibble' is not available in this runtime. known tools: echo, bash, ...";
        assert!(!classify_outcome("wibble", r).tool_worked());
    }


    #[test]
    fn create_finding_rejected_citation_is_failed() {
        let r = "REJECTED: `evidence` was empty. Copy the source line verbatim \
                  from the file and call again. This did not count against your budget.";
        assert!(matches!(classify_outcome("create_finding", r), ToolOutcome::Failed { .. }));
        assert!(!classify_outcome("create_finding", r).tool_worked());
    }

    #[test]
    fn create_finding_not_recorded_malformed_args_is_failed() {
        let r = "NOT RECORDED — I could not read those arguments. This tool takes exactly \
                  these five keys: ...";
        assert!(matches!(classify_outcome("create_finding", r), ToolOutcome::Failed { .. }));
    }

    #[test]
    fn create_finding_recorded_is_ok() {
        let r = "Recorded. 3 finding(s) so far, 37 remaining in this run's budget. \
                  Continue examining the scope; report the next one when you find it.";
        assert_eq!(classify_outcome("create_finding", r), ToolOutcome::Ok);
        assert!(classify_outcome("create_finding", r).tool_worked());
    }

    /// The prefix check is exact and scoped to the tool: #1959, #2265.
    #[test]
    fn create_mod_not_recorded_is_failed_and_recorded_is_ok() {
        let refused = "NOT RECORDED — `kit` is required and must not be empty. \
                       Nothing was recorded.";
        assert!(matches!(classify_outcome("create_mod", refused), ToolOutcome::Failed { .. }));
        assert!(!classify_outcome("create_mod", refused).tool_worked());
        let ok = "Recorded mod 2. Continue with the work you were asked to do.";
        assert_eq!(classify_outcome("create_mod", ok), ToolOutcome::Ok);
        assert!(classify_outcome("create_mod", ok).tool_worked());
        // Scoped to this tool name.
        assert_eq!(classify_outcome("bash", "NOT RECORDED — whatever"), ToolOutcome::Ok);
    }

    /// A refused write or edit failed; a real one, and the same words from another tool, stay Ok.
    #[test]
    fn a_refused_write_or_edit_is_failed() {
        let write = "NOT WRITTEN — `content` still carries `read`'s `N: ` line-number prefix on every line. \
                     The prefix is not part of the file; remove it from each line and call `write` again. \
                     The file was not changed. If the numbers belong in the file, call `write` with an empty \
                     `content`, then call this `write` again.";
        assert!(matches!(classify_outcome("write", write), ToolOutcome::Failed { .. }));
        assert!(!classify_outcome("write", write).tool_worked());
        let edit = "NOT EDITED — an `old_string`/`new_string` still carries `read`'s `N: ` line-number prefix on every line. \
                    The prefix is not part of the file; remove it and call `edit` again. The file was not changed.";
        assert!(matches!(classify_outcome("edit", edit), ToolOutcome::Failed { .. }));
        assert!(!classify_outcome("edit", edit).tool_worked());
        assert_eq!(classify_outcome("write", "Wrote 12 bytes to /workspace/a.rs"), ToolOutcome::Ok);
        assert_eq!(classify_outcome("bash", write), ToolOutcome::Ok);
        assert_eq!(
            classify_outcome("edit", "Edited /workspace/a.rs (1 edit applied; 1 replacement total)"),
            ToolOutcome::Ok
        );
        assert_eq!(classify_outcome("bash", edit), ToolOutcome::Ok);
    }

    #[test]
    fn create_finding_classification_is_scoped_to_this_tool_name() {
        let r = "REJECTED: `evidence` was empty.";
        assert_eq!(classify_outcome("some-other-tool", r), ToolOutcome::Ok);
    }

    #[test]
    fn a_bare_nonzero_exit_is_reported_and_the_tool_still_worked() {
        // Inverted deliberately: an exit 1 with no never-ran marker ran (#2008).
        let r = "exit: 1\n--- stdout ---\nfoo\n--- stderr ---\nbar";
        assert_eq!(classify_outcome("bash", r), ToolOutcome::Reported { exit_code: 1 });
        assert!(
            classify_outcome("bash", r).tool_worked(),
            "the tool ran and produced output — that is work"
        );
    }

    #[test]
    fn failure_when_bash_exit_124_timeout() {
        let r = "exit: 124 (TIMED OUT after 30s)\n--- stdout ---\n\n--- stderr ---\n";
        assert!(!classify_outcome("bash", r).tool_worked());
    }

    #[test]
    fn success_when_bash_exit_zero() {
        let r = "exit: 0\n--- stdout ---\nhello\n--- stderr ---\n";
        assert!(classify_outcome("bash", r).tool_worked());
    }

    #[test]
    fn success_when_read_returns_file_content() {
        let r = "     1\tfn main() {\n     2\t    println!(\"hi\");\n     3\t}\n";
        assert!(classify_outcome("read", r).tool_worked());
    }

    #[test]
    fn success_when_search_returns_matches() {
        let r = "src/main.rs:1:fn main() {\nsrc/main.rs:2:    println!(\"hi\");\n";
        assert!(classify_outcome("search", r).tool_worked());
    }

    #[test]
    fn success_when_search_returns_empty_no_matches() {
        // No matches is not a failure.
        let r = "no matches\n";
        assert!(classify_outcome("search", r).tool_worked());
    }

    #[test]
    fn unrelated_text_starting_with_exit_for_non_bash_tool_is_not_failure() {
        // Only bash uses the `exit: N` convention.
        let r = "exit: 42 — this is fine, just a string in the file";
        assert!(classify_outcome("read", r).tool_worked());
    }


    fn err_for(tool: &str) -> String {
        format!("tool '{tool}' returned error: synthetic failure for test")
    }

    fn ok_for(tool: &str) -> String {
        match tool {
            "bash" => "exit: 0\n--- stdout ---\nok\n--- stderr ---\n".to_string(),
            _ => "fake successful result".to_string(),
        }
    }

    fn bash_args(cmd: &str) -> String {
        format!(r#"{{"command":"{cmd}"}}"#)
    }
    fn read_args(path: &str) -> String {
        format!(r#"{{"path":"{path}"}}"#)
    }

    #[test]
    fn detector_does_not_fire_under_threshold() {
        let mut d = FailureRateDetector::with_threshold(3);
        assert!(d.record("bash", &bash_args("gcc x.c"), &err_for("bash")).is_none());
        assert!(d.record("bash", &bash_args("gcc x.c"), &err_for("bash")).is_none());
    }

    #[test]
    fn detector_fires_on_third_consecutive_failure() {
        // The #419 case: the same command failing repeatedly.
        let mut d = FailureRateDetector::with_threshold(3);
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        let signal = d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        let Some(FailureCascadeSignal::Suspected { tool_name, failure_count, .. }) = signal else {
            panic!("expected Suspected, got {signal:?}");
        };
        assert_eq!(tool_name, "bash");
        assert_eq!(failure_count, 3);
    }

    #[test]
    fn detector_does_not_fire_on_distinct_bash_commands() {
        // #484: distinct commands each failing once is diagnosis, not a cascade.
        let mut d = FailureRateDetector::with_threshold(3);
        assert!(d.record("bash", &bash_args("npm test fileA"), &err_for("bash")).is_none());
        assert!(d.record("bash", &bash_args("npm test fileB"), &err_for("bash")).is_none());
        assert!(d.record("bash", &bash_args("npm test fileC"), &err_for("bash")).is_none());
        // A fourth distinct command still doesn't cascade.
        assert!(d.record("bash", &bash_args("npm test fileD"), &err_for("bash")).is_none());
    }

    #[test]
    fn detector_edge_triggers_does_not_warn_repeatedly() {
        let mut d = FailureRateDetector::with_threshold(3);
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        let first = d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        assert!(first.is_some());
        // Same signature continuing to fail → silent (already warned)
        assert!(d.record("bash", &bash_args("gcc x.c"), &err_for("bash")).is_none());
        assert!(d.record("bash", &bash_args("gcc x.c"), &err_for("bash")).is_none());
    }

    #[test]
    fn detector_resets_counter_and_warn_on_success() {
        let mut d = FailureRateDetector::with_threshold(3);
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        let first = d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        assert!(first.is_some());
        // Success of the same signature resets — next cascade re-fires.
        d.record("bash", &bash_args("gcc x.c"), &ok_for("bash"));
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        let re_fire = d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        assert!(re_fire.is_some(), "detector must re-arm after a success");
    }

    #[test]
    fn detector_isolates_per_tool() {
        // Only bash's counter grows.
        let mut d = FailureRateDetector::with_threshold(3);
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("read", &read_args("/x.ts"), &ok_for("read"));
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("read", &read_args("/x.ts"), &ok_for("read"));
        let signal = d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        let Some(FailureCascadeSignal::Suspected { tool_name, .. }) = signal else {
            panic!("expected bash cascade, got {signal:?}");
        };
        assert_eq!(tool_name, "bash");
    }

    #[test]
    fn detector_fires_for_each_tool_independently() {
        let mut d = FailureRateDetector::with_threshold(3);
        // Three bash failures of the same command → fire for bash
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        let bash_fire = d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        assert!(matches!(bash_fire, Some(FailureCascadeSignal::Suspected { ref tool_name, .. }) if tool_name == "bash"));

        // Three read failures of the same path → fire for read independently
        d.record("read", &read_args("/x.ts"), &err_for("read"));
        d.record("read", &read_args("/x.ts"), &err_for("read"));
        let read_fire = d.record("read", &read_args("/x.ts"), &err_for("read"));
        assert!(matches!(read_fire, Some(FailureCascadeSignal::Suspected { ref tool_name, .. }) if tool_name == "read"));
    }

    #[test]
    fn detector_intermittent_failures_dont_accumulate_across_successes() {
        // The counter resets on success.
        let mut d = FailureRateDetector::with_threshold(3);
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("bash", &bash_args("gcc x.c"), &ok_for("bash"));    // resets
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        d.record("bash", &bash_args("gcc x.c"), &err_for("bash"));
        // Only 2 consecutive failures since the last success.
        assert!(d.record("bash", &bash_args("gcc x.c"), &ok_for("bash")).is_none(), "intermittent should not trip");
    }

    #[test]
    fn red_tests_never_cascade_however_many_times_they_run() {
        // #2008: failing tests must not fire a cascade.
        let mut d = FailureRateDetector::with_threshold(3);
        let red = "exit: 1\n--- stdout ---\nTests: 2 failed, 86 passed\n--- stderr ---\n";
        for _ in 0..6 {
            assert!(
                d.record("bash", &bash_args("npm test"), red).is_none(),
                "a red test must never cascade — the tool is working"
            );
        }
    }

    #[test]
    fn genuine_failures_still_cascade() {
        // The other half: the detector's founding case must survive the fix.
        let mut d = FailureRateDetector::with_threshold(3);
        let missing = "exit: 127\n--- stdout ---\n--- stderr ---\nbash: gcc: command not found\n";
        d.record("bash", &bash_args("gcc x.c"), missing);
        d.record("bash", &bash_args("gcc x.c"), missing);
        assert!(
            d.record("bash", &bash_args("gcc x.c"), missing).is_some(),
            "a command that never ran must still cascade"
        );
    }

    #[test]
    fn a_red_test_is_reported_not_failed() {
        // #2008: a red test is the tool doing its job.
        let red = "exit: 1\n--- stdout ---\nTests: 2 failed, 86 passed\n--- stderr ---\n";
        assert_eq!(
            classify_outcome("bash", red),
            ToolOutcome::Reported { exit_code: 1 },
            "a command that ran and reported non-zero is Reported, never Failed"
        );
        assert!(
            classify_outcome("bash", red).tool_worked(),
            "the TOOL worked — this is what the `ok` field has always documented itself as meaning"
        );
    }

    #[test]
    fn a_command_that_never_ran_is_failed() {
        // Exit 127 stays Failed: the detector's founding case.
        let missing = "exit: 127\n--- stdout ---\n--- stderr ---\nbash: gcc: command not found\n";
        let out = classify_outcome("bash", missing);
        assert!(matches!(out, ToolOutcome::Failed { .. }), "got {out:?}");
        assert!(!out.tool_worked());
    }

    #[test]
    fn a_timeout_is_failed_not_reported() {
        // `classify_failed_to_run` returns None for 124, so the timeout branch is separate.
        let timed_out = "exit: 124 (TIMED OUT after 30s)\n--- stdout ---\n\n--- stderr ---\n";
        let out = classify_outcome("bash", timed_out);
        assert!(
            matches!(out, ToolOutcome::Failed { .. }),
            "a timed-out command did not complete: {out:?}"
        );
        assert!(
            classify_failed_to_run("bash", timed_out).is_none(),
            "guard: if classify_failed_to_run ever starts catching 124, this test \
             stops proving the timeout branch is load-bearing"
        );
    }

    #[test]
    fn a_user_command_exiting_124_on_its_own_is_still_reported() {
        // #905: a command's own exit 124 is not a timeout.
        let own = "exit: 124\n--- stdout ---\nmy tool uses 124 for 'nothing to do'\n--- stderr ---\n";
        assert_eq!(classify_outcome("bash", own), ToolOutcome::Reported { exit_code: 124 });
    }

    /// Only the runner's own first line says a command timed out. Why: #3783.
    #[test]
    fn a_failing_command_that_prints_the_timeout_words_is_still_reported() {
        let red = "exit: 1\n--- stdout ---\njob 4 (TIMED OUT after 30s)\n--- stderr ---\n";
        assert_eq!(classify_outcome("bash", red), ToolOutcome::Reported { exit_code: 1 });
    }

    #[test]
    fn a_tool_level_error_is_failed_for_any_tool() {
        let err = "tool 'edit' returned error: old_string not found";
        let out = classify_outcome("edit", err);
        assert!(matches!(out, ToolOutcome::Failed { .. }), "got {out:?}");
        assert_eq!(classify_outcome("bash", "exit: 0\n--- stdout ---\nok\n"), ToolOutcome::Ok);
    }

    #[test]
    fn detector_handles_bash_timeout_as_failure() {
        let mut d = FailureRateDetector::with_threshold(3);
        let timeout = "exit: 124 (TIMED OUT after 30s)\n--- stdout ---\n\n--- stderr ---\n";
        d.record("bash", &bash_args("sleep 99"), timeout);
        d.record("bash", &bash_args("sleep 99"), timeout);
        let signal = d.record("bash", &bash_args("sleep 99"), timeout);
        assert!(signal.is_some(), "bash timeout (exit 124) must count as failure");
    }

    #[test]
    fn detector_default_construction() {
        let d = FailureRateDetector::default();
        assert_eq!(d.threshold, DEFAULT_WARN_THRESHOLD);
    }
}
