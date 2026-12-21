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

/// Signal one pid the caller spawned and has not reaped; refuses 0 and anything that casts negative
/// (a process group). Unlike [`kill_all`], failures are returned.
pub fn kill_pid(pid: u32, sig: i32) -> std::io::Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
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
    if pgid < 2 || pgid > i32::MAX as u32 || pgid == own {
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

    /// `kill(0, ..)` would signal the whole process group and succeed.
    #[test]
    fn kill_pid_refuses_pid_zero() {
        let err = kill_pid(0, SIGTERM).expect_err("pid 0 must be refused, never forwarded to kill(2)");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// A `u32` above `i32::MAX` casts to a negative `pid_t`: a process group.
    #[test]
    fn kill_pid_refuses_a_pid_that_would_cast_negative() {
        let err = kill_pid(u32::MAX, SIGTERM).expect_err("a pid that casts negative must be refused");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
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
