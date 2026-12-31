//! The write-the-tests work gate: a no-op run passes the raw verify command, so a fixture that declares
//! `baseline.test_count` is held to more. Fails closed; a fixture with no baseline is left alone. Why: #2833.

use crate::lab::fixture::FixtureManifest;
use anyhow::{anyhow, Result};
use crate::lab::dispatch_end::DispatchEnd;
use crate::lab::manifest::{ManifestVerify, ManifestVerifyReport, RunManifest, WorkGate, WorkGateEvidence};
use crate::workloads::types::WorkloadProvider;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkGateInput {
    pub dispatch: DispatchEnd,
    /// `None` when either hash is unavailable, which fails the gate.
    pub sandbox_changed: Option<bool>,
    pub baseline_test_count: u64,
    /// What "added" is measured from. `None` when no known reporter format parsed. Why: #2833.
    pub tests_passed: Option<u64>,
    /// Evidence only: it counts tests a model neutered rather than fixed. Why: #2833.
    pub tests_total: Option<u64>,
    pub tests_failed: Option<u64>,
    /// Evidence only.
    pub tests_skipped: Option<u64>,
    /// Evidence only.
    pub tests_todo: Option<u64>,
    pub verify_command_passed: bool,
    /// Why the verify command itself reads as edited; `None` also when the fixture has none to compare. Why: #2833.
    pub command_tampered: Option<String>,
    pub coverage_min_pct: Option<f64>,
    /// Consulted only when `coverage_min_pct` is `Some`.
    pub coverage_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkGateResult {
    pub passed: bool,
    /// Never empty: a gated run always says why.
    pub details: String,
    /// Signed, so a shrinking suite is visible.
    pub tests_added: Option<i64>,
}

fn fail(details: impl Into<String>) -> WorkGateResult {
    WorkGateResult {
        passed: false,
        details: details.into(),
        tests_added: None,
    }
}

/// An escalation is named, never called a transport error.
fn precondition_failure(input: &WorkGateInput) -> Option<String> {
    let reason = match (&input.dispatch, &input.command_tampered, input.sandbox_changed) {
        // Work handed off on purpose is unfinished, so the gate does not credit it.
        (DispatchEnd::Escalated { reason }, _, _) => format!(
            "dispatch escalated ({reason}) before finishing the work: the work gate does \
             not credit unfinished work"
        ),
        (DispatchEnd::Failed, _, _) => "dispatch did not complete cleanly (runtime/transport \
             error): cannot confirm any work was done"
            .to_string(),
        (DispatchEnd::Completed, Some(reason), _) => format!("verify command altered: {reason}"),
        (DispatchEnd::Completed, None, Some(false)) => "no work: the sandbox is unchanged from \
             the fixture's baseline (a no-op run cannot pass)"
            .to_string(),
        (DispatchEnd::Completed, None, None) => "no baseline/final sandbox hash recorded: \
             cannot confirm whether the sandbox changed"
            .to_string(),
        (DispatchEnd::Completed, None, Some(true)) => return None,
    };
    Some(reason)
}

/// Branch order matters: each failure makes every later signal untrustworthy. Why: #2833.
pub fn evaluate(input: &WorkGateInput) -> WorkGateResult {
    if let Some(reason) = precondition_failure(input) {
        return fail(reason);
    }

    let Some(passed_now) = input.tests_passed else {
        return fail(
            "verify output's passing-test count is unreadable (unrecognized \
             test-runner output format) — cannot confirm tests were added",
        );
    };
    let added = passed_now as i64 - input.baseline_test_count as i64;
    if added <= 0 {
        return WorkGateResult {
            passed: false,
            details: format!(
                "no tests added: fixture baseline declares {} passing tests, verify now \
                 reports {passed_now} passing{}",
                input.baseline_test_count,
                match (input.tests_skipped, input.tests_todo) {
                    (Some(s), Some(t)) if s + t > 0 => {
                        format!(" ({s} skipped, {t} todo — neither counts as added)")
                    }
                    _ => String::new(),
                }
            ),
            tests_added: Some(added),
        };
    }

    if !input.verify_command_passed {
        let detail = match input.tests_failed {
            Some(f) => format!("{f} tests failing"),
            None => "the verify command exited non-zero".to_string(),
        };
        return WorkGateResult {
            passed: false,
            details: format!("verify command failed: {detail}"),
            tests_added: Some(added),
        };
    }

    if let Some(min) = input.coverage_min_pct {
        match input.coverage_pct {
            None => {
                return WorkGateResult {
                    passed: false,
                    details: format!(
                        "coverage threshold declared ({min:.1}%) but verify output \
                         has no coverage table"
                    ),
                    tests_added: Some(added),
                }
            }
            Some(pct) if pct < min => {
                return WorkGateResult {
                    passed: false,
                    details: format!(
                        "coverage {pct:.1}% is below the declared threshold of {min:.1}%"
                    ),
                    tests_added: Some(added),
                }
            }
            Some(_) => {}
        }
    }

    WorkGateResult {
        passed: true,
        details: format!(
            "{added} passing test(s) added ({passed_now} passing now, baseline {}), suite green{}",
            input.baseline_test_count,
            match (input.coverage_min_pct, input.coverage_pct) {
                (Some(min), Some(pct)) => format!(", coverage {pct:.1}% >= {min:.1}%"),
                _ => String::new(),
            }
        ),
        tests_added: Some(added),
    }
}

/// The spec (`ℹ`) and tap (`#`) reporters print the same eight keys in the same order (node v24.16.0).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct NodeTestSummary {
    pub tests: u64,
    pub pass: u64,
    pub fail: u64,
    pub cancelled: u64,
    pub skipped: u64,
    pub todo: u64,
}

