//! (#2413) Singleton lock for the one machine-scoped host sampler. Acquire-then-verify is not an atomic CAS:
//! a lost steal race shows at the next heartbeat, so the failure mode is brief double emission, never exclusion.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// (#2413) Parallel units run as threads sharing one pid, so the file lock alone cannot tell them apart;
/// `try_acquire_as_for_test` bypasses this flag to simulate a different process.
static PROCESS_OWNS_LOCK: AtomicBool = AtomicBool::new(false);

const STALE_MULTIPLIER: u64 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockState {
    pub pid: u32,
    pub machine_uid: Option<String>,
    pub started_ts_ms: u64,
    pub heartbeat_ts_ms: u64,
    pub interval_ms: u64,
    /// For `darkmux doctor`'s message.
    pub owner: String,
}

/// Released on drop only while this pid still owns it on disk; a hard crash leaves it for the stale and
/// dead-pid reclaim.
pub struct SamplerLockGuard {
    pid: u32,
    owns_process_flag: bool,
}

impl SamplerLockGuard {
    /// `false` once a steal race lost the lock: the caller stops emitting, and a lost guard never clobbers the
    /// stealer's fresh lock.
    pub fn heartbeat(&self, interval_ms: u64) -> bool {
        let Some(mut state) = read_lock() else { return false };
        if state.pid != self.pid {
            return false;
        }
        state.heartbeat_ts_ms = epoch_ms_now();
        state.interval_ms = interval_ms;
        write_lock_state(&state).is_ok()
    }
}

impl Drop for SamplerLockGuard {
    fn drop(&mut self) {
        if let Some(state) = read_lock() {
            if state.pid == self.pid {
                let _ = fs::remove_file(lock_path());
            }
        }
        if self.owns_process_flag {
            PROCESS_OWNS_LOCK.store(false, Ordering::Release);
        }
    }
}

fn epoch_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn epoch_ms_now() -> u64 {
    epoch_ms()
}

fn lock_path() -> PathBuf {
    darkmux_types::config_access::host_sampler_lock_path()
}

/// `None` on a missing, unreadable or malformed file: callers treat absence as "no sampler active".
pub fn read_lock() -> Option<LockState> {
    let text = fs::read_to_string(lock_path()).ok()?;
    serde_json::from_str(&text).ok()
}

/// Mirrors `darkmux_types::residency_lease`'s private probe rather than widening that crate's public surface.
#[cfg(unix)]
fn pid_alive_raw(pid: u32) -> bool {
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if ret == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn pid_alive_raw(_pid: u32) -> bool {
    // Fail-safe: never wrongfully reclaim on an unsupported platform.
    true
}

pub fn pid_alive(pid: u32) -> bool {
    pid_alive_raw(pid)
}

/// Pure, so it is testable against any `now_ms`.
pub fn is_stale(state: &LockState, now_ms: u64) -> bool {
    let max_age_ms = state.interval_ms.max(1).saturating_mul(STALE_MULTIPLIER);
    now_ms.saturating_sub(state.heartbeat_ts_ms) > max_age_ms
}

fn write_lock_state(state: &LockState) -> Result<()> {
    let path = lock_path();
    let dir = path.parent().context("lock path has no parent directory")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = dir.join(format!("host-sampler.lock.{}.{}.tmp", state.pid, nonce));
    let json = serde_json::to_string_pretty(state).context("serializing host-sampler lock")?;
    fs::write(&tmp, &json).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("renaming lock into place at {}", path.display()))?;
    Ok(())
}

/// Gated on the `test-support` feature: `darkmux-doctor`'s fixtures enable it as a dev-dependency.
#[cfg(any(test, feature = "test-support"))]
pub fn write_lock_state_for_test(state: &LockState) {
    let _ = write_lock_state(state);
}

/// `None` when a different, alive, fresh pid holds it. A decline is silent: against the designed holder it
/// is the healthy steady state (#2413).
pub fn try_acquire(owner: &str, interval_ms: u64) -> Option<SamplerLockGuard> {
    // (#2413) Claim the process-local slot first, so a second thread is declined before it touches the file.
    if PROCESS_OWNS_LOCK.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return None;
    }
    match try_acquire_with_pid(std::process::id(), owner, interval_ms) {
        Some(mut guard) => {
            guard.owns_process_flag = true;
            Some(guard)
        }
        None => {
            // Release the optimistic process-local claim so a later call in this process can still try.
            PROCESS_OWNS_LOCK.store(false, Ordering::Release);
            None
        }
    }
}

