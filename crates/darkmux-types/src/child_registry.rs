//! This launcher's own spawned child pids, killed by number on an interrupt. darkmux never changes its
//! own process group, which would break Ctrl-C under a wrapper script. Why: #2124.

use std::collections::BTreeSet;
use std::sync::Mutex;

static CHILDREN: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

/// Re-exported so callers need no `libc` dependency for one constant.
pub const SIGKILL: i32 = libc::SIGKILL;

pub const SIGTERM: i32 = libc::SIGTERM;

/// The one [`kill_pid`] failure a caller treats as "already gone".
pub const ESRCH: i32 = libc::ESRCH;

/// macOS answers it for a process group whose only member is a zombie.
pub const EPERM: i32 = libc::EPERM;

/// kill(2) reads 0 and a pid that casts negative as a process group.
fn names_one_process(pid: u32) -> bool {
    pid != 0 && pid <= i32::MAX as u32
}

/// kill(2) reads group 0 as the caller's own, and group 1 as every process.
fn names_another_group(pgid: u32, own: u32) -> bool {
    pgid > 1 && names_one_process(pgid) && pgid != own
}

/// Signal one pid the caller spawned and has not reaped; refuses 0 and anything that casts negative
/// (a process group). Unlike [`kill_all`], failures are returned.
pub fn kill_pid(pid: u32, sig: i32) -> std::io::Result<()> {
    if !names_one_process(pid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to signal pid {pid}: kill(2) would read that as a process GROUP, not one child"),
        ));
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Why: #3448.
pub fn kill_group(pgid: u32, sig: i32) -> std::io::Result<()> {
    let own = unsafe { libc::getpgrp() } as u32;
    if !names_another_group(pgid, own) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to signal process group {pgid}"),
        ));
    }
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), sig) };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Call before blocking on the child (`spawn` then `wait`, never `.output()`).
pub fn register(pid: u32) {
    if let Ok(mut set) = CHILDREN.lock() {
        set.insert(pid);
    }
}

pub fn deregister(pid: u32) {
    if let Ok(mut set) = CHILDREN.lock() {
        set.remove(&pid);
    }
}

