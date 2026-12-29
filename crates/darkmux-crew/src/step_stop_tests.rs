use super::*;
use crate::concurrent_dispatch::spawn_scoped_named;
use darkmux_types::test_isolation::IsolatedState;
use std::cell::Cell;

pub(crate) fn record(path: std::path::PathBuf, status: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::json!({ "status": status }).to_string()).unwrap();
}

pub(crate) fn abort_mission(run: &RunId) {
    record(crate::lifecycle::mission_path(run.mission_id().unwrap()), "aborted");
}

pub(crate) fn abort_phase(run: &RunId, phase: &str) {
    record(crate::lifecycle::phase_path(run.mission_id().unwrap(), phase), "abandoned");
}

fn run() -> RunId {
    RunId::mission("m-stop").unwrap()
}

#[test]
#[serial_test::serial]
fn an_abort_is_read_from_the_mission_first_and_then_from_its_phase() {
    let _state = IsolatedState::new();
    let read = |phase| aborted(Some("m-stop"), phase);
    assert_eq!(read(Some("p1")), None, "nothing is recorded yet");
    record(crate::lifecycle::mission_path("m-stop"), "active");
    record(crate::lifecycle::phase_path("m-stop", "p1"), "running");
    assert_eq!(read(Some("p1")), None);
    abort_phase(&run(), "p1");
    assert_eq!((read(Some("p1")), read(Some("p2")), read(None)), (Some(PHASE_ABORT), None, None));
    record(crate::lifecycle::mission_path("m-stop"), "finalized");
    assert_eq!(read(Some("p2")), None, "a finalized mission was not aborted");
    abort_mission(&run());
    assert_eq!((read(Some("p1")), read(Some("p2"))), (Some(MISSION_ABORT), Some(MISSION_ABORT)));
    assert_eq!(aborted(None, Some("p1")), None, "a run outside any mission has none to abort");
}

#[test]
#[serial_test::serial]
fn work_done_for_a_step_and_on_its_threads_sees_the_abort_of_its_phase_and_nothing_else_does() {
    let _state = IsolatedState::new();
    abort_phase(&run(), "p1");
    assert!(!is_stopped() && bail_if_stopped("x").is_ok(), "this thread works for no step");
    within(&run(), "p1", || {
        assert!(is_stopped());
        let err = bail_if_stopped("the item was not sent").unwrap_err().to_string();
        assert_eq!(err, "interrupted by `darkmux mission abort --phase`: the item was not sent");
        assert_eq!(interrupted_by(), "interrupted by `darkmux mission abort --phase`");
        let on_a_worker = std::thread::scope(|s| spawn_scoped_named(s, is_stopped).join().unwrap());
        assert!(on_a_worker, "a worker thread works for the step that spawned it");
        within(&run(), "p2", || assert!(!is_stopped(), "another phase goes on"));
        assert!(is_stopped(), "the outer step's scope is back");
    });
    assert!(!is_stopped());
}

#[test]
#[serial_test::serial]
fn a_tight_wait_rereads_the_disk_only_once_its_last_read_is_stale() {
    let _state = IsolatedState::new();
    within(&run(), "p1", || {
        assert!(!is_stopped_lately());
        abort_phase(&run(), "p1");
        assert!(!is_stopped_lately(), "the last read still stands");
        let aged = Instant::now().checked_sub(REREAD).unwrap();
        SCOPE.with_borrow_mut(|s| s.as_mut().unwrap().last_read = Some((aged, false)));
        assert!(is_stopped_lately());
    });
}

#[test]
#[serial_test::serial]
fn a_step_never_starts_after_the_abort_and_its_work_is_not_used_when_it_ends_after_it() {
    let _state = IsolatedState::new();
    let started = Cell::new(0);
    let attempt = |cleanup: bool| {
        run_step(&run(), "p1", cleanup, || {
            started.set(started.get() + 1);
            abort_phase(&run(), "p1");
            Ok("done")
        })
    };
    let cut = attempt(false).unwrap_err().to_string();
    assert!(cut.contains("darkmux mission abort --phase") && cut.contains("not used"), "{cut}");
    let refused = attempt(false).unwrap_err().to_string();
    assert!(refused.contains("the step did not start"), "{refused}");
    assert_eq!(started.get(), 1);
    assert_eq!(attempt(true).unwrap(), "done", "a cleanup step runs all the same");
}

#[test]
#[serial_test::serial]
fn a_failed_execution_names_the_abort_and_a_finished_one_does_not() {
    use darkmux_types::{execution_id::ExecutionId, session_id::SessionId};
    let _state = IsolatedState::new();
    let stop_named = |payload: Payload, phase: Option<&str>| {
        let session = SessionId::adhoc(run(), "coder", "n1".to_string());
        let rec = crate::dispatch::build_dispatch_record(
            darkmux_flow::Level::Error, "coder", &session, &ExecutionId::mint(), None, phase, payload,
        );
        match rec.payload {
            Some(Payload::DispatchError(p) | Payload::DispatchComplete(p)) => p.stop_reason,
            other => panic!("{other:?}"),
        }
    };
    let failed = || Payload::DispatchError(DispatchEndPayload::new(0));
    assert_eq!(stop_named(failed(), Some("p1")), None, "it failed by itself");
    abort_phase(&run(), "p1");
    assert_eq!(stop_named(failed(), Some("p1")).as_deref(), Some(PHASE_ABORT));
    assert_eq!(within(&run(), "p1", || stop_named(failed(), None)).as_deref(), Some(PHASE_ABORT), "the step's own phase");
    assert_eq!(stop_named(failed(), Some("p2")), None);
    abort_mission(&run());
    assert_eq!(stop_named(failed(), Some("p2")).as_deref(), Some(MISSION_ABORT));
    assert_eq!(stop_named(Payload::DispatchComplete(DispatchEndPayload::new(1)), Some("p1")), None);
    let signaled = Payload::DispatchError(DispatchEndPayload { stop_reason: Some("SIGTERM".into()), ..DispatchEndPayload::new(0) });
    assert_eq!(stop_named(signaled, Some("p1")).as_deref(), Some("SIGTERM"), "the stop it already names stands");
}

#[test]
#[serial_test::serial]
fn no_hosted_request_is_sent_for_an_aborted_phase() {
    let _state = IsolatedState::new();
    abort_phase(&run(), "p1");
    let send = || crate::dispatch_internal::remote_chat_completion("http://127.0.0.1:1/v1", None, &serde_json::json!({}), 5, None);
    let refused = |phase| within(&run(), phase, send).unwrap_err().to_string();
    assert!(refused("p1").contains("was not sent"), "{}", refused("p1"));
    assert!(!refused("p2").contains("was not sent"), "another phase's request goes out, and this one finds no server");
}