/// A test binary is one OS process, so a distinct `my_pid` is how a test simulates a second process.
#[cfg(any(test, feature = "test-support"))]
pub fn try_acquire_as_for_test(my_pid: u32, owner: &str, interval_ms: u64) -> Option<SamplerLockGuard> {
    try_acquire_with_pid(my_pid, owner, interval_ms)
}

fn try_acquire_with_pid(my_pid: u32, owner: &str, interval_ms: u64) -> Option<SamplerLockGuard> {
    if let Some(existing) = read_lock() {
        if existing.pid != my_pid {
            let alive = pid_alive(existing.pid);
            let stale = is_stale(&existing, epoch_ms());
            if alive && !stale {
                return None;
            }
        }
        // Our own pid (pid reuse aside) re-acquires, same as a stale or dead lock.
    }
    let now = epoch_ms();
    let state = LockState {
        pid: my_pid,
        machine_uid: darkmux_hardware::machine_uid().map(str::to_string),
        started_ts_ms: now,
        heartbeat_ts_ms: now,
        interval_ms,
        owner: owner.to_string(),
    };
    if write_lock_state(&state).is_err() {
        return None;
    }
    // Verify-after-write closes most of the steal-race window: back off if someone else's write landed.
    match read_lock() {
        Some(after) if after.pid == my_pid => Some(SamplerLockGuard { pid: my_pid, owns_process_flag: false }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::TempDir;

    // Every test here mutates `DARKMUX_HOME`; per-file serialization is this crate's convention.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn with_isolated_home(f: impl FnOnce()) {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn a_second_in_process_acquire_with_the_real_pid_is_declined() {
        with_isolated_home(|| {
            let first = try_acquire("daemon", 5000).expect("first acquire in this process succeeds");
            let second = try_acquire("dispatch", 5000);
            assert!(second.is_none(), "a second in-process acquire with the real pid must be declined");
            let state = read_lock().expect("first holder's lock file still present");
            assert_eq!(state.pid, std::process::id());
            drop(first);
            assert!(read_lock().is_none(), "dropping the sole holder removes the file");
        });
    }

    #[serial_test::serial]
    #[test]
    fn releasing_the_first_in_process_holder_lets_a_later_acquire_succeed() {
        with_isolated_home(|| {
            let first = try_acquire("daemon", 5000).expect("first acquire succeeds");
            assert!(try_acquire("dispatch", 5000).is_none(), "declined while first still holds it");
            drop(first);
            let second = try_acquire("dispatch", 5000);
            assert!(second.is_some(), "the process-local guard is released on Drop, so a later acquire can succeed");
        });
    }

    #[serial_test::serial]
    #[test]
    fn acquire_when_absent_then_release_removes_the_file() {
        with_isolated_home(|| {
            assert!(read_lock().is_none(), "nothing written yet");
            let guard = try_acquire("daemon", 5000).expect("lock is free");
            let state = read_lock().expect("lock file now exists");
            assert_eq!(state.pid, std::process::id());
            assert_eq!(state.owner, "daemon");
            assert_eq!(state.interval_ms, 5000);
            drop(guard);
            assert!(read_lock().is_none(), "Drop released the lock");
        });
    }

    #[serial_test::serial]
    #[test]
    fn mf1_a_dispatch_first_attempt_against_a_daemon_held_fresh_lock_is_declined() {
        // `check_host_sampler_a_declined_dispatch_first_attempt_against_a_daemon_held_lock_is_pass`
        // (`darkmux-doctor`) pins the Pass side.
        with_isolated_home(|| {
            let daemon_guard = try_acquire("daemon", 5000).expect("daemon acquires first");
            let dispatch_pid = std::process::id().wrapping_add(1);
            let declined = try_acquire_as_for_test(dispatch_pid, "dispatch", 5000);
            assert!(declined.is_none(), "a fresh daemon-held lock is not stealable by a live dispatch");
            drop(daemon_guard);
        });
    }

    #[serial_test::serial]
    #[test]
    fn a_second_acquire_against_a_fresh_lock_is_declined() {
        with_isolated_home(|| {
            let guard = try_acquire("daemon", 5000).expect("first acquire succeeds");
            let other_pid = std::process::id().wrapping_add(1);
            let second = try_acquire_as_for_test(other_pid, "dispatch", 5000);
            assert!(second.is_none(), "a fresh lock held by a different (alive) pid is not stealable");
            drop(guard);
        });
    }

    #[serial_test::serial]
    #[test]
    fn a_stale_heartbeat_is_stolen() {
        with_isolated_home(|| {
            write_lock_state_for_test(&LockState {
                pid: std::process::id(),
                machine_uid: None,
                started_ts_ms: 0,
                heartbeat_ts_ms: 0,
                interval_ms: 1000,
                owner: "daemon".to_string(),
            });
            let guard = try_acquire("dispatch", 5000);
            assert!(guard.is_some(), "a stale lock must be stealable");
        });
    }

    #[serial_test::serial]
    #[test]
    fn a_dead_pid_lock_is_stolen_even_with_a_fresh_heartbeat() {
        with_isolated_home(|| {
            let now = epoch_ms_now();
            write_lock_state_for_test(&LockState {
                pid: 999_999, // not us; almost certainly not alive
                machine_uid: None,
                started_ts_ms: now,
                heartbeat_ts_ms: now,
                interval_ms: 5000,
                owner: "daemon".to_string(),
            });
            let guard = try_acquire("dispatch", 5000);
            assert!(guard.is_some(), "a lock naming a dead pid must be stealable regardless of heartbeat freshness");
        });
    }

    #[serial_test::serial]
    #[test]
    fn heartbeat_refreshes_timestamp_and_returns_true_while_still_owner() {
        with_isolated_home(|| {
            let guard = try_acquire("daemon", 5000).unwrap();
            let before = read_lock().unwrap().heartbeat_ts_ms;
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert!(guard.heartbeat(5000), "still the owner");
            let after = read_lock().unwrap().heartbeat_ts_ms;
            assert!(after >= before, "heartbeat_ts_ms moved forward (or held, on a fast clock)");
        });
    }

    #[serial_test::serial]
    #[test]
    fn heartbeat_returns_false_and_does_not_resurrect_after_being_stolen() {
        with_isolated_home(|| {
            let guard = try_acquire("daemon", 1000).unwrap();
            let mut stale = read_lock().unwrap();
            stale.heartbeat_ts_ms = 0;
            write_lock_state_for_test(&stale);
            let thief_pid = std::process::id().wrapping_add(1);
            let thief = try_acquire_as_for_test(thief_pid, "dispatch", 1000).expect("the stale lock is stealable");
            assert_ne!(read_lock().unwrap().pid, guard_pid_for_test(&guard));
            assert!(!guard.heartbeat(1000), "the original owner lost the race");
            assert_eq!(read_lock().unwrap().pid, guard_pid_for_test(&thief), "the thief's lock is untouched");
            drop(guard);
            assert!(read_lock().is_some(), "the thief's lock survives the original owner's Drop");
        });
    }

    /// Guards expose no pid accessor, so tests reach the private field.
    fn guard_pid_for_test(g: &SamplerLockGuard) -> u32 {
        g.pid
    }

    #[serial_test::serial]
    #[test]
    fn drop_only_removes_the_lock_when_still_owned() {
        with_isolated_home(|| {
            let guard = try_acquire("daemon", 5000).unwrap();
            write_lock_state_for_test(&LockState {
                pid: 424_242,
                machine_uid: None,
                started_ts_ms: epoch_ms_now(),
                heartbeat_ts_ms: epoch_ms_now(),
                interval_ms: 5000,
                owner: "dispatch".to_string(),
            });
            drop(guard);
            let after = read_lock().expect("a lock still exists");
            assert_eq!(after.pid, 424_242, "the other process's lock must survive our Drop");
        });
    }

    #[test]
    fn is_stale_pure_boundary() {
        let state = LockState {
            pid: 1,
            machine_uid: None,
            started_ts_ms: 0,
            heartbeat_ts_ms: 10_000,
            interval_ms: 1000,
            owner: "daemon".to_string(),
        };
        assert!(!is_stale(&state, 10_000 + 3000), "exactly 3x is not yet stale");
        assert!(is_stale(&state, 10_000 + 3001), "one ms past 3x is stale");
    }
}
