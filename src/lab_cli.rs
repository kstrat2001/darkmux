//! `darkmux lab` command handlers. `LabCmd` itself (the arg surface) lives in
//! `cli.rs`; this module owns the dispatch logic `cli::run` calls into. Each
//! `LabCmd` arm unpacks its arguments and hands them to one handler below;
//! `lab loop` (#986) lives in the `lab_loop` submodule.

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
        LabCmd::Grade { runs, fixture, record } => cmd_lab_grade(&runs, fixture.as_deref(), record),
        cmd @ LabCmd::Submit { .. } => submit::cmd_lab_submit(cmd),
    }
}

/// `lab grade`: each run's checks, and exit 1 when any run fails or cannot
/// be graded.
fn cmd_lab_grade(runs: &[String], fixture: Option<&str>, record: bool) -> Result<i32> {
    Ok(lab::grade::grade_runs(runs, fixture.map(std::path::Path::new), record))
}

/// Run a lab verb that dispatches through `lab_run` under signal handling: the one exit path every such verb
/// shares.
///
/// Installs the SIGTERM/SIGINT/SIGHUP handlers and the reap watchdog for the
/// verb's lifetime. Without them a signal kills the process with no unwind,
/// orphaning the dispatch's docker container or `curl` child (#2262, #2463).
/// `lab_run` already writes a terminal `lifecycle.json` on any dispatch
/// `Err`, and the dispatch's own bookend guard emits `dispatch.error`, so
/// the handlers and the watchdog (which kills a registered `curl` child on
/// the tool-less hosted path, see `spawn_reap_watchdog`) are all a lab verb
/// adds. Armed once, ahead of the verb's whole run loop:
/// `interrupt::is_set()` never resets, so one signal ends the whole
/// invocation.
///
/// (#2462) A verb a signal ended exits 130, matching `mission launch`, so a
/// wrapper script can tell "the operator stopped this" from a failure by
/// exit code alone. `report_*`, not the bare `reap_and_exit_on_signal`: the
/// force-exit runs before `main` prints the error, so the bare call would
/// discard the interrupt message.
fn signal_aware<T>(verb: impl FnOnce() -> Result<T>) -> Result<T> {
    crate::launch_guard::arm();
    let _reap_watchdog = crate::launch_guard::spawn_reap_watchdog();
    verb().inspect_err(crate::launch_guard::report_reap_and_exit_on_signal)
}

/// (#1465) `lab workload list`. `list_available` always includes the fixed,
/// non-empty `EMBEDDED_WORKLOADS` set, so there is no empty-list case.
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

/// `lab run <workload>`: dispatch a workload `runs` times. The launcher only;
/// reading recorded runs is `darkmux run`.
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

/// One run's line under `lab run`'s batch summary. A note can quote what a
/// verify command printed, which the model's code wrote, so the notes are
/// escaped (`escape_text`): shown, never acted on by the terminal.
fn batch_note_line(o: &lab::run::RunOutcome) -> String {
    format!("  {}: {}", o.run_id, darkmux_types::user_files::escape_text(&o.notes.join(" | ")))
}

/// `lab characterize`: a single `lab_run`, reported.
fn cmd_lab_characterize(opts: lab::characterize::CharacterizeOpts) -> Result<i32> {
    let report = signal_aware(|| lab::characterize::characterize(&opts))?;
    lab::characterize::print_report(&report);
    Ok(lab::run::exit_code(&report.outcomes))
}

/// `lab tune`: `lab_run` with `--repeat N`, reported as a distribution.
fn cmd_lab_tune(opts: lab::tune::TuneOpts) -> Result<i32> {
    let report = signal_aware(|| lab::tune::tune(&opts))?;
    lab::tune::print_report(&report);
    Ok(lab::run::exit_code(&report.outcomes))
}

/// (#1465, #491) `lab fixture list|register|unregister`.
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

/// `lab doctor`: warnings first, so actionable items aren't buried behind a
/// long list of passes (#498 QA).
fn cmd_lab_doctor() -> Result<i32> {
    let report = lab::doctor::lab_doctor()?;
    print!("{}", lab_doctor_text(&report));
    Ok(lab_doctor_exit_code(&report))
}

/// What `lab doctor` prints: warnings, then (#3830) notes, then passes, then
/// the counts. A note is printed but is not a warning.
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

/// (#3830) `lab doctor`'s exit code: 1 when anything warns, else 0. A note
/// (a pinned image a host sandbox does not use, the expected state until
/// declared runtimes land, #3831) never changes it.
fn lab_doctor_exit_code(report: &lab::doctor::DoctorReport) -> i32 {
    if report.has_warnings() { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (#3830) A note is printed, counted apart from warnings, and leaves
    /// the exit code at 0; any warning makes it 1.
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

    /// A verify note holding an OSC 0 title, a screen clear and an OSC 52
    /// clipboard write prints as text; plain notes print unchanged.
    #[test]
    fn a_batch_note_line_prints_a_hostile_note_inert() {
        let outcome = |notes: Vec<String>| lab::run::RunOutcome {
            run_id: "r1".into(),
            run_dir: std::path::PathBuf::new(),
            ok: true,
            verify_passed: Some(false),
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
