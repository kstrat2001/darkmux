//! `darkmux lab characterize`: a verdict from a single smoke dispatch, not a distribution. Why: #3953.

use crate::lab::dispatch_end::DispatchEnd;
use crate::lab::run::{lab_run, RunOpts, RunOutcome};
use anyhow::Result;

#[derive(Debug, Clone)]
pub struct CharacterizeOpts {
    pub workload: String,
    pub profile: Option<String>,
    pub config: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CharacterizeReport {
    pub workload: String,
    pub outcomes: Vec<RunOutcome>,
}

pub fn characterize(opts: &CharacterizeOpts) -> Result<CharacterizeReport> {
    let run_opts = RunOpts {
        workload_id: opts.workload.clone(),
        profile_name: opts.profile.clone(),
        runs: 1,
        config_path: opts.config.clone(),
        quiet: true,
        // Not a loop-variation surface. Why: #986.
        loop_override: None,
        // Never injects engagement context. Why: #1004.
        inject_context: None,
        loop_caps: Vec::new(),
    };
    let outcomes = lab_run(run_opts)?;
    Ok(CharacterizeReport {
        workload: opts.workload.clone(),
        outcomes,
    })
}

pub fn print_report(r: &CharacterizeReport) {
    print!("{}", render_report(r));
}

pub(crate) fn render_report(r: &CharacterizeReport) -> String {
    let mut out = String::new();
    p!(out, "darkmux characterize: workload `{}`", r.workload);
    p!(out);
    for o in &r.outcomes {
        let status = match o.end() {
            DispatchEnd::Completed => "✓",
            DispatchEnd::Escalated { .. } => "↑",
            DispatchEnd::Failed => "✗",
        };
        p!(out, "  {} {}: {}", status, o.run_id, format_seconds(o.duration_ms));
        // A note can quote what model-written code printed, so the terminal must never act on it. Why: #3641.
        for note in &o.notes {
            p!(out, "      {}", darkmux_types::user_files::escape_text(note));
        }
    }
    p!(out);
    if let Some(v) = verdict(&r.outcomes) {
        p!(out, "verdict: {v}");
    }
    p!(out);
    p!(out, "Next steps:");
    p!(out, "  • `darkmux run inspect <run-id>` for the per-run breakdown");
    if r.outcomes.len() == 1 {
        p!(
            out,
            "  • Re-run for distribution: `darkmux lab run {} --repeat 5` then \
             `darkmux run compare <a> <b>` for variance",
            r.workload
        );
    }
    out
}

/// Precedence: a failed dispatch, an escalated one, a failed verify, then the wall-clock read. Why: #3039.
fn verdict(outcomes: &[RunOutcome]) -> Option<String> {
    if outcomes.is_empty() {
        return None;
    }
    if outcomes.iter().any(|o| o.end() == DispatchEnd::Failed) {
        return Some(
            "at least one dispatch failed: inspect `darkmux run inspect <run-id>` \
             and check `darkmux doctor` for setup problems"
                .to_string(),
        );
    }
    if outcomes.iter().any(|o| o.escalation.is_some()) {
        return Some(
            "at least one dispatch escalated: the runtime stopped on purpose and handed the work \
             to a higher tier. Not an error; `darkmux run inspect <run-id>` names the reason"
                .to_string(),
        );
    }
    let slowest = outcomes.iter().map(|o| o.duration_ms / 1000).max().unwrap_or(0);
    let timing = classify_wall_clock(slowest);
    Some(if outcomes.iter().any(RunOutcome::verify_failed) {
        format!(
            "dispatch succeeded ({timing}) BUT the workload's verify check failed: \
             the model didn't produce the expected reply. This is normal for non-deterministic \
             single-turn smoke prompts; re-run a few times for distribution. For tighter \
             contracts, replace the keyword check with a coding-task workload (npm test etc.)"
        )
    } else {
        timing.to_string()
    })
}

fn format_seconds(duration_ms: u128) -> String {
    let secs = duration_ms / 1000;
    if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}s", secs)
    }
}

