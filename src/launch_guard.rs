//! The finalize guard every `mission launch` launcher shares: SIGINT, SIGTERM and SIGHUP, always.
//! `Drop` reaps registered children by pid, never by process group. Why: #2131, #2248.

#[cfg(test)]
use std::any::Any;

/// Idempotent, and never touches this process's own group (see `darkmux_types::child_registry`). Why: #2124.
pub(crate) fn arm() {
    darkmux_types::interrupt::install();
    darkmux_types::interrupt::install_term();
    darkmux_types::interrupt::install_hup();
}

/// For a dispatch with no poll seam of its own: the hosted path blocks in one wait nothing watches.
/// Skipped under `cfg(test)`; a live proof spawns the compiled binary. Why: #2262, #3087.
pub(crate) fn spawn_reap_watchdog() -> WatchdogStopGuard {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = WatchdogStopGuard(std::sync::Arc::clone(&stop));
    if !cfg!(test) {
        std::thread::spawn(move || {
            while !darkmux_types::interrupt::is_set() {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            loop {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                darkmux_types::child_registry::kill_all(darkmux_types::child_registry::SIGKILL);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
    }
    guard
}

pub(crate) struct WatchdogStopGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for WatchdogStopGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

const ABORT_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// `darkmux mission abort` runs in another process and signals nothing: this reads what it wrote, so a launch with a
/// step in flight stops as on a signal. Skipped under `cfg(test)`, as [`spawn_reap_watchdog`] is. Why: #3763.
pub(crate) fn spawn_abort_watcher(mission_id: Option<&str>) -> WatchdogStopGuard {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = WatchdogStopGuard(std::sync::Arc::clone(&stop));
    if !cfg!(test) {
        let mission_id = mission_id.map(str::to_string);
        std::thread::spawn(move || watch_for_abort(mission_id.as_deref(), &stop, ABORT_POLL));
    }
    guard
}

fn watch_for_abort(mission_id: Option<&str>, stop: &std::sync::atomic::AtomicBool, poll: std::time::Duration) {
    let over = || stop.load(std::sync::atomic::Ordering::SeqCst) || darkmux_types::interrupt::is_set();
    while !over() && !note_mission_abort(mission_id) {
        std::thread::sleep(poll);
    }
}

pub(crate) fn note_mission_abort(mission_id: Option<&str>) -> bool {
    let aborted = crate::crew::step_stop::aborted(mission_id, None).is_some();
    if aborted && darkmux_types::interrupt::mark_mission_aborted() {
        eprintln!("{}", darkmux_types::style::warn("the mission was aborted (`darkmux mission abort`): no further step starts"));
    }
    aborted
}

/// Call once the terminal record is durable: killing a child does not end this process, so it exits `128 + signo` here.
/// A no-op with no signal observed. When not to call it: #2462, #2477.
pub(crate) fn reap_and_exit_on_signal() {
    if !darkmux_types::interrupt::is_set() {
        return;
    }
    darkmux_types::child_registry::kill_all(darkmux_types::child_registry::SIGKILL);
    if let Some(code) = signal_exit_code() {
        std::process::exit(code);
    }
}

/// `None` for the run's own wall-clock bound: it raises the same flag, but it is not a signal. Why: #3073.
fn signal_exit_code() -> Option<i32> {
    darkmux_types::interrupt::stop_reason()?;
    Some(128 + darkmux_types::interrupt::received_signal().unwrap_or(libc::SIGINT))
}

/// `code`, unless a signal is why it failed. For a caller that returns its exit code. Why: #3732.
pub(crate) fn failure_exit_code(code: i32) -> i32 {
    signal_exit_code().unwrap_or(code)
}

/// Prints the `Err` first: the exit would skip `main`'s report and lose it.
/// Through [`crate::multicall::error_report`], byte-for-byte what `main` prints. Why: #2462.
pub(crate) fn report_reap_and_exit_on_signal(err: &anyhow::Error) {
    if !darkmux_types::interrupt::is_set() {
        return;
    }
    // The run's own bound raised the flag: the `Err` reaches `main`, which prints it once.
    if signal_exit_code().is_some() {
        eprintln!("{}", signal_error_line(err));
    }
    reap_and_exit_on_signal();
}

/// Escaped as `main` prints it: an endpoint's reply quoted in the error cannot drive the terminal.
fn signal_error_line(err: &anyhow::Error) -> String {
    crate::multicall::error_report(err)
}

/// Any exit after a launcher mints its records leaves a terminal record, never a mission stuck `Active`.
/// `close` disarms; `Drop` writes the generic abort record. Why: #2131.
pub(crate) struct LaunchFinalizeGuard<A: FnMut()> {
    armed: bool,
    abort_writer: A,
}

impl<A: FnMut()> LaunchFinalizeGuard<A> {
    /// Called only from `Drop` while still armed: it must not assume the run's real outcome.
    pub(crate) fn new(abort_writer: A) -> Self {
        Self { armed: true, abort_writer }
    }

    pub(crate) fn close<T>(&mut self, writer: impl FnOnce() -> T) -> T {
        self.armed = false;
        writer()
    }
}

impl<A: FnMut()> Drop for LaunchFinalizeGuard<A> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        (self.abort_writer)();
        // Reaps but never exits: `Drop` can fire mid-unwind, from a test or a caller with more cleanup of its own.
        darkmux_types::child_registry::kill_all(darkmux_types::child_registry::SIGKILL);
    }
}

/// Distinct from `interrupt::is_set()`, which the bound's watchdog also sets. Never resets in production. Why: #2678.
pub(crate) fn wall_clock_exceeded() -> bool {
    darkmux_types::interrupt::bound_exceeded()
}

/// The bound sets the same interrupt flag by design, but its outcome is `Degraded`, not an error. Why: #2678, #3074.
pub(crate) fn bail_if_operator_signal(context: &str) -> anyhow::Result<()> {
    if wall_clock_exceeded() {
        return Ok(());
    }
    darkmux_types::interrupt::bail_if_set(context)
}

#[cfg(test)]
pub(crate) fn reset_wall_clock_exceeded_for_test() {
    darkmux_types::interrupt::set_bound_exceeded_for_test(false);
}

#[cfg(test)]
pub(crate) fn mark_wall_clock_exceeded_for_test() {
    darkmux_types::interrupt::set_bound_exceeded_for_test(true);
}

/// Its own type: the two guard different threads with different exit conditions.
pub(crate) struct WallClockStopGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for WallClockStopGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// At expiry it marks the run interrupted, so every `is_set()` consumer stops as on a SIGTERM; `0` spawns nothing.
/// `started` is the caller's run-start clock, so the bound and the recorded duration share one instant. Why: #2678.
pub(crate) fn spawn_wall_clock_watchdog(started: std::time::Instant, bound_seconds: u64) -> Option<WallClockStopGuard> {
    if bound_seconds == 0 {
        return None;
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = WallClockStopGuard(std::sync::Arc::clone(&stop));
    if !cfg!(test) {
        // Time darkmux itself held the run does not count against its bound. Why: #2902.
        let paused_at_start = darkmux_types::run_pause::total_ms();
        std::thread::spawn(move || {
            loop {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let held = darkmux_types::run_pause::total_ms().saturating_sub(paused_at_start);
                if std::time::Instant::now() >= wall_clock_deadline(started, bound_seconds, held) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            if stop.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            mark_bound_fired();
        });
    }
    Some(guard)
}

/// An operator signal that landed first stays the cause. Why: #3074.
fn mark_bound_fired() {
    darkmux_types::interrupt::mark_bound_exceeded();
}

/// Held time extends the deadline, so the operator's own budget never trips the run's time limit. Why: #2902.
pub(crate) fn wall_clock_deadline(started: std::time::Instant, bound_seconds: u64, held_ms: u64) -> std::time::Instant {
    started + std::time::Duration::from_secs(bound_seconds) + std::time::Duration::from_millis(held_ms)
}

#[cfg(test)]
pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crew;
    use std::cell::RefCell;

    #[test]
    fn close_disarms_so_drop_never_calls_the_abort_writer() {
        let abort_calls = RefCell::new(0u32);
        let close_calls = RefCell::new(0u32);
        {
            let mut guard = LaunchFinalizeGuard::new(|| {
                *abort_calls.borrow_mut() += 1;
            });
            guard.close(|| {
                *close_calls.borrow_mut() += 1;
            });
        }
        assert_eq!(*close_calls.borrow(), 1, "close's writer must run exactly once");
        assert_eq!(*abort_calls.borrow(), 0, "a disarmed guard must never invoke the abort writer on Drop");
    }

    /// A watchdog left running reaps the next run's children. Why: #3710.
    #[test]
    fn dropping_a_stop_guard_tells_its_thread_to_end() {
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
        let (reap, clock) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        drop((WatchdogStopGuard(Arc::clone(&reap)), WallClockStopGuard(Arc::clone(&clock))));
        assert!(reap.load(Ordering::SeqCst), "the reap watchdog");
        assert!(clock.load(Ordering::SeqCst), "the wall-clock watchdog");
    }

    #[test]
    fn the_abort_watcher_ends_once_its_launch_has() {
        let (ended, seen) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            watch_for_abort(None, &std::sync::atomic::AtomicBool::new(true), std::time::Duration::from_millis(1));
            let _ = ended.send(());
        });
        seen.recv_timeout(std::time::Duration::from_secs(10)).expect("the watcher outlived its launch");
    }

    /// Why: #2678.
    #[test]
    fn spawn_wall_clock_watchdog_with_zero_bound_spawns_nothing() {
        assert!(
            spawn_wall_clock_watchdog(std::time::Instant::now(), 0).is_none(),
            "a `0` bound must be a documented no-op, never a real (or instant) deadline"
        );
    }

    /// Why: #2902.
    #[test]
    fn a_budget_hold_extends_the_wall_clock_deadline_by_the_time_held() {
        let t0 = std::time::Instant::now();
        assert_eq!(wall_clock_deadline(t0, 60, 0), t0 + std::time::Duration::from_secs(60));
        assert_eq!(wall_clock_deadline(t0, 60, 90_000), t0 + std::time::Duration::from_secs(150));
        // The watchdog thread is skipped in tests: its source must use the extended deadline.
        let src = include_str!("launch_guard.rs");
        let body = &src[src.find("fn spawn_wall_clock_watchdog(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("wall_clock_deadline(started, bound_seconds, held)"), "the thread uses the extended deadline");
        assert!(body.contains("run_pause::total_ms().saturating_sub(paused_at_start)"), "re-read every tick");
    }

    #[test]
    fn spawn_wall_clock_watchdog_with_nonzero_bound_engages() {
        assert!(
            spawn_wall_clock_watchdog(std::time::Instant::now(), 3600).is_some(),
            "a non-zero bound must return a live guard, not the zero-bound no-op"
        );
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn the_bound_firing_after_an_operator_signal_is_not_recorded_as_the_cause() {
        // It raises the process-wide interrupt flag. Why: #3100.
        darkmux_types::run_in_own_process!();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::simulate_sigterm_for_test();
        mark_bound_fired();
        let after_signal = wall_clock_exceeded();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        mark_bound_fired();
        let alone = wall_clock_exceeded();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        assert!(!after_signal, "(#3074) an operator signal came first: the bound is not the cause");
        assert!(alone, "no signal: the bound is the cause");
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_watched_mission_stops_this_process_once_it_reads_aborted_and_never_before() {
        use std::sync::atomic::{AtomicBool, Ordering};
        // It raises the process-wide interrupt flag. Why: #3100.
        darkmux_types::run_in_own_process!();
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        darkmux_types::interrupt::reset_for_test();
        let poll = std::time::Duration::from_millis(5);
        let path = crew::lifecycle::mission_path("m-watched");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"status":"active"}"#).unwrap();

        let over = AtomicBool::new(false);
        std::thread::scope(|s| {
            let watcher = s.spawn(|| watch_for_abort(Some("m-watched"), &over, poll));
            std::thread::sleep(poll * 10);
            assert!(!watcher.is_finished() && !darkmux_types::interrupt::is_set(), "the mission still runs");
            over.store(true, Ordering::SeqCst);
            watcher.join().unwrap();
        });
        assert!(!darkmux_types::interrupt::is_set(), "a launch that ended by itself was not stopped");
        assert!(!note_mission_abort(Some("m-watched")));

        std::fs::write(&path, r#"{"status":"aborted"}"#).unwrap();
        watch_for_abort(Some("m-watched"), &AtomicBool::new(false), poll);
        let (stop, code) = (darkmux_types::interrupt::stop_reason(), signal_exit_code());
        darkmux_types::interrupt::reset_for_test();
        assert_eq!((stop, code), (Some("darkmux mission abort"), Some(130)));
    }

    /// Why: #2462.
    #[test]
    #[serial_test::serial]
    fn a_wall_clock_bound_is_never_named_as_the_operators_stop() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        mark_bound_fired();
        let bound = darkmux_types::interrupt::stop_reason();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::simulate_sigterm_for_test();
        mark_bound_fired();
        let signal_then_bound = darkmux_types::interrupt::stop_reason();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        assert_eq!(bound, None, "the run's own bound fired: nobody stopped it");
        assert_eq!(signal_then_bound, Some("SIGTERM"), "the operator's signal came first: it is the stop");
    }

    #[test]
    #[serial_test::serial]
    fn a_wall_clock_bound_is_not_a_signals_exit_code() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        let none = signal_exit_code();
        mark_bound_fired();
        let bound = signal_exit_code();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::simulate_sigterm_for_test();
        let sigterm = signal_exit_code();
        reset_wall_clock_exceeded_for_test();
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::raise_for_test();
        let host_shutdown = signal_exit_code();
        darkmux_types::interrupt::reset_for_test();
        assert_eq!((none, bound, sigterm, host_shutdown), (None, None, Some(143), Some(130)));
    }

    /// Why: #2678.
    #[test]
    #[serial_test::serial]
    fn wall_clock_exceeded_reflects_the_test_only_flag() {
        reset_wall_clock_exceeded_for_test();
        assert!(!wall_clock_exceeded(), "must start clear");
        mark_wall_clock_exceeded_for_test();
        assert!(wall_clock_exceeded(), "must flip once the bound is marked exceeded");
        reset_wall_clock_exceeded_for_test();
        assert!(!wall_clock_exceeded(), "must clear for the next test in this process");
    }

    /// Serial: an armed `Drop` kills every registered pid, another test's live child included. Why: #2671.
    #[test]
    #[serial_test::serial] // `child_registry` is process-wide — see doc above
    fn drop_without_close_invokes_the_abort_writer_exactly_once() {
        let abort_calls = RefCell::new(0u32);
        {
            let _guard = LaunchFinalizeGuard::new(|| {
                *abort_calls.borrow_mut() += 1;
            });
            // No `close()`: the guard drops still armed.
        }
        assert_eq!(*abort_calls.borrow(), 1, "an un-closed guard must invoke the abort writer exactly once on Drop");
    }

    #[test]
    fn close_returns_the_writers_value() {
        let mut guard = LaunchFinalizeGuard::new(|| {});
        let value = guard.close(|| 42i32);
        assert_eq!(value, 42);
    }

    /// Restores the real signal dispositions `arm()` installs, on every exit from the test. Why: #2131.
    struct RestoreSignalsGuard;

    impl Drop for RestoreSignalsGuard {
        fn drop(&mut self) {
            darkmux_types::interrupt::restore_default_for_test();
            darkmux_types::interrupt::reset_for_test();
        }
    }

    #[test]
    #[serial_test::serial]
    fn arm_installs_real_sigterm_and_sighup_handlers() {
        // It raises the process-wide interrupt flag. Why: #3100.
        darkmux_types::run_in_own_process!();
        darkmux_types::interrupt::reset_for_test();
        let _restore = RestoreSignalsGuard;
        arm();
        let pid = std::process::id().to_string();

        assert!(
            std::process::Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .expect("kill(1) must be runnable in this test environment")
                .success(),
            "kill -TERM must succeed sending a real signal to this process"
        );
        assert!(
            wait_for_interrupt(),
            "arm() must install a REAL SIGTERM handler — is_set() never flipped after a real \
             SIGTERM was delivered"
        );
        darkmux_types::interrupt::reset_for_test();

        assert!(
            std::process::Command::new("kill")
                .args(["-HUP", &pid])
                .status()
                .expect("kill(1) must be runnable in this test environment")
                .success(),
            "kill -HUP must succeed sending a real signal to this process"
        );
        assert!(
            wait_for_interrupt(),
            "arm() must install a REAL SIGHUP handler — is_set() never flipped after a real \
             SIGHUP was delivered"
        );
    }

    /// A real signal lands asynchronously: poll briefly.
    fn wait_for_interrupt() -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if darkmux_types::interrupt::is_set() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        darkmux_types::interrupt::is_set()
    }


    #[test]
    fn panic_message_reads_a_str_payload() {
        let payload: Box<dyn Any + Send> = Box::new("boom");
        assert_eq!(panic_message(&*payload), "boom");
    }

    #[test]
    fn panic_message_reads_a_string_payload() {
        let payload: Box<dyn Any + Send> = Box::new("boom".to_string());
        assert_eq!(panic_message(&*payload), "boom");
    }

    #[test]
    fn panic_message_names_an_unrecognized_payload_honestly() {
        let payload: Box<dyn Any + Send> = Box::new(42i32);
        assert_eq!(panic_message(&*payload), "unknown panic payload");
    }

    /// Every wave joins inside `std::thread::scope`, so `Drop` cannot fire while a dispatch is live. Why: #2248, #2671.
    #[test]
    #[serial_test::serial] // `child_registry` is process-wide
    #[cfg(unix)]
    fn run_step_graph_actually_runs_the_real_wave_loop_and_drop_finds_no_live_child() {
        darkmux_types::child_registry::reset_for_test();

        let task = crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: crew::types::default_run_on(),
            id: "t1".to_string(),
            phase_id: "p1".to_string(),
            description: "shell".to_string(),
            display_name: None,
            step_ids: vec!["s1".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let step = crew::types::Step {
            id: "s1".to_string(),
            task_id: "t1".to_string(),
            gate: None,
            kind: "procedural.shell".to_string(),
            status: crew::types::NodeStatus::Planned,
            // `sh -c` execs without a fork, so `$$` is the pid `child_registry` registered.
            config: serde_json::json!({"command": "echo pid=$$; sleep 0.3"}),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let mut steps: std::collections::BTreeMap<String, crew::types::Step> =
            [(step.id.clone(), step)].into_iter().collect();
        let tasks: std::collections::BTreeMap<String, crew::types::Task> =
            [(task.id.clone(), task)].into_iter().collect();

        let registry = crew::step_kinds::StepKindRegistry::with_builtins();
        let facts = crew::step_kinds::Facts::default();
        let est = crew::step_kinds::FixedEstimator::default();

        crew::scheduler::run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &registry,
            &facts,
            &est,
            &|| {
                panic!(
                    "procedural.shell needs no model residency: the host factory must never \
                     be called"
                )
            },
            &mut |_r| {},
            &mut |_step| {},
            None,
            None,
            &[],
        )
        .expect("the shell step must complete against a real `sh -c` command");

        assert_eq!(
            steps["s1"].status,
            crew::types::NodeStatus::Complete,
            "sanity: the shell step must actually have run to completion, or nothing below \
             proves anything about a live dispatch"
        );
        let stdout = steps["s1"].output.clone().unwrap_or_default();
        let pid: u32 = stdout
            .lines()
            .find_map(|l| l.strip_prefix("pid=").and_then(|p| p.trim().parse().ok()))
            .unwrap_or_else(|| panic!("sanity: expected a `pid=<n>` line in shell output, got: {stdout:?}"));

        // `run_bounded` reaps and deregisters before returning: nothing is left for the guard to kill.
        assert!(
            darkmux_types::child_registry::kill_pid(pid, 0).is_err(),
            "the shell step's child must already be gone before a guard could ever Drop — \
             there is no window where a live dispatch and an unwinding guard coexist on this \
             thread"
        );

        let abort_calls = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let abort_calls_for_writer = std::sync::Arc::clone(&abort_calls);
        {
            let guard = LaunchFinalizeGuard::new(move || {
                abort_calls_for_writer.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
            // Left armed on purpose: the point is that `kill_all` has nothing to kill.
            drop(guard);
        }

        assert_eq!(
            abort_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Drop's abort writer still fires as the backstop it's designed to be"
        );
        assert!(
            darkmux_types::child_registry::kill_pid(pid, 0).is_err(),
            "the child must still be gone after Drop's kill_all ran — confirms the kill was a \
             no-op, not a coincidence of timing"
        );
        darkmux_types::child_registry::reset_for_test();
    }

    /// Not the production shape: proves the test above is meaningful. Why: #2248.
    #[test]
    #[serial_test::serial] // `child_registry` is process-wide
    #[cfg(unix)]
    fn an_unjoined_worker_thread_would_let_drop_kill_a_live_child_the_shape_scheduler_rs_avoids() {
        darkmux_types::child_registry::reset_for_test();

        let guard = LaunchFinalizeGuard::new(|| {});
        // Far longer than any deadline below: a natural exit can never pass for the guard's kill.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn a real `sleep` child");
        let pid = child.id();
        darkmux_types::child_registry::register(pid);

        let _detached = std::thread::spawn(move || {
            let _ = child.wait();
        });

        std::thread::sleep(std::time::Duration::from_millis(150));
        let child_was_genuinely_alive = darkmux_types::child_registry::kill_pid(pid, 0).is_ok();

        drop(guard);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut child_now_dead = false;
        while std::time::Instant::now() < deadline {
            if darkmux_types::child_registry::kill_pid(pid, 0).is_err() {
                child_now_dead = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let _ = darkmux_types::child_registry::kill_pid(pid, darkmux_types::child_registry::SIGKILL);
        darkmux_types::child_registry::reset_for_test();

        assert!(
            child_was_genuinely_alive,
            "the child must have been genuinely alive/working before Drop — otherwise this test \
             proves nothing about a live-dispatch race"
        );
        assert!(
            child_now_dead,
            "Drop's kill_all must have reached a child that was still ~29.85s from finishing on \
             its own — this is the #2248 hazard, reproduced in the one shape that can exhibit it \
             (an unjoined worker thread); `run_step_graph` never takes this shape (see the \
             companion test above), which is why production never sees it"
        );
    }

    #[test]
    fn the_signal_path_error_line_is_escaped() {
        let err = anyhow::anyhow!("body \x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07")
            .context("hosted dispatch interrupted by an operator signal");
        let line = signal_error_line(&err);
        assert!(line.starts_with("Error: hosted dispatch interrupted by an operator signal"), "{line:?}");
        assert!(!line.chars().any(|c| c.is_control() && c != '\n'), "{line:?}");
        assert!(line.contains("body \\u{1b}]0;owned\\u{7}"), "{line:?}");
        let plain = anyhow::anyhow!("café");
        assert_eq!(signal_error_line(&plain), format!("Error: {plain:?}"));
    }
}
