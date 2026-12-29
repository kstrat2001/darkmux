//! One process-wide flag for SIGINT, SIGTERM and SIGHUP, set once and never cleared, that a synchronous
//! loop polls between units of work; each signal keeps its own escalation count. Why: #1959, #2124, #2131.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// (#3073-P3-1) The last OS signal received, or 0 if none.
static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Whether the run's own wall-clock bound, not a signal, raised [`INTERRUPTED`]. Never resets.
static BOUND_EXCEEDED: AtomicBool = AtomicBool::new(false);

/// Whether `darkmux mission abort`, seen from this process, raised [`INTERRUPTED`]. Never resets.
static MISSION_ABORTED: AtomicBool = AtomicBool::new(false);

/// Drives the second-signal escape hatch only.
static SIGINT_COUNT: AtomicU32 = AtomicU32::new(0);

/// Why: #2124.
static SIGTERM_COUNT: AtomicU32 = AtomicU32::new(0);

/// Why: #2124.
static SIGHUP_COUNT: AtomicU32 = AtomicU32::new(0);

/// Set the flag, bump `count`, and restore the default disposition on the second delivery.
/// Async-signal-safe: atomic stores and `signal(2)` only.
fn deliver(signum: libc::c_int, count: &AtomicU32) {
    INTERRUPTED.store(true, Ordering::SeqCst);
    LAST_SIGNAL.store(signum, Ordering::SeqCst);
    wake_sleepers();
    let n = count.fetch_add(1, Ordering::SeqCst) + 1;
    if n >= 2 {
        // A caller that never polls would leave no escape hatch: a third delivery kills normally. Why: #1959.
        unsafe {
            libc::signal(signum, libc::SIG_DFL);
        }
    }
}

extern "C" fn on_sigint(signum: libc::c_int) {
    deliver(signum, &SIGINT_COUNT);
}

extern "C" fn on_sigterm(signum: libc::c_int) {
    deliver(signum, &SIGTERM_COUNT);
}

/// Why: #2124.
extern "C" fn on_sighup(signum: libc::c_int) {
    deliver(signum, &SIGHUP_COUNT);
}

/// Idempotent: re-installing resets the count. Two deliveries set the flag; the third kills.
pub fn install() {
    SIGINT_COUNT.store(0, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t);
    }
}

/// SIGTERM (`kill <pid>`), the same shape as [`install`]. Why: #2124.
pub fn install_term() {
    SIGTERM_COUNT.store(0, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGTERM, on_sigterm as *const () as libc::sighandler_t);
    }
}

/// SIGHUP: a torn-down controlling terminal must not kill a surviving launcher silently. Why: #2124.
pub fn install_hup() {
    SIGHUP_COUNT.store(0, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGHUP, on_sighup as *const () as libc::sighandler_t);
    }
}

/// The phrase a dispatch error carries when a signal or the wall-clock bound stopped it;
/// `mission_launch` reads it.
pub const INTERRUPTED_BY_SIGNAL: &str = "interrupted by an operator signal";

/// The stop an aborted mission's launch names ([`stop_reason`]).
pub const MISSION_ABORT: &str = "darkmux mission abort";

/// What raised the flag, for an error that says why something did not run.
pub fn interrupted_by() -> &'static str {
    if MISSION_ABORTED.load(Ordering::SeqCst) {
        "interrupted by `darkmux mission abort`"
    } else {
        INTERRUPTED_BY_SIGNAL
    }
}

/// Why: #3074.
pub fn bail_if_set(context: &str) -> anyhow::Result<()> {
    if is_set() {
        anyhow::bail!("{}: {context}", interrupted_by());
    }
    Ok(())
}

pub fn is_set() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Why: #3073.
pub fn received_signal() -> Option<i32> {
    let s = LAST_SIGNAL.load(Ordering::SeqCst);
    if s != 0 {
        Some(s)
    } else {
        None
    }
}

/// The one decider of an operator's stop: the signal's name, [`MISSION_ABORT`], `interrupted` for a host's own
/// shutdown, and `None` for the wall-clock bound. Why: #2462, #3158.
pub fn stop_reason() -> Option<&'static str> {
    if !is_set() || bound_exceeded() {
        return None;
    }
    if MISSION_ABORTED.load(Ordering::SeqCst) {
        return Some(MISSION_ABORT);
    }
    Some(match received_signal() {
        Some(libc::SIGINT) => "SIGINT",
        Some(libc::SIGTERM) => "SIGTERM",
        Some(libc::SIGHUP) => "SIGHUP",
        _ => "interrupted",
    })
}

