
pub(crate) mod lab_loop;
pub(crate) mod submit;

use anyhow::Result;

use crate::cli::{FixtureCmd, LabCmd, ProfilesFileArg, WorkloadCmd};
use crate::lab;

pub(crate) fn cmd_lab(sub: LabCmd) -> Result<i32> {
    match sub {
        LabCmd::Workload { sub } => cmd_lab_workload(sub),
        LabCmd::Run {
            workload,
            profile,
            repeat,
            profiles: ProfilesFileArg { profiles },
            quiet,
        } => cmd_lab_run_dispatch(workload, profile, repeat, profiles, quiet),
        LabCmd::Loop {
            workload,
            profile,
            profiles,
            max_turns,
            max_tokens,
            timeout,
            compact_threshold_tokens,
            compact_threshold_ratio,
            compact_strategy,
            bail_after_compactions,
            context_window,
            ab,
            inject_from_mission,
            json,
        } => lab_loop::cmd_lab_loop(lab_loop::LabLoopArgs {
            workload,
            profile,
            profiles,
            max_turns,
            max_tokens,
            timeout,
            compact_threshold_tokens,
            compact_threshold_ratio,
            compact_strategy,
            bail_after_compactions,
            context_window,
            ab,
            inject_from_mission,
            json,
        }),
        LabCmd::Characterize {
            workload,
            profile,
            profiles: ProfilesFileArg { profiles },
        } => cmd_lab_characterize(lab::characterize::CharacterizeOpts {
            workload,
            profile,
            config: profiles,
        }),
        LabCmd::Tune {
            workload,
            profile,
            repeat,
            profiles: ProfilesFileArg { profiles },
        } => cmd_lab_tune(lab::tune::TuneOpts {
            workload,
            profile,
            runs: repeat,
            config: profiles,
        }),
        LabCmd::Fixture { sub } => cmd_lab_fixture(sub),
        LabCmd::Doctor => cmd_lab_doctor(),
        LabCmd::Grade { runs, fixture, record, regrade } => {
            let recording = regrade.as_deref().map_or_else(|| record.into(), lab::grade::Recording::Regrade);
            Ok(lab::grade::grade_runs(&runs, fixture.as_deref().map(std::path::Path::new), recording))
        }
        cmd @ LabCmd::Submit { .. } => submit::cmd_lab_submit(cmd),
    }
}

/// Without the handlers a signal kills the process with no unwind, orphaning the dispatch's children.
/// A verb a signal ended exits 130, like `mission launch`; `report_*` keeps the interrupt message. Why: #2262, #2462.
fn signal_aware<T>(verb: impl FnOnce() -> Result<T>) -> Result<T> {
    crate::launch_guard::arm();
    let _reap_watchdog = crate::launch_guard::spawn_reap_watchdog();
    verb().inspect_err(crate::launch_guard::report_reap_and_exit_on_signal)
}

fn cmd_lab_workload(sub: WorkloadCmd) -> Result<i32> {
    match sub {
        WorkloadCmd::List => {
            for id in lab::run::lab_workloads() {
                println!("{id}");
            }
            Ok(0)
        }
    }
}

fn cmd_lab_run_dispatch(
    workload: String,
    profile: Option<String>,
    runs: u32,
    profiles: Option<String>,
    quiet: bool,
) -> Result<i32> {
    let outcomes = signal_aware(|| {
        lab::run::lab_run(lab::run::RunOpts {
            workload_id: workload,
            profile_name: profile,
            runs,
            config_path: profiles,
            quiet,
            loop_override: None,
            inject_context: None,
            loop_caps: Vec::new(),
        })
    })?;
    if !quiet {
        println!("\n{}", lab::run::batch_summary(&outcomes));
        for o in &outcomes {
            println!("{}", batch_note_line(o));
        }
    }
    Ok(lab::run::exit_code(&outcomes))
}

/// A note can quote what a verify command printed, so notes are escaped. Why: #3641.
fn batch_note_line(o: &lab::run::RunOutcome) -> String {
    format!("  {}: {}", o.run_id, darkmux_types::user_files::escape_text(&o.notes.join(" | ")))
}

fn cmd_lab_characterize(opts: lab::characterize::CharacterizeOpts) -> Result<i32> {
    let report = signal_aware(|| lab::characterize::characterize(&opts))?;
    lab::characterize::print_report(&report);
    Ok(lab::run::exit_code(&report.outcomes))
}