/// Best-effort: `ESRCH` is ignored. Snapshots the set before signaling.
pub fn kill_all(sig: i32) {
    let pids: Vec<u32> = match CHILDREN.lock() {
        Ok(set) => set.iter().copied().collect(),
        Err(_) => return,
    };
    for pid in pids {
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

/// [`kill_all`] except `excluded`, which the caller has signaled more gently. Why: #2476.
pub fn kill_all_except(sig: i32, excluded: &BTreeSet<u32>) {
    let pids: Vec<u32> = match CHILDREN.lock() {
        Ok(set) => set.iter().copied().filter(|pid| !excluded.contains(pid)).collect(),
        Err(_) => return,
    };
    for pid in pids {
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

/// Children that must not outlive this process, and whether it is already ending.
struct ExitBound {
    ending: bool,
    pids: BTreeSet<u32>,
}

static EXIT_BOUND: Mutex<ExitBound> = Mutex::new(ExitBound { ending: false, pids: BTreeSet::new() });

fn exit_bound() -> std::sync::MutexGuard<'static, ExitBound> {
    EXIT_BOUND.lock().unwrap_or_else(|e| e.into_inner())
}

/// A child killed when this process exits. The holder reaps it before dropping this.
pub struct ExitBoundChild(std::process::Child);

impl std::ops::Deref for ExitBoundChild {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ExitBoundChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ExitBoundChild {
    fn drop(&mut self) {
        exit_bound().pids.remove(&self.0.id());
    }
}

/// For a child a detached thread waits on: `exit` and a return from `main` kill it, and none starts after that.
/// Why: #4022.
pub fn spawn_until_exit(cmd: &mut std::process::Command) -> std::io::Result<ExitBoundChild> {
    static AT_EXIT: std::sync::Once = std::sync::Once::new();
    AT_EXIT.call_once(|| {
        // SAFETY: the handler is a plain `extern "C"` function that does not unwind.
        unsafe { libc::atexit(kill_exit_bound) };
    });
    let mut bound = exit_bound();
    if bound.ending {
        return Err(std::io::Error::other("this process is ending"));
    }
    let child = cmd.spawn()?;
    bound.pids.insert(child.id());
    Ok(ExitBoundChild(child))
}

extern "C" fn kill_exit_bound() {
    let mut bound = exit_bound();
    bound.ending = true;
    for pid in &bound.pids {
        let _ = kill_pid(*pid, SIGKILL);
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn reset_for_test() {
    if let Ok(mut set) = CHILDREN.lock() {
        set.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn register_deregister_round_trips() {
        reset_for_test();
        register(999_999);
        assert!(CHILDREN.lock().unwrap().contains(&999_999));
        deregister(999_999);
        assert!(!CHILDREN.lock().unwrap().contains(&999_999));
    }

    /// 0 and a negative cast name process groups, and -1 every process the user owns.
    #[test]
    fn only_a_pid_that_stays_positive_names_one_process() {
        let last = i32::MAX as u32;
        assert_eq!([1, 2, last].map(names_one_process), [true; 3]);
        assert_eq!([0, last + 1, u32::MAX].map(names_one_process), [false; 3]);
    }

    #[test]
    fn only_another_real_group_may_be_signaled() {
        let (own, last) = (500, i32::MAX as u32);
        assert_eq!([2, 499, 501, last].map(|g| names_another_group(g, own)), [true; 4]);
        assert_eq!([0, 1, own, last + 1, u32::MAX].map(|g| names_another_group(g, own)), [false; 5]);
    }

    /// Signal 0 only probes: with a real one, a mutant of the guard signals every process here. Why: #3710.
    const PROBE: i32 = 0;

    #[test]
    fn kill_pid_refuses_what_is_not_one_process() {
        for pid in [0, u32::MAX] {
            let err = kill_pid(pid, PROBE).expect_err("must be refused, never forwarded to kill(2)");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{pid}");
        }
    }

    #[test]
    fn kill_group_refuses_every_group_but_another_real_one() {
        let own = unsafe { libc::getpgrp() } as u32;
        for pgid in [0, 1, own, u32::MAX] {
            let err = kill_group(pgid, PROBE).expect_err("must be refused, never forwarded to kill(2)");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{pgid}");
        }
    }

    #[test]
    fn kill_pid_reports_a_missing_process_instead_of_swallowing_it() {
        let err = kill_pid(999_999, SIGTERM).expect_err("a nonexistent pid must report an error");
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
    }

    /// Without this, the tests above stay green if `kill_pid` never calls `kill(2)`.
    #[test]
    fn kill_pid_actually_signals_a_real_child() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawning a sleep child");
        kill_pid(child.id(), SIGKILL).expect("signaling our own live child must succeed");
        let status = child.wait().expect("reaping the signaled child");
        assert!(!status.success(), "a SIGKILLed child must not report success: {status:?}");
    }

    /// The handler ends spawning for the whole process, so it runs in one of its own. Why: #4022.
    #[test]
    fn exit_kills_a_child_still_running_and_starts_no_other() {
        crate::run_in_own_process!();
        let sleep = || spawn_until_exit(std::process::Command::new("sleep").arg("30"));
        let mut reaped = sleep().unwrap();
        reaped.kill().unwrap();
        reaped.wait().unwrap();
        let gone = reaped.id();
        drop(reaped);
        assert!(!exit_bound().pids.contains(&gone), "a reaped pid may be another process by now");

        let mut running = sleep().unwrap();
        kill_exit_bound();
        let status = running.wait_timeout_or_kill(std::time::Duration::from_secs(5), "the exit-bound child");
        assert!(!status.success());
        assert!(sleep().is_err(), "a read that starts while the process exits would be left behind");
    }

    #[test]
    #[serial_test::serial]
    fn kill_all_on_an_empty_registry_is_a_no_op() {
        reset_for_test();
        kill_all(SIGKILL); // must not panic; nothing registered to signal
    }

    #[test]
    #[serial_test::serial]
    fn kill_all_ignores_a_pid_that_does_not_exist() {
        reset_for_test();
        register(999_999); // extremely unlikely to be a real live pid
        kill_all(SIGKILL);
        deregister(999_999);
    }

    #[test]
    #[serial_test::serial]
    fn kill_all_except_spares_the_excluded_pid_and_kills_the_rest() {
        reset_for_test();
        let mut spared = std::process::Command::new("sleep").arg("30").spawn().expect("spawning the spared child");
        let mut reaped = std::process::Command::new("sleep").arg("30").spawn().expect("spawning the reaped child");
        let spared_pid = spared.id();
        let reaped_pid = reaped.id();
        register(spared_pid);
        register(reaped_pid);

        let excluded: BTreeSet<u32> = [spared_pid].into_iter().collect();
        kill_all_except(SIGKILL, &excluded);

        let reaped_status =
            reaped.wait_timeout_or_kill(std::time::Duration::from_secs(5), "kill_all_except's target");
        assert!(!reaped_status.success(), "the non-excluded child must be killed: {reaped_status:?}");

        // Poll briefly: checking at once would prove nothing.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            spared.try_wait().expect("polling the spared child").is_none(),
            "kill_all_except must not signal an excluded pid"
        );
        kill_pid(spared_pid, SIGKILL).expect("cleaning up the spared child");
        let _ = spared.wait();
        deregister(spared_pid);
        deregister(reaped_pid);
    }

    trait WaitTimeoutOrKill {
        fn wait_timeout_or_kill(&mut self, timeout: std::time::Duration, label: &str) -> std::process::ExitStatus;
    }

    impl WaitTimeoutOrKill for std::process::Child {
        fn wait_timeout_or_kill(&mut self, timeout: std::time::Duration, label: &str) -> std::process::ExitStatus {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                if let Some(status) = self.try_wait().expect("polling a child") {
                    return status;
                }
                if std::time::Instant::now() >= deadline {
                    panic!("{label} did not exit within {timeout:?}");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}
