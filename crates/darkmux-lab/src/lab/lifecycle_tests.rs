//! One test per exit path a process can observe: a corrupted record is worse than a crash, since nothing reports it.

use super::*;
use tempfile::TempDir;

fn status_of(dir: &Path) -> LifecycleStatus {
    read(dir).expect("a lifecycle record must exist").status
}

#[test]
fn start_writes_the_running_bookend_before_any_work() {
    let tmp = TempDir::new().unwrap();
    let _guard = RunLifecycle::start(tmp.path(), "run-1", "long-agentic", "coder").unwrap();

    let rec = read(tmp.path()).expect("record written at start, not at end");
    assert_eq!(rec.status, LifecycleStatus::Running);
    assert_eq!(rec.run_id, "run-1");
    assert_eq!(rec.kind, "lab", "the scan keys on this to classify the run");
    assert_eq!(rec.workload, "long-agentic");
    assert_eq!(rec.profile, "coder");
    assert!(rec.ended_at_ms.is_none());
    std::mem::forget(_guard); // this test is about START only
}

#[test]
fn explicit_completion_is_terminal() {
    let tmp = TempDir::new().unwrap();
    RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap().finish_complete();
    assert_eq!(status_of(tmp.path()), LifecycleStatus::Complete);
    assert!(read(tmp.path()).unwrap().ended_at_ms.is_some());
}

#[test]
fn explicit_error_records_the_reason() {
    let tmp = TempDir::new().unwrap();
    RunLifecycle::start(tmp.path(), "r", "w", "p")
        .unwrap()
        .finish_error("dispatching to model: qwen/example-27b");

    let rec = read(tmp.path()).unwrap();
    assert_eq!(rec.status, LifecycleStatus::Error);
    assert_eq!(
        rec.error.as_deref(),
        Some("dispatching to model: qwen/example-27b"),
        "an errored run must say WHY, not merely that it stopped"
    );
}

/// Why: #2986.
#[test]
fn an_error_record_keeps_the_cause_chain_on_one_bounded_line() {
    let tmp = TempDir::new().unwrap();
    let e = anyhow::anyhow!("connection refused\n  at 127.0.0.1:1").context("internal-runtime dispatch via lab harness");
    RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap().finish_error(&e);
    assert_eq!(
        read(tmp.path()).unwrap().error.as_deref(),
        Some("internal-runtime dispatch via lab harness: connection refused at 127.0.0.1:1")
    );

    let tmp = TempDir::new().unwrap();
    let huge = anyhow::anyhow!("é".repeat(10_000));
    RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap().finish_interrupted(&huge);
    let rec = read(tmp.path()).unwrap().error.unwrap();
    assert!(rec.len() <= ERROR_RECORD_MAX_BYTES, "{}", rec.len());
    assert!(rec.ends_with('…') && rec.starts_with("éé"), "{rec}");
}

/// Why: #2462.
#[test]
fn explicit_interrupted_records_the_reason() {
    let tmp = TempDir::new().unwrap();
    RunLifecycle::start(tmp.path(), "r", "w", "p")
        .unwrap()
        .finish_interrupted("hosted dispatch interrupted by an operator signal (SIGTERM)");

    let rec = read(tmp.path()).unwrap();
    assert_eq!(
        rec.status,
        LifecycleStatus::Interrupted,
        "a signal-caused failure must not be archived as Error — that is precisely the \
         evidence-pointing-at-the-wrong-cause bug #2462 is about"
    );
    assert_eq!(
        rec.error.as_deref(),
        Some("hosted dispatch interrupted by an operator signal (SIGTERM)"),
        "the WHY must survive, same as finish_error"
    );
    assert!(rec.ended_at_ms.is_some());
}


fn lab_session(nonce: &str) -> darkmux_types::session_id::SessionId {
    darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::lab("r").unwrap(), "coder", nonce)
}

/// Why: #2511.
#[test]
fn set_session_id_attaches_it_while_still_running() {
    let tmp = TempDir::new().unwrap();
    let mut lc = RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap();
    lc.set_session_id(&lab_session("darkmux-coding-demo-123"));

    let rec = read(tmp.path()).expect("record must exist");
    assert_eq!(rec.status, LifecycleStatus::Running, "attaching the id must not terminate the run");
    assert_eq!(rec.session_id.as_deref(), Some(lab_session("darkmux-coding-demo-123").wire().as_str()));
    std::mem::forget(lc); // this test is about the mid-run write only
}

#[test]
fn set_session_id_survives_the_terminal_write() {
    let tmp = TempDir::new().unwrap();
    let mut lc = RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap();
    lc.set_session_id(&lab_session("darkmux-prompt-demo-456"));
    lc.finish_complete();

    let rec = read(tmp.path()).unwrap();
    assert_eq!(rec.status, LifecycleStatus::Complete);
    assert_eq!(
        rec.session_id.as_deref(),
        Some(lab_session("darkmux-prompt-demo-456").wire().as_str()),
        "the terminal write must not erase a session id set earlier in the run"
    );
}

