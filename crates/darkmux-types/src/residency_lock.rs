//! The machine-wide residency lock around every memory decision: take it before any per-endpoint lock
//! (that one only without waiting), decide, write lease and reservation, drop it once spawned. Why: #3509.

use anyhow::Result;
use std::path::PathBuf;

/// The reclaimable-memory figure every memory decision reads: free plus inactive pages; `None` is
/// unknown, never room. Why: #3511.
pub fn reclaimable_bytes() -> Option<u64> {
    reclaimable_bytes_on(darkmux_platform::current())
}

/// [`reclaimable_bytes`] as `platform` reads it, so a test can fake it.
pub fn reclaimable_bytes_on(platform: &dyn darkmux_platform::Platform) -> Option<u64> {
    platform.reclaimable_memory_bytes()
}

/// The lock, held until dropped.
pub struct ResidencyLock {
    _guard: crate::flock::FlockGuard,
}

/// `<darkmux-home>/run/residency.lock`.
pub fn lock_path() -> PathBuf {
    crate::paths::user_root_guarded().join("run").join("residency.lock")
}

/// Take the machine-wide residency lock, waiting for whoever holds it.
pub fn acquire() -> Result<ResidencyLock> {
    Ok(ResidencyLock { _guard: crate::flock::lock_exclusive(&lock_path())? })
}

/// (#3514) The lock when nobody holds it, `None` at once when someone does:
/// for a caller that need not wait (a reuse decides nothing about memory).
pub fn try_acquire() -> Result<Option<ResidencyLock>> {
    Ok(crate::flock::try_lock_exclusive(&lock_path())?.map(|g| ResidencyLock { _guard: g }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two holders in one process exclude each other: the second waits until
    /// the first is dropped.
    #[test]
    #[serial_test::serial]
    fn a_second_holder_waits_for_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", dir.path()) };
        let first = acquire().unwrap();
        assert!(lock_path().starts_with(dir.path()), "under the home: {}", lock_path().display());
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _second = acquire().unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "the second holder waits");
        drop(first);
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the second holder gets it once the first is dropped");
        waiter.join().unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }
}