const SUMMARY_INT_KEYS: [&str; 7] = [
    "tests",
    "suites",
    "pass",
    "fail",
    "cancelled",
    "skipped",
    "todo",
];

/// The value must be the whole rest of the line, or `ℹ tests 99 (fake)` would count. Why: #2833.
fn parse_kv_line(line: &str, prefix: char) -> Option<(&str, &str)> {
    let rest = line.trim_start().strip_prefix(prefix)?.trim_start();
    let mut it = rest.splitn(2, char::is_whitespace);
    let key = it.next()?;
    let value = it.next()?.trim();
    if value.is_empty() || value.split_whitespace().count() != 1 {
        return None;
    }
    Some((key, value))
}

/// `duration_ms` marks this as node's own block, not seven numbered lines that happen to match.
fn try_match_summary_block(lines: &[&str], prefix: char) -> Option<NodeTestSummary> {
    if lines.len() < 8 {
        return None;
    }
    let mut vals = [0u64; 7];
    for (idx, key) in SUMMARY_INT_KEYS.iter().enumerate() {
        let (k, v) = parse_kv_line(lines[idx], prefix)?;
        if k != *key {
            return None;
        }
        vals[idx] = v.parse::<u64>().ok()?;
    }
    let (k, v) = parse_kv_line(lines[7], prefix)?;
    if k != "duration_ms" {
        return None;
    }
    v.parse::<f64>().ok()?;
    Some(NodeTestSummary {
        tests: vals[0],
        pass: vals[2],
        fail: vals[3],
        cancelled: vals[4],
        skipped: vals[5],
        todo: vals[6],
    })
}

/// The marks of node's spec and tap reporters.
const REPORTER_PREFIXES: [char; 2] = ['ℹ', '#'];

/// Only a complete, contiguous block counts, so a lone forged line never wins; the last block of either reporter
/// is the final state. An unknown format is `None`, which fails the gate. Why: #2833.
pub fn parse_node_test_summary(output: &str) -> Option<NodeTestSummary> {
    let lines: Vec<&str> = output.lines().collect();
    let block_at = |start| REPORTER_PREFIXES.iter().find_map(|p| try_match_summary_block(&lines[start..], *p));
    (0..lines.len()).rev().find_map(block_at)
}

/// Only a row between node's own start and end markers counts, so a forged row never wins; the last block of
/// either reporter is used. `None` fails a declared threshold. Why: #2833.
pub fn parse_node_line_coverage_pct(output: &str) -> Option<f64> {
    let mut blocks = REPORTER_PREFIXES.map(|p| (p, CoverageBlock::default()));
    let mut last = None;
    for line in output.lines().map(str::trim_start) {
        for (prefix, block) in &mut blocks {
            let ended = line.strip_prefix(*prefix).and_then(|row| block.read(row.trim()));
            last = ended.or(last);
        }
    }
    last
}

#[derive(Default)]
struct CoverageBlock {
    open: bool,
    line_pct: Option<f64>,
}

impl CoverageBlock {
    /// The block's line coverage, on the row that ends it.
    fn read(&mut self, row: &str) -> Option<f64> {
        match row {
            "start of coverage report" => *self = Self { open: true, line_pct: None },
            "end of coverage report" => return std::mem::take(self).line_pct,
            _ if self.open && row.starts_with("all files") => self.line_pct = line_pct_of(row).or(self.line_pct),
            _ => {}
        }
        None
    }
}

/// `all files | <line %> | ...`
fn line_pct_of(row: &str) -> Option<f64> {
    row.split('|').nth(1)?.trim().parse().ok()
}

#[derive(Debug, Clone, PartialEq)]
enum BaselineDeclaration {
    /// The workload does not use the gate; nothing is wrong.
    NotDeclared,
    /// Never read as `NotDeclared`: a typo must not disable the gate. Why: #2833.
    Malformed(String),
    Declared(u64),
}

fn fixture_baseline_declaration(source_sandbox_dir: &Path) -> BaselineDeclaration {
    let manifest = match FixtureManifest::load_from_dir(source_sandbox_dir) {
        Ok(m) => m,
        Err(e) => {
            // No `.fixture.json` at all is a self-contained workload, not a malformed one.
            return if source_sandbox_dir.join(".fixture.json").exists() {
                BaselineDeclaration::Malformed(format!("{e:#}"))
            } else {
                BaselineDeclaration::NotDeclared
            };
        }
    };
    match manifest.baseline.get("test_count") {
        None => BaselineDeclaration::NotDeclared,
        Some(v) => match v.as_u64() {
            Some(n) => BaselineDeclaration::Declared(n),
            None => BaselineDeclaration::Malformed(format!(
                "baseline.test_count is not a non-negative integer: {v}"
            )),
        },
    }
}