fn cmd_lab_tune(opts: lab::tune::TuneOpts) -> Result<i32> {
    let report = signal_aware(|| lab::tune::tune(&opts))?;
    lab::tune::print_report(&report);
    Ok(lab::run::exit_code(&report.outcomes))
}

fn cmd_lab_fixture(sub: FixtureCmd) -> Result<i32> {
    let msg = match sub {
        FixtureCmd::List => lab::fixture_cli::cmd_list()?,
        FixtureCmd::Register {
            path,
            name,
            force,
            if_absent,
        } => lab::fixture_cli::cmd_register(&path, name, force, if_absent)?,
        FixtureCmd::Unregister { name } => lab::fixture_cli::cmd_unregister(&name)?,
    };
    println!("{msg}");
    Ok(0)
}

/// Warnings first, so actionable items are not buried behind passes. Why: #498.
fn cmd_lab_doctor() -> Result<i32> {
    let report = lab::doctor::lab_doctor()?;
    print!("{}", lab_doctor_text(&report));
    Ok(lab_doctor_exit_code(&report))
}

fn lab_doctor_text(report: &lab::doctor::DoctorReport) -> String {
    let mut out = String::new();
    for w in &report.warnings {
        out.push_str(&format!("[warn] {w}\n"));
    }
    for n in &report.notes {
        out.push_str(&format!("[note] {n}\n"));
    }
    for p in &report.passes {
        out.push_str(&format!("[ok]  {p}\n"));
    }
    let notes = match report.notes.len() {
        0 => String::new(),
        1 => ", 1 note".to_string(),
        n => format!(", {n} notes"),
    };
    out.push_str(&format!(
        "\n{} pass, {} warn{notes} ({} fixture{} checked)\n",
        report.passes.len(),
        report.warnings.len(),
        report.fixture_count,
        if report.fixture_count == 1 { "" } else { "s" }
    ));
    out
}

/// A note never changes the exit code. Why: #3830.
fn lab_doctor_exit_code(report: &lab::doctor::DoctorReport) -> i32 {
    if report.has_warnings() { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3830.
    #[test]
    fn a_lab_doctor_note_is_printed_but_never_fails_the_command() {
        let report = |warnings: &[&str], notes: &[&str]| lab::doctor::DoctorReport {
            registry_present: true,
            fixture_count: 1,
            warnings: warnings.iter().map(|w| w.to_string()).collect(),
            passes: vec!["fx ok".into()],
            notes: notes.iter().map(|n| n.to_string()).collect(),
        };
        let noted = report(&[], &["workload `w`: the image is not used"]);
        assert_eq!(lab_doctor_exit_code(&noted), 0, "a note alone exits 0");
        let text = lab_doctor_text(&noted);
        assert!(text.contains("[note] workload `w`: the image is not used"), "{text}");
        assert!(text.contains("1 pass, 0 warn, 1 note (1 fixture checked)"), "{text}");
        let warned = report(&["drift"], &["workload `w`: the image is not used"]);
        assert_eq!(lab_doctor_exit_code(&warned), 1, "a warning still fails it");
        assert!(lab_doctor_text(&warned).contains("[warn] drift"));
        let clean = report(&[], &[]);
        assert_eq!(lab_doctor_exit_code(&clean), 0);
        assert!(lab_doctor_text(&clean).contains("1 pass, 0 warn (1 fixture checked)"), "no note count when there is none");
    }

    #[test]
    fn a_batch_note_line_prints_a_hostile_note_inert() {
        let outcome = |notes: Vec<String>| lab::run::RunOutcome {
            run_id: "r1".into(),
            run_dir: std::path::PathBuf::new(),
            ok: true,
            verify_passed: Some(false),
            sandbox_changed: None,
            duration_ms: 0,
            notes,
            provider_error: None,
            escalation: None,
        };
        let inert = |t: &str| !t.chars().any(|c| (c.is_control() && c != '\n' && c != '\t') || c == '\u{202e}');
        let line = batch_note_line(&outcome(vec![format!("verify=fail ({})", "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}")]));
        assert!(inert(&line), "{line:?}");
        assert_eq!(batch_note_line(&outcome(vec!["provider=stub".into(), "café 日本語".into()])), "  r1: provider=stub | café 日本語");
    }
}