/// Rough cutoffs for a quick-q-shaped dispatch on Apple Silicon, not measured baselines. Why: #3953.
fn classify_wall_clock(secs: u128) -> &'static str {
    match secs {
        0..=10 => "fast: single-turn dispatch in expected range for any modern Apple Silicon",
        11..=30 => "ok: slightly slower than expected; check `darkmux doctor` if this is a fast machine",
        31..=120 => "slow: model may be loading from cold, or context is high. Re-run for warm-cache time",
        _ => "very slow: likely a setup issue (model not loaded, swap pressure, or wrong profile). Run `darkmux doctor`",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_seconds_under_a_minute() {
        assert_eq!(format_seconds(8_000), "8s");
        assert_eq!(format_seconds(0), "0s");
        assert_eq!(format_seconds(59_999), "59s");
    }

    #[test]
    fn format_seconds_minutes() {
        assert_eq!(format_seconds(60_000), "1m 0s");
        assert_eq!(format_seconds(125_000), "2m 5s");
        assert_eq!(format_seconds(3_600_000), "60m 0s");
    }

    fn outcome(id: &str, ok: bool, verify_passed: Option<bool>, secs: u128) -> RunOutcome {
        RunOutcome {
            run_id: id.into(),
            run_dir: std::path::PathBuf::new(),
            ok,
            verify_passed,
            sandbox_changed: None,
            duration_ms: secs * 1000,
            notes: vec!["provider=stub".into()],
            provider_error: None,
            escalation: None,
        }
    }

    fn report(outcomes: Vec<RunOutcome>) -> CharacterizeReport {
        CharacterizeReport { workload: "w".into(), outcomes }
    }

    #[test]
    fn a_passing_run_renders_the_full_report() {
        let text = render_report(&report(vec![outcome("r1", true, None, 8)]));
        assert_eq!(
            text,
            "darkmux characterize: workload `w`\n\n  ✓ r1: 8s\n      provider=stub\n\n\
             verdict: fast: single-turn dispatch in expected range for any modern Apple Silicon\n\n\
             Next steps:\n  • `darkmux run inspect <run-id>` for the per-run breakdown\n\
             \x20 • Re-run for distribution: `darkmux lab run w --repeat 5` then \
             `darkmux run compare <a> <b>` for variance\n"
        );
    }

    #[test]
    fn the_verdict_names_the_worst_outcome() {
        let v = |o: Vec<RunOutcome>| verdict(&o).unwrap();
        assert!(v(vec![outcome("a", false, Some(false), 1)]).starts_with("at least one dispatch failed"));
        let verify = v(vec![outcome("a", true, Some(true), 1), outcome("b", true, Some(false), 40)]);
        assert!(verify.starts_with("dispatch succeeded (slow: "), "{verify}");
        assert!(verify.contains("BUT the workload's verify check failed"), "{verify}");
        assert!(v(vec![outcome("a", true, None, 20)]).starts_with("ok: "));
        assert_eq!(verdict(&[]), None);
    }

    /// Why: #3039.
    #[test]
    fn an_escalated_run_is_not_marked_failed_and_the_verdict_says_escalated() {
        let mut esc = outcome("e", false, Some(false), 1);
        esc.escalation = Some("escalation_compaction_reread_loop".into());
        let text = render_report(&report(vec![esc.clone()]));
        // flow-action-guard:allow: report prose this test asserts is absent, not a flow action
        assert!(!text.contains('✗') && !text.contains("dispatch failed"), "{text}");
        assert!(text.contains("  ↑ e: 1s\n"), "{text}");
        let v = verdict(&[esc.clone()]).unwrap();
        assert!(v.starts_with("at least one dispatch escalated"), "{v}");
        assert!(!v.contains("failed"), "{v}");
        let both = verdict(&[esc, outcome("f", false, None, 1)]).unwrap();
        assert!(both.starts_with("at least one dispatch failed"), "{both}");
    }

    #[test]
    fn the_report_marks_failures_and_drops_the_rerun_hint_for_several_runs() {
        let text = render_report(&report(vec![outcome("a", false, None, 1), outcome("b", true, None, 1)]));
        assert!(text.contains("  ✗ a: 1s\n") && text.contains("  ✓ b: 1s\n"), "{text}");
        assert!(!text.contains("Re-run for distribution"), "{text}");
        let empty = render_report(&report(vec![]));
        assert!(!empty.contains("verdict:"), "{empty}");
    }

    #[test]
    #[serial_test::serial]
    fn characterize_runs_the_workload_once() {
        use crate::lab::run::run_tests::{script, Lab, Script};
        let lab = Lab::scripted(&["wchar"]);
        script(Script { ok: true, verify: Some(false), ..Default::default() });
        let r = characterize(&CharacterizeOpts {
            workload: "wchar".into(),
            profile: None,
            config: Some(lab.profiles.clone()),
        })
        .unwrap();
        assert_eq!(r.workload, "wchar");
        assert_eq!(r.outcomes.len(), 1);
        assert_eq!(crate::lab::run::exit_code(&r.outcomes), 1, "a failed verify fails characterize");
    }

    /// Why: #2986.
    #[test]
    fn an_errored_run_is_marked_with_its_error() {
        let mut errored = outcome("r2", false, None, 0);
        errored.provider_error = Some("boom".into());
        errored.notes = vec!["provider=stub".into(), "error: boom".into()];
        let text = render_report(&report(vec![errored]));
        assert!(text.contains("  ✗ r2: 0s\n      provider=stub\n      error: boom\n"), "{text}");
        assert!(text.contains("verdict: at least one dispatch failed"), "{text}");
    }

    /// The note holds an OSC 0 title, a screen clear and an OSC 52 clipboard write. Why: #3641.
    #[test]
    fn a_hostile_note_prints_inert() {
        let mut o = outcome("r1", true, Some(false), 3);
        o.notes = vec!["verify=fail (\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e})".into()];
        let text = render_report(&report(vec![o]));
        assert!(!text.chars().any(|c| (c.is_control() && c != '\n') || c == '\u{202e}'), "{text:?}");
        assert!(text.contains("      verify=fail (\\u{1b}]0;owned"), "{text}");
    }

    #[test]
    fn classify_wall_clock_buckets() {
        assert!(classify_wall_clock(5).starts_with("fast"));
        assert!(classify_wall_clock(20).starts_with("ok"));
        assert!(classify_wall_clock(60).starts_with("slow"));
        assert!(classify_wall_clock(500).starts_with("very slow"));
    }
}