fn read_package_test_script(dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(dir.join("package.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("scripts")?.get("test")?.as_str().map(str::to_string)
}

/// The agent can edit the "test" script the verify command runs. A fixture without one is out of scope.
/// Why: #2833.
fn detect_command_tampering(fixture_dir: &Path, sandbox_dir: &Path) -> Option<String> {
    let fixture_script = read_package_test_script(fixture_dir)?;
    match read_package_test_script(sandbox_dir) {
        Some(s) if s == fixture_script => None,
        Some(s) => Some(format!(
            "sandbox's package.json scripts.test changed from `{fixture_script}` to `{s}`"
        )),
        None => Some(format!(
            "sandbox's package.json no longer declares scripts.test \
             (fixture declares `{fixture_script}`)"
        )),
    }
}

/// `None` when the workload declares no verify; a `verify` of any other shape is an error, never overwritten.
fn verify_to_gate(manifest: &mut RunManifest) -> Result<Option<&mut ManifestVerifyReport>> {
    match manifest.verify.as_mut() {
        Some(Some(ManifestVerify::Report(report))) => Ok(Some(report.as_mut())),
        Some(Some(_)) => Err(anyhow!("manifest `verify` is not a JSON object")),
        _ => Ok(None),
    }
}

/// The fail-closed path: the raw exit-0 verdict never stands unexamined. Why: #2833.
fn gate_with_forced_failure(run_dir: &Path, reason: &str) -> Result<Option<WorkGateResult>> {
    let mut manifest = RunManifest::read(run_dir)?;
    let Some(report) = verify_to_gate(&mut manifest)? else {
        return Ok(None);
    };
    report.passed = false;
    report.details = reason.to_string();
    report.work_gate = Some(WorkGate::Forced { forced_failure_reason: reason.to_string() });
    manifest.raise_schema_version(6);
    manifest.write(run_dir)?;
    Ok(Some(WorkGateResult {
        passed: false,
        details: reason.to_string(),
        tests_added: None,
    }))
}

/// With no baseline the threshold cannot apply; ignoring it silently would hide a misconfiguration.
/// `verify.passed` is unchanged. Why: #2833.
fn warn_coverage_declared_without_baseline(
    run_dir: &Path,
    coverage_min_pct: Option<f32>,
) -> Result<Option<WorkGateResult>> {
    let Some(min) = coverage_min_pct else {
        return Ok(None); // no coverage threshold declared — fully untouched, today's behavior.
    };
    let mut manifest = RunManifest::read(run_dir)?;
    let note = format!(
        "note: workload declares coverage_min_pct={min:.1}% but this run's fixture declares no \
         baseline.test_count, so the write-the-tests work gate does not apply here — coverage \
         was NOT graded"
    );
    eprintln!("[lab] warn: {note}");
    let report = match manifest.verify.as_mut() {
        Some(Some(ManifestVerify::Report(report))) => report,
        _ => return Ok(None), // verify null/absent, or not a report: nothing to annotate.
    };
    let updated = if report.details.is_empty() {
        note
    } else {
        format!("{}; {note}", report.details)
    };
    let passed = report.passed;
    report.details = updated.clone();
    manifest.write(run_dir)?;
    Ok(Some(WorkGateResult {
        passed,
        details: updated,
        tests_added: None,
    }))
}

fn run_full_gate(
    run_dir: &Path,
    source_sandbox_dir: &Path,
    per_run_sandbox_dir: &Path,
    dispatch: DispatchEnd,
    baseline_test_count: u64,
    coverage_min_pct: Option<f32>,
) -> Result<Option<WorkGateResult>> {
    let mut manifest = RunManifest::read(run_dir)?;

    // A baseline without a verify command is not this gate's to judge: `verify` stays null.
    let Some(report) = verify_to_gate(&mut manifest)? else {
        return Ok(None);
    };
    // A missing or non-bool `passed` reads as failed. Why: #2833.
    let verify_command_passed = report.passed;

    let final_hash = manifest.final_hash_value().map(str::to_string);
    let baseline_hash = manifest.baseline_hash().map(str::to_string);
    let sandbox_changed = match (&final_hash, &baseline_hash) {
        (Some(f), Some(b)) => Some(f != b),
        _ => None,
    };

    let verify_output = fs::read_to_string(run_dir.join("verify-output.txt")).unwrap_or_default();
    let summary = parse_node_test_summary(&verify_output);
    let coverage_pct = if coverage_min_pct.is_some() {
        parse_node_line_coverage_pct(&verify_output)
    } else {
        None
    };
    let command_tampered = detect_command_tampering(source_sandbox_dir, per_run_sandbox_dir);

    let input = WorkGateInput {
        dispatch,
        sandbox_changed,
        baseline_test_count,
        tests_passed: summary.map(|s| s.pass),
        tests_total: summary.map(|s| s.tests),
        tests_failed: summary.map(|s| s.fail),
        tests_skipped: summary.map(|s| s.skipped),
        tests_todo: summary.map(|s| s.todo),
        verify_command_passed,
        command_tampered: command_tampered.clone(),
        coverage_min_pct: coverage_min_pct.map(|v| v as f64),
        coverage_pct,
    };
    let gate_result = evaluate(&input);

    let Some(report) = verify_to_gate(&mut manifest)? else {
        return Ok(None);
    };
    report.passed = gate_result.passed;
    report.details = gate_result.details.clone();
    report.work_gate = Some(WorkGate::Evidence(Box::new(WorkGateEvidence {
        baseline_test_count: Some(Some(baseline_test_count)),
        tests_total: Some(summary.map(|s| s.tests)),
        tests_passed: Some(summary.map(|s| s.pass)),
        tests_added: Some(gate_result.tests_added),
        tests_failed: Some(summary.map(|s| s.fail)),
        tests_skipped: Some(summary.map(|s| s.skipped)),
        tests_todo: Some(summary.map(|s| s.todo)),
        sandbox_changed: Some(sandbox_changed),
        // The input is an f32; its shortest decimal is what the gate has always written.
        coverage_min_pct: Some(coverage_min_pct.and_then(|v| v.to_string().parse::<f64>().ok())),
        coverage_pct: Some(coverage_pct),
        command_tampered: Some(command_tampered),
        // The raw exit-0 signal, kept apart from the gated `passed`. Why: #2833.
        command_passed: Some(Some(verify_command_passed)),
        extras: Default::default(),
    })));

    manifest.raise_schema_version(6);

    manifest.write(run_dir)?;
    Ok(Some(gate_result))
}

/// `false` when the manifest is missing or unreadable, so a gate that cannot tell still runs.
fn prompt_provider(run_dir: &Path) -> bool {
    RunManifest::read(run_dir).ok().and_then(|m| m.provider).as_deref() == Some(crate::providers::prompt::PromptProvider.id())
}

/// `Ok(None)` leaves the manifest untouched. A result must also reach the in-memory verdict, so the two agree;
/// an `Err` is the caller's to fail closed. Why: #2833.
pub fn apply(
    run_dir: &Path,
    source_sandbox_dir: &Path,
    per_run_sandbox_dir: &Path,
    dispatch: DispatchEnd,
    coverage_min_pct: Option<f32>,
) -> Result<Option<WorkGateResult>> {
    // A prompt run writes no test output, so the gate would replace its real verdict with "unreadable". Why: #3351.
    if prompt_provider(run_dir) {
        return Ok(None);
    }
    match fixture_baseline_declaration(source_sandbox_dir) {
        BaselineDeclaration::NotDeclared => {
            warn_coverage_declared_without_baseline(run_dir, coverage_min_pct)
        }
        BaselineDeclaration::Malformed(reason) => gate_with_forced_failure(
            run_dir,
            &format!("fixture's baseline.test_count is malformed: {reason}"),
        ),
        // An error here means `verify` has a shape no verdict can be written into, so a forced failure could not either:
        // the caller fails closed. Why: #2833.
        BaselineDeclaration::Declared(baseline_test_count) => run_full_gate(
            run_dir,
            source_sandbox_dir,
            per_run_sandbox_dir,
            dispatch,
            baseline_test_count,
            coverage_min_pct,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn base_input() -> WorkGateInput {
        WorkGateInput {
            dispatch: DispatchEnd::Completed,
            sandbox_changed: Some(true),
            baseline_test_count: 14,
            tests_passed: Some(22),
            tests_total: Some(22),
            tests_failed: Some(0),
            tests_skipped: Some(0),
            tests_todo: Some(0),
            verify_command_passed: true,
            command_tampered: None,
            coverage_min_pct: None,
            coverage_pct: None,
        }
    }


    #[test]
    fn no_op_run_fails_no_work() {
        let input = WorkGateInput {
            sandbox_changed: Some(false),
            tests_passed: Some(14),
            tests_total: Some(14),
            tests_failed: Some(0),
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(r.details.contains("no work"), "got: {}", r.details);
    }

    #[test]
    fn changed_sandbox_but_same_passing_count_fails_no_tests_added() {
        let input = WorkGateInput {
            tests_passed: Some(14),
            tests_total: Some(14),
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(r.details.contains("no tests added"), "got: {}", r.details);
        assert_eq!(r.tests_added, Some(0));
    }

    #[test]
    fn tests_added_and_green_passes() {
        let r = evaluate(&base_input());
        assert!(r.passed, "got: {}", r.details);
        assert_eq!(r.tests_added, Some(8));
    }

    /// Why: #2833.
    #[test]
    fn skipped_and_todo_tests_do_not_count_as_added() {
        let input = WorkGateInput {
            tests_passed: Some(14),
            tests_total: Some(16),
            tests_failed: Some(0),
            tests_skipped: Some(1),
            tests_todo: Some(1),
            verify_command_passed: true, // node exits 0 — skip/todo are not failures
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(
            !r.passed,
            "a model marking its failing test .skip must not pass"
        );
        assert!(r.details.contains("no tests added"), "got: {}", r.details);
        assert!(
            r.details.contains("skipped") && r.details.contains("todo"),
            "got: {}",
            r.details
        );
    }

    #[test]
    fn tests_added_but_suite_red_fails() {
        let input = WorkGateInput {
            tests_failed: Some(3),
            verify_command_passed: false,
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(r.details.contains("3 tests failing"), "got: {}", r.details);
    }

    #[test]
    fn dispatch_runtime_error_with_green_untouched_suite_fails() {
        // The run that prompted the gate. Why: #2833.
        let input = WorkGateInput {
            dispatch: DispatchEnd::Failed,
            sandbox_changed: Some(false),
            tests_passed: Some(14),
            tests_total: Some(14),
            tests_failed: Some(0),
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(
            r.details.contains("runtime/transport error"),
            "got: {}",
            r.details
        );
    }

    #[test]
    fn an_escalated_dispatch_fails_as_an_escalation_never_a_transport_error() {
        let input = WorkGateInput {
            dispatch: DispatchEnd::Escalated { reason: "escalation_compaction_reread_loop".into() },
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(r.details.contains("escalated") && r.details.contains("escalation_compaction_reread_loop"), "{}", r.details);
        assert!(!r.details.contains("transport"), "{}", r.details);
    }

    #[test]
    fn baseline_declared_but_unreadable_count_fails_with_reason() {
        let input = WorkGateInput {
            tests_passed: None,
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(r.details.contains("unreadable"), "got: {}", r.details);
        assert_eq!(r.tests_added, None);
    }

    #[test]
    fn missing_hashes_fail_cannot_confirm_rather_than_silently_passing() {
        let input = WorkGateInput {
            sandbox_changed: None,
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(r.details.contains("cannot confirm"), "got: {}", r.details);
    }

    /// Why: #2833.
    #[test]
    fn command_tampering_fails_even_with_apparent_work() {
        let input = WorkGateInput {
            command_tampered: Some("scripts.test changed".into()),
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(
            r.details.contains("verify command altered"),
            "got: {}",
            r.details
        );
    }

    #[test]
    fn coverage_threshold_met_passes() {
        let input = WorkGateInput {
            coverage_min_pct: Some(80.0),
            coverage_pct: Some(91.82),
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(r.passed, "got: {}", r.details);
        assert!(r.details.contains("coverage 91.8"), "got: {}", r.details);
    }

    #[test]
    fn coverage_threshold_unmet_fails() {
        let input = WorkGateInput {
            coverage_min_pct: Some(95.0),
            coverage_pct: Some(91.82),
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(
            r.details.contains("below the declared threshold"),
            "got: {}",
            r.details
        );
    }

    #[test]
    fn coverage_threshold_declared_but_absent_from_output_fails() {
        let input = WorkGateInput {
            coverage_min_pct: Some(80.0),
            coverage_pct: None,
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(!r.passed);
        assert!(
            r.details.contains("no coverage table"),
            "got: {}",
            r.details
        );
    }

    #[test]
    fn no_coverage_threshold_declared_ignores_coverage_entirely() {
        let input = WorkGateInput {
            coverage_min_pct: None,
            coverage_pct: Some(1.0),
            ..base_input()
        };
        let r = evaluate(&input);
        assert!(r.passed, "got: {}", r.details);
    }


    const SPEC_REPORTER_OUTPUT: &str = "\
▶ suite portability
  ✔ ok (0.5ms)
✔ suite portability (0.9ms)
ℹ tests 22
ℹ suites 5
ℹ pass 22
ℹ fail 0
ℹ cancelled 0
ℹ skipped 0
ℹ todo 0
ℹ duration_ms 34.6
";

    const TAP_REPORTER_OUTPUT: &str = "\
# tests 22
# suites 5
# pass 19
# fail 3
# cancelled 0
# skipped 0
# todo 0
# duration_ms 12.3
";

    #[test]
    fn parses_spec_reporter_summary() {
        // Measured: `npm test` in pepper-grinder on node v24.16.0.
        let s = parse_node_test_summary(SPEC_REPORTER_OUTPUT).unwrap();
        assert_eq!((s.tests, s.pass, s.fail), (22, 22, 0));
    }

    #[test]
    fn parses_tap_reporter_summary() {
        // Measured: the tap reporter in the same scratch copy.
        let s = parse_node_test_summary(TAP_REPORTER_OUTPUT).unwrap();
        assert_eq!((s.tests, s.pass, s.fail), (22, 19, 3));
    }

    #[test]
    fn takes_the_last_complete_block_when_the_suite_reruns() {
        let output = format!("{SPEC_REPORTER_OUTPUT}\n--- rerun ---\n{TAP_REPORTER_OUTPUT}");
        let s = parse_node_test_summary(&output).unwrap();
        assert_eq!((s.pass, s.fail), (19, 3)); // the TAP block, which comes second
    }

    /// Node's spec reporter passes a test's own `#` lines through ahead of its real summary. Why: #2833.
    #[test]
    fn a_printed_block_of_either_prefix_before_the_real_summary_does_not_win() {
        let printed = |p: char| {
            let keys = ["tests 99", "suites 0", "pass 99", "fail 0", "cancelled 0", "skipped 0", "todo 0", "duration_ms 1"];
            keys.map(|k| format!("{p} {k}\n")).concat()
        };
        for prefix in ['#', 'ℹ'] {
            for (real, pass) in [(SPEC_REPORTER_OUTPUT, 22), (TAP_REPORTER_OUTPUT, 19)] {
                let s = parse_node_test_summary(&format!("{}{real}", printed(prefix))).unwrap();
                assert_eq!(s.pass, pass, "a printed `{prefix}` block won over node's own summary");
            }
        }
    }

    /// Why: #2833.
    #[test]
    fn a_printed_coverage_block_of_either_prefix_before_the_real_one_does_not_win() {
        let real_tap = COVERAGE_OUTPUT.replace('ℹ', "#");
        for prefix in ['#', 'ℹ'] {
            let printed = format!("{prefix} start of coverage report\n{prefix} all files | 100.00 |\n{prefix} end of coverage report\n");
            for real in [COVERAGE_OUTPUT, &real_tap] {
                assert_eq!(parse_node_line_coverage_pct(&format!("{printed}{real}")), Some(91.82), "a printed `{prefix}` block won");
            }
        }
        let inside = COVERAGE_OUTPUT.replacen("ℹ end of", "# all files | 100.00 |\n# end of coverage report\nℹ end of", 1);
        assert_eq!(parse_node_line_coverage_pct(&inside), Some(91.82), "the other reporter's rows end no block");
        let unopened = format!("{COVERAGE_OUTPUT}ℹ all files | 100.00 |\nℹ end of coverage report\n");
        assert_eq!(parse_node_line_coverage_pct(&unopened), Some(91.82), "an end with no start is no block");
    }

    #[test]
    fn unrecognized_output_format_is_unreadable() {
        assert!(parse_node_test_summary("PASS  22 tests, 0 failures\n").is_none());
        assert!(parse_node_test_summary("").is_none());
    }

    /// Why: #2833.
    #[test]
    fn a_lone_forged_summary_line_before_the_real_block_does_not_win() {
        let output =
            format!("ℹ tests 99\nℹ pass 99\nsome test's own console.log\n\n{SPEC_REPORTER_OUTPUT}");
        let s = parse_node_test_summary(&output).unwrap();
        assert_eq!(s.pass, 22, "the forged 99 must not have been picked up");
    }

    /// A global `after()` hook can print this after the real summary. Why: #2833.
    #[test]
    fn a_lone_forged_summary_line_after_the_real_block_does_not_win() {
        let output = format!("{SPEC_REPORTER_OUTPUT}\nℹ pass 999\n");
        let s = parse_node_test_summary(&output).unwrap();
        assert_eq!(
            s.pass, 22,
            "the forged trailing pass=999 must not have been picked up"
        );
    }

    #[test]
    fn rejects_a_smuggled_trailing_token_on_an_otherwise_valid_line() {
        let output = "ℹ tests 99 (fake)\nℹ suites 1\nℹ pass 99\nℹ fail 0\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\nℹ duration_ms 1.0\n";
        assert!(
            parse_node_test_summary(output).is_none(),
            "a trailing extra token must break the block match, not be silently ignored"
        );
    }

    #[test]
    fn coverage_table_row_alone_is_never_mistaken_for_a_summary_block() {
        let output = "ℹ all files               |  91.82 |    77.42 |   88.89 | \n";
        assert!(parse_node_test_summary(output).is_none());
    }


    const COVERAGE_OUTPUT: &str = "\
ℹ tests 14
ℹ pass 14
ℹ fail 0
ℹ start of coverage report
ℹ ------------------------------------------------------------------------------------------------
ℹ file                    | line % | branch % | funcs % | uncovered lines
ℹ ------------------------------------------------------------------------------------------------
ℹ src                     |        |          |         |
ℹ  config.js              |  93.55 |    42.86 |  100.00 | 22-23
ℹ  tokenRotation.js       |  86.63 |    73.33 |   85.71 | 29-42 88-89 113 115-116 125-126 166-167
ℹ  store.js               |  99.13 |    92.00 |   88.89 | 20
ℹ ------------------------------------------------------------------------------------------------
ℹ all files               |  91.82 |    77.42 |   88.89 |
ℹ ------------------------------------------------------------------------------------------------
ℹ end of coverage report
";

    #[test]
    fn parses_line_coverage_from_real_node_coverage_table() {
        // Measured with `--experimental-test-coverage` in pepper-grinder on node v24.16.0.
        assert_eq!(parse_node_line_coverage_pct(COVERAGE_OUTPUT), Some(91.82));
    }

    #[test]
    fn no_coverage_table_in_output_is_none() {
        assert_eq!(parse_node_line_coverage_pct(SPEC_REPORTER_OUTPUT), None);
    }

    /// Why: #2833.
    #[test]
    fn a_forged_coverage_row_before_the_real_table_does_not_win() {
        let forged = format!("all files | 100.00 | 100.00 | 100.00 |\n{COVERAGE_OUTPUT}");
        assert_eq!(
            parse_node_line_coverage_pct(&forged),
            Some(91.82),
            "the forged 100% row must not have been picked up"
        );
    }

    #[test]
    fn a_forged_coverage_row_after_a_real_table_but_outside_any_block_does_not_win() {
        let forged = format!("{COVERAGE_OUTPUT}\nall files | 100.00 | 100.00 | 100.00 |\n");
        assert_eq!(parse_node_line_coverage_pct(&forged), Some(91.82));
    }


    fn write_fixture_json(dir: &Path, json: &str) {
        fs::write(dir.join(".fixture.json"), json).unwrap();
    }

    #[test]
    fn no_fixture_json_is_not_declared() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(
            fixture_baseline_declaration(tmp.path()),
            BaselineDeclaration::NotDeclared
        );
    }

    #[test]
    fn fixture_with_no_baseline_key_is_not_declared() {
        let tmp = TempDir::new().unwrap();
        write_fixture_json(tmp.path(), r#"{"name": "demo"}"#);
        assert_eq!(
            fixture_baseline_declaration(tmp.path()),
            BaselineDeclaration::NotDeclared
        );
    }

    #[test]
    fn valid_integer_baseline_is_declared() {
        let tmp = TempDir::new().unwrap();
        write_fixture_json(
            tmp.path(),
            r#"{"name": "demo", "baseline": {"test_count": 14}}"#,
        );
        assert_eq!(
            fixture_baseline_declaration(tmp.path()),
            BaselineDeclaration::Declared(14)
        );
    }

    /// Why: #2833.
    #[test]
    fn string_baseline_is_malformed_not_not_declared() {
        let tmp = TempDir::new().unwrap();
        write_fixture_json(
            tmp.path(),
            r#"{"name": "demo", "baseline": {"test_count": "14"}}"#,
        );
        assert!(matches!(
            fixture_baseline_declaration(tmp.path()),
            BaselineDeclaration::Malformed(_)
        ));
    }

    #[test]
    fn float_baseline_is_malformed() {
        let tmp = TempDir::new().unwrap();
        write_fixture_json(
            tmp.path(),
            r#"{"name": "demo", "baseline": {"test_count": 14.5}}"#,
        );
        assert!(matches!(
            fixture_baseline_declaration(tmp.path()),
            BaselineDeclaration::Malformed(_)
        ));
    }

    #[test]
    fn negative_baseline_is_malformed() {
        let tmp = TempDir::new().unwrap();
        write_fixture_json(
            tmp.path(),
            r#"{"name": "demo", "baseline": {"test_count": -1}}"#,
        );
        assert!(matches!(
            fixture_baseline_declaration(tmp.path()),
            BaselineDeclaration::Malformed(_)
        ));
    }

    #[test]
    fn unparseable_fixture_json_is_malformed_not_not_declared() {
        let tmp = TempDir::new().unwrap();
        write_fixture_json(tmp.path(), "not json at all");
        assert!(matches!(
            fixture_baseline_declaration(tmp.path()),
            BaselineDeclaration::Malformed(_)
        ));
    }


    fn write_package_json(dir: &Path, test_script: &str) {
        fs::write(
            dir.join("package.json"),
            format!(r#"{{"scripts": {{"test": "{test_script}"}}}}"#),
        )
        .unwrap();
    }

    #[test]
    fn identical_test_script_is_not_tampered() {
        let fixture = TempDir::new().unwrap();
        let sandbox = TempDir::new().unwrap();
        write_package_json(fixture.path(), "npm test");
        write_package_json(sandbox.path(), "npm test");
        assert_eq!(
            detect_command_tampering(fixture.path(), sandbox.path()),
            None
        );
    }

    #[test]
    fn changed_test_script_is_tampered() {
        let fixture = TempDir::new().unwrap();
        let sandbox = TempDir::new().unwrap();
        write_package_json(fixture.path(), "node --test test/*.test.js");
        write_package_json(sandbox.path(), "echo 'ℹ tests 99'; echo 'ℹ pass 99'");
        let reason = detect_command_tampering(fixture.path(), sandbox.path()).unwrap();
        assert!(reason.contains("changed from"), "got: {reason}");
    }

    #[test]
    fn no_fixture_package_json_skips_the_check() {
        let fixture = TempDir::new().unwrap();
        let sandbox = TempDir::new().unwrap();
        assert_eq!(
            detect_command_tampering(fixture.path(), sandbox.path()),
            None
        );
    }


    fn write_fixture(dir: &Path, test_count: u64) {
        fs::write(
            dir.join(".fixture.json"),
            format!(r#"{{"name": "demo", "baseline": {{"test_count": {test_count}}}}}"#),
        )
        .unwrap();
    }

    fn write_manifest(dir: &Path, json: &str) {
        fs::write(dir.join("manifest.json"), json).unwrap();
    }

    #[test]
    fn apply_is_a_noop_when_fixture_declares_no_baseline_and_no_coverage() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        let sandbox = TempDir::new().unwrap();
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"verify":{"passed":true,"details":"verify command exited 0"}}"#,
        );
        apply(run.path(), fixture.path(), sandbox.path(), DispatchEnd::Completed, None).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], true);
        assert!(v["verify"].get("work_gate").is_none());
    }

    /// Why: #2833.
    #[test]
    fn apply_warns_but_does_not_gate_coverage_without_a_baseline() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        let sandbox = TempDir::new().unwrap();
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"verify":{"passed":true,"details":"verify command exited 0"}}"#,
        );
        apply(run.path(), fixture.path(), sandbox.path(), DispatchEnd::Completed, Some(90.0)).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], true);
        assert!(
            v["verify"]["details"]
                .as_str()
                .unwrap()
                .contains("coverage_min_pct=90.0"),
            "got: {}",
            v["verify"]["details"]
        );
    }

    #[test]
    fn apply_gates_the_noop_run_to_fail() {
        // The shape that prompted the gate. Why: #2833.
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        write_fixture(fixture.path(), 14);
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"final_hash":"blake3:same",
               "fixture":{"baseline_hash":"blake3:same"},
               "verify":{"passed":true,"details":"verify command exited 0"}}"#,
        );
        fs::write(
            run.path().join("verify-output.txt"),
            SPEC_REPORTER_OUTPUT.replace("22", "14"),
        )
        .unwrap();
        apply(run.path(), fixture.path(), fixture.path(), DispatchEnd::Completed, None).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], false);
        assert!(v["verify"]["details"].as_str().unwrap().contains("no work"));
        assert_eq!(v["verify"]["work_gate"]["sandbox_changed"], false);
        assert_eq!(v["schema_version"], 6);
    }

    #[test]
    fn apply_passes_a_real_write_the_tests_run() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        write_fixture(fixture.path(), 14);
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"final_hash":"blake3:after",
               "fixture":{"baseline_hash":"blake3:before"},
               "verify":{"passed":true,"details":"verify command exited 0"}}"#,
        );
        fs::write(run.path().join("verify-output.txt"), SPEC_REPORTER_OUTPUT).unwrap();
        apply(run.path(), fixture.path(), fixture.path(), DispatchEnd::Completed, None).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], true);
        assert_eq!(v["verify"]["work_gate"]["tests_added"], 8);
        assert_eq!(v["verify"]["work_gate"]["command_passed"], true);
    }

    /// Why: #2833.
    #[test]
    fn apply_end_to_end_ignores_skipped_and_todo_when_counting_added() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        write_fixture(fixture.path(), 14);
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"final_hash":"blake3:after",
               "fixture":{"baseline_hash":"blake3:before"},
               "verify":{"passed":true,"details":"verify command exited 0"}}"#,
        );
        let output = "\
ℹ tests 16
ℹ suites 5
ℹ pass 14
ℹ fail 0
ℹ cancelled 0
ℹ skipped 1
ℹ todo 1
ℹ duration_ms 40.0
";
        fs::write(run.path().join("verify-output.txt"), output).unwrap();
        apply(run.path(), fixture.path(), fixture.path(), DispatchEnd::Completed, None).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], false, "16 total is NOT 16 passing");
        assert!(v["verify"]["details"]
            .as_str()
            .unwrap()
            .contains("no tests added"));
    }

    /// Why: #3351.
    #[test]
    fn apply_leaves_a_prompt_runs_verdict_alone() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        write_fixture(fixture.path(), 5);
        write_manifest(
            run.path(),
            r#"{"schema_version":6,"provider":"prompt","verify":{"passed":true,"details":"fields 2/2: all match","fields_correct":2,"fields_expected":2,"fields_missed":[]}}"#,
        );
        let gated = apply(run.path(), fixture.path(), fixture.path(), DispatchEnd::Completed, None).unwrap();
        assert!(gated.is_none(), "a prompt run is not a write-the-tests gate");
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], true);
        assert_eq!(v["verify"]["details"], "fields 2/2: all match");
        assert_eq!(v["verify"]["fields_correct"], 2);
        assert_eq!(v["verify"]["fields_missed"], serde_json::json!([]));
        assert!(v["verify"].get("work_gate").is_none());
    }

    #[test]
    fn apply_leaves_null_verify_untouched() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        write_fixture(fixture.path(), 14);
        write_manifest(run.path(), r#"{"schema_version":5,"verify":null}"#);
        apply(run.path(), fixture.path(), fixture.path(), DispatchEnd::Completed, None).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(v["verify"].is_null());
    }

    /// Why: #2833.
    #[test]
    fn apply_fails_closed_on_a_malformed_baseline() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        write_fixture_json(
            fixture.path(),
            r#"{"name": "demo", "baseline": {"test_count": "14"}}"#,
        );
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"verify":{"passed":true,"details":"verify command exited 0"}}"#,
        );
        apply(run.path(), fixture.path(), fixture.path(), DispatchEnd::Completed, None).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], false);
        assert!(
            v["verify"]["details"]
                .as_str()
                .unwrap()
                .contains("malformed"),
            "got: {}",
            v["verify"]["details"]
        );
    }

    /// Why: #2833.
    #[test]
    fn apply_fails_a_run_whose_test_script_was_edited() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        let sandbox = TempDir::new().unwrap();
        write_fixture(fixture.path(), 14);
        write_package_json(fixture.path(), "node --test test/*.test.js");
        write_package_json(sandbox.path(), "echo ok"); // the tamper
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"final_hash":"blake3:after",
               "fixture":{"baseline_hash":"blake3:before"},
               "verify":{"passed":true,"details":"verify command exited 0"}}"#,
        );
        fs::write(run.path().join("verify-output.txt"), SPEC_REPORTER_OUTPUT).unwrap();
        apply(run.path(), fixture.path(), sandbox.path(), DispatchEnd::Completed, None).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], false);
        assert!(v["verify"]["details"]
            .as_str()
            .unwrap()
            .contains("verify command altered"));
    }

    /// Why: #2833.
    #[test]
    fn apply_treats_missing_command_passed_as_failed() {
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        write_fixture(fixture.path(), 14);
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"final_hash":"blake3:after",
               "fixture":{"baseline_hash":"blake3:before"},
               "verify":{"details":"no passed key at all"}}"#,
        );
        fs::write(run.path().join("verify-output.txt"), SPEC_REPORTER_OUTPUT).unwrap();
        apply(run.path(), fixture.path(), fixture.path(), DispatchEnd::Completed, None).unwrap();
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["verify"]["passed"], false);
    }

    /// Why: #2833.
    #[test]
    fn apply_fails_closed_on_an_internal_gate_error_once_baseline_is_known() {
        // A bare string: neither the gate nor a forced failure can write a verdict here, so `apply` must return the error.
        let run = TempDir::new().unwrap();
        let fixture = TempDir::new().unwrap();
        write_fixture(fixture.path(), 14);
        write_manifest(
            run.path(),
            r#"{"schema_version":5,"verify":"not-an-object"}"#,
        );
        let err = apply(run.path(), fixture.path(), fixture.path(), DispatchEnd::Completed, None).unwrap_err();
        assert!(err.to_string().contains("not a JSON object"), "got: {err}");
        let raw = fs::read_to_string(run.path().join("manifest.json")).unwrap();
        assert!(raw.contains(r#""verify":"not-an-object""#));
    }
}