/// Why: #2511.
#[test]
fn a_run_that_never_mints_a_session_id_never_gains_one() {
    let tmp = TempDir::new().unwrap();
    RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap().finish_complete();

    let rec = read(tmp.path()).unwrap();
    assert_eq!(rec.status, LifecycleStatus::Complete);
    assert_eq!(
        rec.session_id, None,
        "no mint call means nothing to claim — never a fallback to the run id \
         or any other guessable string"
    );
}

/// Debug builds only: `debug_assert!` compiles out under `--release`. Why: #2847.
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "AT MOST ONCE")]
fn set_session_id_called_twice_panics_in_a_debug_build() {
    let tmp = TempDir::new().unwrap();
    let mut lc = RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap();
    lc.set_session_id(&lab_session("darkmux-coding-first-1"));
    lc.set_session_id(&lab_session("darkmux-coding-second-1"));
    std::mem::forget(lc);
}

/// Why: #2511.
#[test]
fn set_session_id_called_twice_keeps_the_first_value_past_the_assertion() {
    let tmp = TempDir::new().unwrap();
    let mut lc = RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap();
    lc.set_session_id(&lab_session("darkmux-coding-first-2"));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        lc.set_session_id(&lab_session("darkmux-coding-second-2"));
    }));
    // The panic depends on the profile; the first value standing does not. Why: #2847.
    if cfg!(debug_assertions) {
        assert!(result.is_err(), "the debug build must have asserted on the second call");
    } else {
        assert!(result.is_ok(), "release compiles the debug assertion out, so the second call must return normally");
    }
    assert_eq!(
        read(tmp.path()).unwrap().session_id.as_deref(),
        Some(lab_session("darkmux-coding-first-2").wire().as_str()),
        "the record on disk must still hold the FIRST claimed session, not the second"
    );
    std::mem::forget(lc);
}


#[test]
fn early_return_leaves_interrupted_not_running() {
    // The bare `return` is the exit path under test, so `needless_return` is wrong here.
    #[allow(clippy::needless_return)]
    fn bails_out(dir: &Path) {
        let _lc = RunLifecycle::start(dir, "r", "w", "p").unwrap();
        return; // the shape of every guard clause in a long function
    }
    let tmp = TempDir::new().unwrap();
    bails_out(tmp.path());
    assert_eq!(
        status_of(tmp.path()),
        LifecycleStatus::Interrupted,
        "a run abandoned by an early return must not still read as live"
    );
}

#[test]
fn question_mark_propagation_leaves_interrupted() {
    fn fails(dir: &Path) -> Result<()> {
        let _lc = RunLifecycle::start(dir, "r", "w", "p")?;
        // The real shape: `with_provider(..)??` propagates straight out of `lab_run`.
        Err(anyhow::anyhow!("provider blew up"))?;
        unreachable!()
    }
    let tmp = TempDir::new().unwrap();
    assert!(fails(tmp.path()).is_err());
    assert_eq!(status_of(tmp.path()), LifecycleStatus::Interrupted);
}

#[test]
fn unwinding_panic_leaves_interrupted() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_path_buf();
    let res = std::panic::catch_unwind(move || {
        let _lc = RunLifecycle::start(&dir, "r", "w", "p").unwrap();
        panic!("provider panicked mid-run");
    });
    assert!(res.is_err(), "the panic must actually have happened");
    assert_eq!(
        status_of(tmp.path()),
        LifecycleStatus::Interrupted,
        "Drop runs while unwinding — a panicked run must not read as live"
    );
}

#[test]
fn a_finished_run_is_not_reopened_by_drop() {
    let tmp = TempDir::new().unwrap();
    RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap().finish_error("real cause");

    let rec = read(tmp.path()).unwrap();
    assert_eq!(rec.status, LifecycleStatus::Error, "Drop must not overwrite a terminal status");
    assert_eq!(rec.error.as_deref(), Some("real cause"), "nor erase the reason");
}


#[test]
fn a_malformed_record_reads_as_absent_rather_than_failing_the_scan() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join(LIFECYCLE_FILE), b"{ truncated").unwrap();
    assert!(
        read(tmp.path()).is_none(),
        "one bad file must not be able to fail a whole lab-dir scan"
    );
}

#[test]
fn a_status_from_a_newer_writer_reads_as_unknown_not_a_parse_error() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join(LIFECYCLE_FILE),
        br#"{"schema_version":"9.9","run_id":"r","kind":"lab","workload":"w",
             "profile":"p","started_at_ms":1,"status":"quantum_superposition"}"#,
    )
    .unwrap();

    let rec = read(tmp.path()).expect("lenient on read — a newer status still parses");
    assert_eq!(rec.status, LifecycleStatus::Unknown);
    assert!(
        !rec.status.is_terminal(),
        "an uninterpretable status must never be treated as a terminal verdict"
    );
}

#[test]
fn the_write_is_atomic_and_leaves_no_temp_behind() {
    let tmp = TempDir::new().unwrap();
    RunLifecycle::start(tmp.path(), "r", "w", "p").unwrap().finish_complete();

    let leftovers: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
}
