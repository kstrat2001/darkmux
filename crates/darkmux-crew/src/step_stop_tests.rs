use super::*;
use crate::concurrent_dispatch::spawn_scoped_named;
use crate::step_kinds::{CwdPolicy, SeatClaim, StepKind, StepOutcome, StepRunCtx};
use crate::types::{Step, Task};
use darkmux_types::test_isolation::IsolatedState;
use std::cell::Cell;
use std::collections::BTreeMap;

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

struct Kind {
    cleanup: bool,
    keeps: Option<bool>,
}

impl StepKind for Kind {
    fn id(&self) -> &'static str {
        "test.kind"
    }
    fn seat(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _c: &StepRunCtx) -> SeatClaim {
        SeatClaim::NoModel
    }
    fn run(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _c: &StepRunCtx) -> anyhow::Result<StepOutcome> {
        unreachable!("the test does the work itself")
    }
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }
    fn runs_after_interrupt(&self) -> bool {
        self.cleanup
    }
    fn result_outlives_abort(&self) -> bool {
        self.keeps.unwrap_or_else(|| self.runs_after_interrupt())
    }
}

#[test]
#[serial_test::serial]
fn a_step_never_starts_after_the_abort_and_its_work_is_not_used_when_it_ends_after_it() {
    let _state = IsolatedState::new();
    let started = Cell::new(0);
    let attempt = |phase: &str, kind: Kind| {
        run_step(&run(), phase, &[], &kind, || {
            started.set(started.get() + 1);
            abort_phase(&run(), phase);
            Ok("done")
        })
    };
    let ordinary = || Kind { cleanup: false, keeps: None };
    let cut = attempt("p1", ordinary()).unwrap_err().to_string();
    assert!(cut.contains("darkmux mission abort --phase") && cut.contains("not used"), "{cut}");
    let refused = attempt("p1", ordinary()).unwrap_err().to_string();
    assert!(refused.contains("the step did not start"), "{refused}");
    assert_eq!(started.get(), 1);
    assert_eq!(attempt("p1", Kind { cleanup: true, keeps: None }).unwrap(), "done", "a cleanup step runs all the same");

    let keeps = || Kind { cleanup: false, keeps: Some(true) };
    assert_eq!(attempt("p2", keeps()).unwrap(), "done", "what it made is recorded, so the abort can delete it");
    assert!(attempt("p2", keeps()).is_err(), "it does not start after the abort either");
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

/// Why: #3763.
#[test]
#[serial_test::serial]
fn a_budget_wait_in_a_run_of_its_own_ends_with_the_phase_of_the_step_that_made_it() {
    use crate::budget::{BudgetCaller, BudgetEnv, LiveEnv};
    let _state = IsolatedState::new();
    let own = darkmux_types::session_id::SessionId::adhoc(RunId::mission("dispatch-r").unwrap(), "code-reviewer", "n1".to_string());
    let execution = darkmux_types::execution_id::ExecutionId::mint();
    let caller = BudgetCaller { session: &own, execution: &execution, role_id: None, model: None, phase_id: None, profiles_file: None };
    let why = |phase| within(&run(), phase, || LiveEnv.stop_reason(&caller));
    assert_eq!(why("p1"), None);
    abort_phase(&run(), "p1");
    assert_eq!(why("p1").as_deref(), Some("phase `p1` of mission `m-stop` is abandoned"));
    assert_eq!((why("p2"), LiveEnv.stop_reason(&caller)), (None, None));
}

/// Another call's cancel, or this one's once it returned, stops nothing here. Why: #3923.
/// Why: #4039.
#[test]
#[serial_test::serial]
fn a_sleep_ends_with_the_phase_it_works_for_and_otherwise_runs_its_length() {
    let _state = IsolatedState::new();
    let slept = |phase: &str, span: Duration| {
        let started = Instant::now();
        within(&run(), phase, || sleep(span));
        started.elapsed()
    };
    abort_phase(&run(), "p1");
    assert!(slept("p1", Duration::from_secs(20)) < Duration::from_secs(10));
    let whole = Duration::from_millis(200);
    assert!(slept("p2", whole) >= whole, "another phase goes on");
}

#[test]
#[serial_test::serial]
fn a_dropped_wait_stops_its_own_call_only() {
    let _state = IsolatedState::new();
    let (canceled, wanted) = (Wanted::default(), Wanted::default());
    let read = || {
        let run = run();
        let session = crate::test_session("n");
        let execution = darkmux_types::execution_id::ExecutionId::mint();
        let caller = crate::budget::BudgetCaller {
            role_id: None, session: &session, execution: &execution, model: None, phase_id: None, profiles_file: None,
        };
        let budget = crate::budget::BudgetEnv::stop_reason(&crate::budget::LiveEnv, &caller);
        let failed = darkmux_flow::Payload::DispatchError(DispatchEndPayload::new(0));
        let ended = crate::dispatch::build_dispatch_record(
            darkmux_flow::Level::Info, "r", &session, &execution, None, None, failed,
        );
        let Some(Payload::DispatchError(end)) = ended.payload else { panic!("a terminal") };
        within(&run, "p1", || (is_stopped(), is_stopped_lately(), bail_if_stopped("x").is_err(), budget.is_some(), end.stop_reason))
    };
    let goes_on = (false, false, false, false, None);
    let (of_canceled, of_wanted) = (canceled.call(read), wanted.call(read));
    let panics = canceled.call(|| panic!("the call failed"));
    drop(canceled);
    assert_eq!(of_canceled(), (true, true, true, true, Some("interrupted".to_string())));
    assert_eq!(of_wanted(), goes_on);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(panics));
    assert_eq!(read(), goes_on, "the thread is reused");
}

#[test]
fn a_canceled_call_says_so() {
    let wanted = Wanted::default();
    let said = wanted.call(interrupted_by);
    drop(wanted);
    assert_eq!(said(), CANCELED);
}