/// The write end of the pipe a [`sleep`] waits on, or -1 until the first
/// `sleep` makes it. Read by every raiser, the signal handler included.
static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);

/// Both ends close-on-exec and non-blocking; `None` when the pipe could not be made.
fn wake_pipe() -> Option<libc::c_int> {
    static PIPE: std::sync::OnceLock<Option<libc::c_int>> = std::sync::OnceLock::new();
    *PIPE.get_or_init(|| {
        let mut fds = [-1 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        for fd in fds {
            unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
            }
        }
        WAKE_WRITE.store(fds[1], Ordering::SeqCst);
        Some(fds[0])
    })
}

/// The byte stays in the pipe, so every sleeper now and later wakes. Async-signal-safe.
fn wake_sleepers() {
    let fd = WAKE_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = 1u8;
        unsafe {
            libc::write(fd, (&byte as *const u8).cast(), 1);
        }
    }
}

/// Sleep for `d` or until the flag is raised: `true` when the stop ended it. Blocks on the wake pipe;
/// the flag is stored before the fd is read on both sides, so no stop is missed. Why: #3646.
pub fn sleep(d: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + d;
    let Some(fd) = wake_pipe() else {
        std::thread::sleep(d);
        return is_set();
    };
    loop {
        if is_set() {
            return true;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        // At least 1 ms: a sub-millisecond rest rounds to 0 and would spin.
        let ms = left.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int;
        let mut wake = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // A signal (EINTR) or a byte ends the poll early; the loop reads why.
        unsafe {
            libc::poll(&mut wake, 1, ms);
        }
    }
}

/// Set the flag without touching any `signal(2)` disposition, for a host with its own `tokio::signal`
/// listener that a raw handler would clobber. Never resets. Why: #2476.
pub fn mark_interrupted() {
    INTERRUPTED.store(true, Ordering::SeqCst);
    wake_sleepers();
}

/// The mission this process runs was aborted from another one; a stop that came first stays the cause. Answers
/// whether this call was the first stop. Why: #3763.
pub fn mark_mission_aborted() -> bool {
    let first = true;
    if first {
        MISSION_ABORTED.store(true, Ordering::SeqCst);
    }
    mark_interrupted();
    first
}

/// Why: #2678, #3074.
pub fn mark_bound_exceeded() {
    if !is_set() {
        BOUND_EXCEEDED.store(true, Ordering::SeqCst);
    }
    mark_interrupted();
}

/// Whether the run's own wall-clock bound, not an operator, raised the flag
/// ([`mark_bound_exceeded`]).
pub fn bound_exceeded() -> bool {
    BOUND_EXCEEDED.load(Ordering::SeqCst)
}

/// Test-only: set or clear [`bound_exceeded`] without raising the flag, for a
/// test that exercises "the bound already fired" without a watchdog thread.
#[cfg(any(test, feature = "test-support"))]
pub fn set_bound_exceeded_for_test(exceeded: bool) {
    BOUND_EXCEEDED.store(exceeded, Ordering::SeqCst);
}

/// Test-only: call the SIGINT handler directly, without a real signal.
#[cfg(any(test, feature = "test-support"))]
pub fn simulate_sigint_for_test() {
    assert_own_process();
    on_sigint(libc::SIGINT);
}

/// Why: #3100.
#[cfg(any(test, feature = "test-support"))]
pub fn raise_for_test() {
    assert_own_process();
    mark_interrupted();
}

/// Why: #3100.
#[cfg(any(test, feature = "test-support"))]
fn assert_own_process() {
    assert!(
        crate::test_isolation::is_own_process(),
        "a test that raises the process-wide interrupt flag must run in a process of its own: \
         start it with `darkmux_types::run_in_own_process!();` (#3100)"
    );
}

#[cfg(any(test, feature = "test-support"))]
pub fn simulate_sigterm_for_test() {
    assert_own_process();
    on_sigterm(libc::SIGTERM);
}

#[cfg(any(test, feature = "test-support"))]
pub fn simulate_sighup_for_test() {
    assert_own_process();
    on_sighup(libc::SIGHUP);
}

/// Test-only: reset the flag and all three signal counts.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_for_test() {
    INTERRUPTED.store(false, Ordering::SeqCst);
    drain_wake_pipe();
    BOUND_EXCEEDED.store(false, Ordering::SeqCst);
    MISSION_ABORTED.store(false, Ordering::SeqCst);
    LAST_SIGNAL.store(0, Ordering::SeqCst);
    SIGINT_COUNT.store(0, Ordering::SeqCst);
    SIGTERM_COUNT.store(0, Ordering::SeqCst);
    SIGHUP_COUNT.store(0, Ordering::SeqCst);
}

/// Empty the wake pipe, so a [`sleep`] after [`reset_for_test`] waits again.
#[cfg(any(test, feature = "test-support"))]
fn drain_wake_pipe() {
    let Some(fd) = wake_pipe() else { return };
    let mut buf = [0u8; 64];
    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

/// Test-only: restore all three signals to their default disposition after a test that installed
/// the real handlers. Why: #2131.
#[cfg(any(test, feature = "test-support"))]
pub fn restore_default_for_test() {
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        libc::signal(libc::SIGHUP, libc::SIG_DFL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn is_set_reflects_a_raised_flag() {
        crate::run_in_own_process!();
        INTERRUPTED.store(false, Ordering::SeqCst);
        assert!(!is_set());
        on_sigint(libc::SIGINT);
        assert!(is_set());
        INTERRUPTED.store(false, Ordering::SeqCst);
    }

    /// (#3074) `bail_if_set` is `Ok` before a signal and an `Err` carrying
    /// the interrupt marker and the caller's context after one.
    #[test]
    #[serial_test::serial]
    fn bail_if_set_errs_with_the_marker_once_interrupted() {
        crate::run_in_own_process!();
        reset_for_test();
        assert!(bail_if_set("before wave").is_ok());
        mark_interrupted();
        let err = bail_if_set("before wave").unwrap_err().to_string();
        assert!(err.contains(INTERRUPTED_BY_SIGNAL) && err.contains("before wave"), "{err}");
        reset_for_test();
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_mission_abort_names_itself_unless_another_stop_came_first() {
        crate::run_in_own_process!();
        reset_for_test();
        assert!(mark_mission_aborted(), "nothing had stopped it");
        assert!(is_set());
        assert_eq!(stop_reason(), Some(MISSION_ABORT));
        let err = bail_if_set("before wave").unwrap_err().to_string();
        assert_eq!(err, "interrupted by `darkmux mission abort`: before wave");
        assert!(!mark_mission_aborted(), "it is the same stop");

        reset_for_test();
        on_sigterm(libc::SIGTERM);
        assert!(!mark_mission_aborted());
        assert_eq!((stop_reason(), interrupted_by()), (Some("SIGTERM"), INTERRUPTED_BY_SIGNAL));

        reset_for_test();
        mark_bound_exceeded();
        assert!(!mark_mission_aborted());
        assert_eq!(stop_reason(), None, "the bound stays the cause");
        reset_for_test();
    }

    /// Why: #2476.
    #[test]
    #[serial_test::serial]
    fn mark_interrupted_sets_the_flag_without_touching_sigint_disposition() {
        crate::run_in_own_process!();
        INTERRUPTED.store(false, Ordering::SeqCst);
        let before = unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
        assert_eq!(before, libc::SIG_DFL, "SIGINT must already be at its default disposition before this test runs");

        assert!(!is_set());
        mark_interrupted();
        assert!(is_set(), "mark_interrupted must flip is_set() to true");

        let after = unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
        assert_eq!(
            after,
            libc::SIG_DFL,
            "mark_interrupted must not install (or otherwise touch) a SIGINT handler — the \
             disposition must still read back as SIG_DFL"
        );

        INTERRUPTED.store(false, Ordering::SeqCst);
    }

    /// The disposition is read back from `libc::signal`'s return value (the previous handler). Why: #1959.
    #[test]
    #[serial_test::serial]
    fn second_sigint_restores_default_disposition_so_a_third_ctrl_c_kills_normally() {
        crate::run_in_own_process!();
        INTERRUPTED.store(false, Ordering::SeqCst);
        SIGINT_COUNT.store(0, Ordering::SeqCst);
        install();

        on_sigint(libc::SIGINT);
        assert!(is_set(), "the first signal sets the flag");
        let after_first = unsafe { libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t) };
        assert_ne!(
            after_first,
            libc::SIG_DFL,
            "one signal must not yet restore the default disposition — the caller still gets \
             the chance to stop cleanly"
        );

        on_sigint(libc::SIGINT);
        let after_second = unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
        assert_eq!(
            after_second,
            libc::SIG_DFL,
            "a SECOND signal must restore SIG_DFL, so an operator whose caller never polls \
             is_set() still has a THIRD Ctrl-C that kills the process the normal way"
        );

        INTERRUPTED.store(false, Ordering::SeqCst);
        SIGINT_COUNT.store(0, Ordering::SeqCst);
    }

    #[test]
    #[serial_test::serial]
    fn signal_handlers_record_received_signal_number() {
        crate::run_in_own_process!();
        reset_for_test();
        assert_eq!(received_signal(), None);

        on_sigint(libc::SIGINT);
        assert_eq!(received_signal(), Some(libc::SIGINT));

        on_sigterm(libc::SIGTERM);
        assert_eq!(received_signal(), Some(libc::SIGTERM));

        on_sighup(libc::SIGHUP);
        assert_eq!(received_signal(), Some(libc::SIGHUP));

        reset_for_test();
        assert_eq!(received_signal(), None);
    }

    /// The CPU time this process has used, user and system.
    fn cpu_time() -> std::time::Duration {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
        let of = |t: libc::timeval| std::time::Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
        of(usage.ru_utime) + of(usage.ru_stime)
    }

    /// A sleep nothing stops runs its whole length and blocks rather than spins.
    fn assert_sleeps_blocked(d: std::time::Duration) {
        let (t0, cpu0) = (std::time::Instant::now(), cpu_time());
        assert!(!sleep(d), "nothing stopped it");
        let (waited, spent) = (t0.elapsed(), cpu_time() - cpu0);
        assert!(waited >= d, "returned after {waited:?} of {d:?}");
        assert!(spent < d / 4, "used {spent:?} of CPU over a {d:?} sleep: it spun");
    }

    #[test]
    #[serial_test::serial]
    fn sleep_runs_its_length_when_nothing_stops_it() {
        crate::run_in_own_process!();
        reset_for_test();
        assert_sleeps_blocked(std::time::Duration::from_millis(200));
    }

    #[test]
    #[serial_test::serial]
    fn every_raiser_wakes_a_sleep_at_once() {
        crate::run_in_own_process!();
        let long = std::time::Duration::from_secs(5);
        for (name, raise) in [
            ("a signal", simulate_sigterm_for_test as fn()),
            ("a host's own stop", mark_interrupted),
            ("the wall-clock bound", mark_bound_exceeded),
        ] {
            reset_for_test();
            let sleeper = std::thread::spawn(move || {
                let t0 = std::time::Instant::now();
                (sleep(long), t0.elapsed())
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            raise();
            let (stopped, waited) = sleeper.join().unwrap();
            assert!(stopped, "{name}: the sleep must report the stop");
            assert!(waited < std::time::Duration::from_secs(2), "{name}: woke after {waited:?}");
            let t0 = std::time::Instant::now();
            assert!(sleep(long), "{name}: a sleep after the stop reports it");
            assert!(t0.elapsed() < std::time::Duration::from_millis(500), "{name}: {:?}", t0.elapsed());
        }
        reset_for_test();
        assert_sleeps_blocked(std::time::Duration::from_millis(200));
    }

    /// Why: #3100.
    #[test]
    #[serial_test::serial]
    fn each_test_raiser_raises_the_flag_it_names() {
        crate::run_in_own_process!();
        for (raise, signal) in [
            (simulate_sigint_for_test as fn(), Some(libc::SIGINT)),
            (simulate_sigterm_for_test, Some(libc::SIGTERM)),
            (simulate_sighup_for_test, Some(libc::SIGHUP)),
            (raise_for_test, None),
        ] {
            reset_for_test();
            raise();
            assert!(is_set(), "{signal:?}: the raiser did not raise the flag");
            assert_eq!(received_signal(), signal);
        }
        reset_for_test();
    }

    /// Why: #3100.
    #[test]
    #[serial_test::serial]
    fn a_test_raiser_refuses_in_a_shared_process_before_raising() {
        crate::run_in_own_process!();
        reset_for_test();
        std::env::remove_var("NEXTEST_EXECUTION_MODE");
        std::env::remove_var(crate::test_isolation::OWN_PROCESS_VAR);
        for raise in [simulate_sigint_for_test as fn(), simulate_sigterm_for_test, simulate_sighup_for_test, raise_for_test] {
            let refused = std::panic::catch_unwind(raise).expect_err("a raiser must refuse in a shared process");
            let msg = refused
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| refused.downcast_ref::<String>().map(String::as_str))
                .unwrap_or_default();
            assert!(msg.contains("run_in_own_process"), "{msg}");
            assert!(!is_set(), "the refusal must come before the flag is raised");
        }
    }
}
