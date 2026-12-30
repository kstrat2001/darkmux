//! Machine-local residency leases: which `darkmux:*` models each live darkmux process is dispatching to,
//! one `<darkmux-home>/residency/<pid>.lease` per process, fed into gestalt's pinned set. Why: #1487, #2651, #2917.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

/// `loaded` is the subset of `models` this holder confirmed resident. Why: #2672.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LeaseFile {
    pid: u32,
    models: Vec<String>,
    #[serde(default)]
    loaded: Vec<String>,
    /// The writer's process start time ([`process_start_stamp`]). Why: #2917.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started: Option<u64>,
}

/// One holder's contribution to its process's lease, keyed by token: the on-disk file is the union.
/// `loaded` is always a subset of `desired`. Why: #2651, #2672.
#[derive(Debug, Clone, Default)]
struct LeaseEntry {
    desired: Vec<String>,
    loaded: Vec<String>,
}

/// Every accessor holds this lock across the map mutation and its file write. Why: #2672.
static ACTIVE_LEASES: LazyLock<Mutex<HashMap<u64, LeaseEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static NEXT_LEASE_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Releases this holder's own contribution to its process's lease on drop. Why: #2651.
#[derive(Debug)]
pub struct LeaseGuard {
    pid: u32,
    token: u64,
}

impl LeaseGuard {
    /// Does not write a lease file: pair with [`LeaseGuard::write`].
    pub fn acquire() -> Self {
        Self { pid: std::process::id(), token: NEXT_LEASE_TOKEN.fetch_add(1, Ordering::SeqCst) }
    }

    /// Replace this guard's own contribution with the complete set `models` (never a delta);
    /// the file is rewritten atomically as the union of every live guard's set.
    pub fn write(&self, models: &[String]) -> Result<()> {
        let mut active = ACTIVE_LEASES.lock().unwrap_or_else(|poison| poison.into_inner());
        {
            let entry = active.entry(self.token).or_default();
            entry.desired = models.to_vec();
            // Why: #2672.
            entry.loaded.retain(|m| entry.desired.contains(m));
        }
        let (desired, loaded) = union_of(&active);
        write_lease_file(self.pid, &desired, &loaded)
    }

    /// Why: #2669, #2672.
    pub fn mark_loaded(&self, models: &[String]) -> Result<()> {
        let mut active = ACTIVE_LEASES.lock().unwrap_or_else(|poison| poison.into_inner());
        {
            let entry = active.entry(self.token).or_default();
            for m in models {
                if entry.desired.contains(m) && !entry.loaded.contains(m) {
                    entry.loaded.push(m.clone());
                }
            }
        }
        let (desired, loaded) = union_of(&active);
        write_lease_file(self.pid, &desired, &loaded)
    }

    /// Why: #2672.
    fn priority(&self) -> (u32, u64) {
        (self.pid, self.token)
    }

    /// Models every other live holder leases, cross-process and same-process, excluding this guard. Why: #2663.
    pub fn all_live_leased_models(&self) -> Vec<String> {
        let mut models = live_leased_models(self.pid);
        let active = ACTIVE_LEASES.lock().unwrap_or_else(|poison| poison.into_inner());
        for (token, entry) in active.iter() {
            if *token == self.token {
                continue;
            }
            models.extend(entry.desired.iter().cloned());
        }
        drop(active);
        models.sort();
        models.dedup();
        models
    }

    /// Of `candidates`, the identifiers this guard leads: every other holder naming them is still only
    /// acquiring and this guard has the lowest priority; never one any holder confirmed loaded. Why: #2672.
    pub fn identifiers_i_should_lead(&self, candidates: &[String]) -> Vec<String> {
        if candidates.is_empty() {
            return Vec::new();
        }
        let candidate_set: HashSet<&str> = candidates.iter().map(String::as_str).collect();
        let my_priority = self.priority();

        let mut in_use: HashSet<String> = HashSet::new();
        let mut acquiring_min: HashMap<String, (u32, u64)> = HashMap::new();

        {
            let active = ACTIVE_LEASES.lock().unwrap_or_else(|poison| poison.into_inner());
            for (token, entry) in active.iter() {
                if *token == self.token {
                    continue;
                }
                for m in &entry.loaded {
                    if candidate_set.contains(m.as_str()) {
                        in_use.insert(m.clone());
                    }
                }
                for m in &entry.desired {
                    if !candidate_set.contains(m.as_str()) || entry.loaded.contains(m) {
                        continue;
                    }
                    let p = (self.pid, *token);
                    acquiring_min
                        .entry(m.clone())
                        .and_modify(|existing| *existing = (*existing).min(p))
                        .or_insert(p);
                }
            }
        }

        for ForeignLease { lease, .. } in live_foreign_leases(self.pid) {
            for m in &lease.loaded {
                if candidate_set.contains(m.as_str()) {
                    in_use.insert(m.clone());
                }
            }
            for m in &lease.models {
                if !candidate_set.contains(m.as_str()) || lease.loaded.contains(m) {
                    continue;
                }
                // A foreign lease is never our own pid, so the compare resolves on the pid alone.
                let p = (lease.pid, 0u64);
                acquiring_min
                    .entry(m.clone())
                    .and_modify(|existing| *existing = (*existing).min(p))
                    .or_insert(p);
            }
        }

        acquiring_min
            .into_iter()
            .filter(|(m, min_priority)| !in_use.contains(m) && my_priority < *min_priority)
            .map(|(m, _)| m)
            .collect()
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        let mut active = ACTIVE_LEASES.lock().unwrap_or_else(|poison| poison.into_inner());
        active.remove(&self.token);
        // The lock stays held through the file operation that follows. Why: #2672.
        if active.is_empty() {
            let _ = remove_lease(self.pid);
        } else {
            let (desired, loaded) = union_of(&active);
            let _ = write_lease_file(self.pid, &desired, &loaded);
        }
    }
}

/// Sorted so the on-disk file is deterministic. Why: #2662.
fn union_of(active: &HashMap<u64, LeaseEntry>) -> (Vec<String>, Vec<String>) {
    let mut desired: Vec<String> = active.values().flat_map(|e| e.desired.iter().cloned()).collect();
    desired.sort();
    desired.dedup();
    let mut loaded: Vec<String> = active.values().flat_map(|e| e.loaded.iter().cloned()).collect();
    loaded.sort();
    loaded.dedup();
    (desired, loaded)
}

fn write_lease_file(pid: u32, models: &[String], loaded: &[String]) -> Result<()> {
    let dir = residency_dir();
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = lease_path(&dir, pid);
    let tmp = dir.join(format!("{pid}.lease.tmp"));
    let payload = LeaseFile {
        pid,
        models: models.to_vec(),
        loaded: loaded.to_vec(),
        started: process_start_stamp(pid),
    };
    let json = serde_json::to_string_pretty(&payload).context("serializing residency lease")?;
    fs::write(&tmp, &json).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &path)
        .with_context(|| format!("renaming residency lease into place at {}", path.display()))?;
    Ok(())
}

/// Every live, parseable lease of another pid. Dead or reused pids are swept; a bad file is skipped. Why: #2917.
fn live_foreign_leases(own_pid: u32) -> Vec<ForeignLease> {
    let dir = residency_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("lease") {
            continue;
        }
        let Some(pid) = pid_from_path(&path) else { continue };
        if pid == own_pid {
            continue;
        }
        let Ok(contents) = fs::read_to_string(&path) else { continue };
        let Ok(lease) = serde_json::from_str::<LeaseFile>(&contents) else {
            continue; // malformed — skip, never panic
        };
        if !process_alive(pid) {
            sweep_stale_lease(&path, &contents); // best-effort crash-orphan sweep
            continue;
        }
        let verified = match (lease.started, process_start_stamp(pid)) {
            // Why: #2917.
            (Some(stamped), Some(now)) if stamped != now => {
                sweep_stale_lease(&path, &contents);
                continue;
            }
            (Some(_), Some(_)) => true,
            // No stamp to compare: still pins, but is not verified.
            _ => false,
        };
        out.push(ForeignLease { lease, verified });
    }
    out
}

/// Remove the lease only if it still holds `judged`: a reused pid's new lease is put back. Why: #2917.
fn sweep_stale_lease(path: &Path, judged: &str) {
    #[cfg(test)]
    if let Some(hook) = BEFORE_SWEEP.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        hook(path);
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return };
    let tomb = path.with_file_name(format!("{name}.sweep-{}", std::process::id()));
    if fs::rename(path, &tomb).is_err() {
        return; // already gone (another reader swept it), or unreadable dir
    }
    let still_judged = fs::read_to_string(&tomb).is_ok_and(|now| now == judged);
    if !still_judged {
        let _ = fs::hard_link(&tomb, path);
    }
    let _ = fs::remove_file(&tomb);
}

/// Why: #2917.
#[cfg(test)]
type SweepHook = Box<dyn Fn(&Path) + Send>;
#[cfg(test)]
static BEFORE_SWEEP: Mutex<Option<SweepHook>> = Mutex::new(None);
#[cfg(test)]
fn set_before_sweep_hook(hook: Option<SweepHook>) {
    *BEFORE_SWEEP.lock().unwrap_or_else(|p| p.into_inner()) = hook;
}

/// One [`live_foreign_leases`] result: the lease, and whether its pid was
/// confirmed to still be the process that wrote it (start times match).
struct ForeignLease {
    lease: LeaseFile,
    verified: bool,
}

pub fn live_leased_models(own_pid: u32) -> Vec<String> {
    let mut models = Vec::new();
    for foreign in live_foreign_leases(own_pid) {
        models.extend(foreign.lease.models);
    }
    models
}

/// Why: #2917.
pub fn live_loaded_models_by_process(own_pid: u32) -> Vec<(u32, Vec<String>)> {
    live_foreign_leases(own_pid)
        .into_iter()
        .filter(|foreign| foreign.verified && !foreign.lease.loaded.is_empty())
        .map(|foreign| (foreign.lease.pid, foreign.lease.loaded))
        .collect()
}

fn pid_from_path(path: &Path) -> Option<u32> {
    path.file_stem()?.to_str()?.parse().ok()
}

fn lease_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.lease"))
}

fn remove_lease(pid: u32) -> Result<()> {
    let path = lease_path(&residency_dir(), pid);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Under the same root as [`crate::dispatch_liveness`]'s heartbeats.
fn residency_dir() -> PathBuf {
    crate::paths::user_root_guarded().join("residency")
}

/// `ESRCH` is the only dead answer (`EPERM` is alive); pid reuse is caught by [`process_start_stamp`].
#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if ret == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Why: #2917, #3200.
pub fn process_start_stamp(pid: u32) -> Option<u64> {
    darkmux_platform::current().process_start_stamp(pid)
}

/// No portable liveness probe here, so every pid reads as alive.
#[cfg(not(unix))]
pub fn process_alive(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    struct EnvGuard(Option<String>);
    impl EnvGuard {
        fn set(tmp: &Path) -> Self {
            let prev = std::env::var("DARKMUX_HOME").ok();
            unsafe { std::env::set_var("DARKMUX_HOME", tmp) };
            Self(prev)
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    /// A pid that was just reaped, so it is definitely not alive.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawning a trivial child process");
        let pid = child.id();
        child.wait().expect("waiting for the trivial child to exit");
        pid
    }

    /// A reservation is not a lease: memory a start reserves makes no model
    /// read as held, and a lease reserves no memory.
    #[serial_test::serial]
    #[test]
    fn a_reservation_holds_no_model_and_a_lease_reserves_no_memory() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let other = LeaseGuard::acquire();
        let unread = crate::residency_reservation::Servers { alive: &crate::residency_reservation::same_process, footprint: &|_| None };
        let start = crate::residency_reservation::Reserved::begin(30 << 30).unwrap();
        assert!(other.all_live_leased_models().is_empty(), "a reservation pins nothing");
        assert!(live_leased_models(0).is_empty(), "nor for another process");
        let holder = LeaseGuard::acquire();
        holder.write(&["darkmux:big".to_string()]).unwrap();
        holder.mark_loaded(&["darkmux:big".to_string()]).unwrap();
        assert_eq!(crate::residency_reservation::reserved(&unread), 30 << 30, "a lease adds nothing to what is reserved");
        drop(holder);
        assert_eq!(crate::residency_reservation::reserved(&unread), 30 << 30, "and a lease that ends takes no reservation with it");
        drop(start);
    }

    #[serial_test::serial]
    #[test]
    fn write_lease_then_read_by_a_different_own_pid_returns_the_models() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let guard = LeaseGuard::acquire();
        guard.write(&["darkmux:foo".to_string(), "darkmux:bar".to_string()]).unwrap();

        // The test process's own pid, which is alive, stands in for a live external process.
        let other_own_pid = std::process::id().wrapping_add(1);
        let mut models = live_leased_models(other_own_pid);
        models.sort();
        assert_eq!(models, vec!["darkmux:bar".to_string(), "darkmux:foo".to_string()]);
    }

    #[serial_test::serial]
    #[test]
    fn own_pid_is_excluded_from_the_read() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let guard = LeaseGuard::acquire();
        guard.write(&["darkmux:self-model".to_string()]).unwrap();

        let own_pid = std::process::id();
        let models = live_leased_models(own_pid);
        assert!(models.is_empty(), "a process must never see its own lease as pinned: {models:?}");
    }

    #[serial_test::serial]
    #[test]
    fn dead_pid_lease_is_ignored_and_swept() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let dir = residency_dir();
        fs::create_dir_all(&dir).unwrap();

        let pid = dead_pid();
        let path = lease_path(&dir, pid);
        let payload = LeaseFile { pid, models: vec!["darkmux:orphan".to_string()], loaded: vec![], started: None };
        fs::write(&path, serde_json::to_string(&payload).unwrap()).unwrap();
        assert!(path.exists(), "precondition: the orphan lease file exists");

        let models = live_leased_models(std::process::id());
        assert!(models.is_empty(), "a dead pid's models must never come back pinned: {models:?}");
        assert!(!path.exists(), "the dead-pid lease must be best-effort swept on read");
    }

    /// Why: #2917.
    #[serial_test::serial]
    #[test]
    fn an_unstamped_lease_on_a_live_non_darkmux_pid_is_not_a_verified_holder() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let dir = residency_dir();
        fs::create_dir_all(&dir).unwrap();
        let mut holder = std::process::Command::new("sleep").arg("30").spawn().expect("spawning a live non-darkmux pid");
        let pid = holder.id();
        for (p, started) in [(1u32, None), (pid, None)] {
            let lease = LeaseFile {
                pid: p,
                models: vec!["darkmux:m".to_string()],
                loaded: vec!["darkmux:m".to_string()],
                started,
            };
            fs::write(lease_path(&dir, p), serde_json::to_string(&lease).unwrap()).unwrap();
        }
        let verified = live_loaded_models_by_process(std::process::id());
        assert!(verified.is_empty(), "an unverifiable lease must not back a busy claim: {verified:?}");
        assert!(
            live_leased_models(std::process::id()).contains(&"darkmux:m".to_string()),
            "…but it still pins: that read's fail-safe is unchanged"
        );
        let _ = holder.kill();
        let _ = holder.wait();
    }

    /// Why: #2917.
    #[serial_test::serial]
    #[test]
    fn a_lease_whose_start_stamp_does_not_match_the_live_pid_is_swept() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let dir = residency_dir();
        fs::create_dir_all(&dir).unwrap();
        let mut holder = std::process::Command::new("sleep").arg("30").spawn().expect("spawning a live pid");
        let pid = holder.id();
        let now = process_start_stamp(pid).expect("a live child's start time is readable on this platform");
        let lease = LeaseFile {
            pid,
            models: vec!["darkmux:m".to_string()],
            loaded: vec!["darkmux:m".to_string()],
            started: Some(now.wrapping_add(1)),
        };
        let path = lease_path(&dir, pid);
        fs::write(&path, serde_json::to_string(&lease).unwrap()).unwrap();
        assert!(live_loaded_models_by_process(std::process::id()).is_empty());
        assert!(live_leased_models(std::process::id()).is_empty(), "a reused pid pins nothing");
        assert!(!path.exists(), "the reused-pid lease is swept on read");

        let lease = LeaseFile { started: Some(now), ..lease };
        fs::write(&path, serde_json::to_string(&lease).unwrap()).unwrap();
        assert_eq!(live_loaded_models_by_process(std::process::id()), vec![(pid, vec!["darkmux:m".to_string()])]);
        let _ = holder.kill();
        let _ = holder.wait();
    }

    /// Why: #2917.
    #[serial_test::serial]
    #[test]
    fn live_loaded_models_by_process_reports_loaded_not_merely_desired() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let guard = LeaseGuard::acquire();
        guard.write(&["darkmux:acquiring".to_string(), "darkmux:in-use".to_string()]).unwrap();
        let reader = std::process::id().wrapping_add(1);
        assert!(
            live_loaded_models_by_process(reader).is_empty(),
            "a holder that has only DESIRED an identifier is not dispatching to it"
        );
        guard.mark_loaded(&["darkmux:in-use".to_string()]).unwrap();
        assert_eq!(
            live_loaded_models_by_process(reader),
            vec![(std::process::id(), vec!["darkmux:in-use".to_string()])]
        );
        assert!(live_loaded_models_by_process(std::process::id()).is_empty(), "never its own lease");
    }

    /// Why: #2917.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_start_time_of_pid_1_is_readable_from_an_unprivileged_process() {
        let a = process_start_stamp(1).expect("pid 1's start time must be readable across users");
        // pid 1's stamp may be 0 (ticks since boot); stamps are only compared for equality.
        assert!(process_start_stamp(std::process::id()).expect("own start time") > 0);
        assert_eq!(process_start_stamp(1), Some(a), "stable across reads");
    }

    /// Why: #2917.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[serial_test::serial]
    #[test]
    fn a_lease_stamped_with_a_wrong_start_time_for_pid_1_is_swept() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let dir = residency_dir();
        fs::create_dir_all(&dir).unwrap();
        let real = process_start_stamp(1).expect("pid 1's start time is readable");
        let lease = LeaseFile {
            pid: 1,
            models: vec!["darkmux:m".to_string()],
            loaded: vec!["darkmux:m".to_string()],
            started: Some(real.wrapping_add(1)),
        };
        let path = lease_path(&dir, 1);
        fs::write(&path, serde_json::to_string(&lease).unwrap()).unwrap();
        assert!(live_leased_models(std::process::id()).is_empty(), "a reused pid 1 pins nothing");
        assert!(live_loaded_models_by_process(std::process::id()).is_empty());
        assert!(!path.exists(), "the orphan on pid 1 is swept on read");
    }

    /// Why: #2917.
    #[serial_test::serial]
    #[test]
    fn a_live_same_user_holder_is_never_swept() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let dir = residency_dir();
        fs::create_dir_all(&dir).unwrap();
        let mut holder = std::process::Command::new("sleep").arg("30").spawn().expect("spawning a live pid");
        let pid = holder.id();
        let lease = LeaseFile {
            pid,
            models: vec!["darkmux:m".to_string()],
            loaded: vec!["darkmux:m".to_string()],
            started: process_start_stamp(pid),
        };
        assert!(lease.started.is_some(), "a same-user pid's start time is readable");
        let path = lease_path(&dir, pid);
        fs::write(&path, serde_json::to_string(&lease).unwrap()).unwrap();
        for _ in 0..3 {
            assert_eq!(live_loaded_models_by_process(std::process::id()), vec![(pid, vec!["darkmux:m".to_string()])]);
            assert!(path.exists(), "a live holder's lease is never swept");
        }
        let _ = holder.kill();
        let _ = holder.wait();
    }

    /// Why: #2917.
    #[serial_test::serial]
    #[test]
    fn the_sweep_never_deletes_a_lease_a_live_writer_put_in_place_after_the_stale_read() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let dir = residency_dir();
        fs::create_dir_all(&dir).unwrap();
        let mut holder = std::process::Command::new("sleep").arg("30").spawn().expect("spawning a live pid");
        let pid = holder.id();
        let now = process_start_stamp(pid).expect("readable");
        let path = lease_path(&dir, pid);
        let stale = LeaseFile {
            pid,
            models: vec!["darkmux:old".to_string()],
            loaded: vec!["darkmux:old".to_string()],
            started: Some(now.wrapping_add(1)),
        };
        fs::write(&path, serde_json::to_string(&stale).unwrap()).unwrap();
        let fresh = LeaseFile {
            pid,
            models: vec!["darkmux:new".to_string()],
            loaded: vec!["darkmux:new".to_string()],
            started: Some(now),
        };
        let fresh_json = serde_json::to_string(&fresh).unwrap();
        let hook_path = path.clone();
        let hook_json = fresh_json.clone();
        set_before_sweep_hook(Some(Box::new(move |p: &Path| {
            assert_eq!(p, hook_path.as_path());
            fs::write(p, &hook_json).unwrap();
        })));
        let _ = live_leased_models(std::process::id());
        set_before_sweep_hook(None);
        assert_eq!(
            fs::read_to_string(&path).ok().as_deref(),
            Some(fresh_json.as_str()),
            "the live writer's lease survives the sweep of the stale one it replaced"
        );
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != &format!("{pid}.lease"))
            .collect();
        assert!(leftovers.is_empty(), "no tombstone is left behind: {leftovers:?}");

        fs::write(&path, serde_json::to_string(&stale).unwrap()).unwrap();
        let _ = live_leased_models(std::process::id());
        assert!(!path.exists(), "the stale lease is swept when nothing replaced it");
        let _ = holder.kill();
        let _ = holder.wait();
    }

    #[serial_test::serial]
    #[test]
    fn malformed_lease_file_is_skipped_never_panics() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let dir = residency_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("99999999.lease"), b"not json at all {{{").unwrap();

        // No panic is the assertion: a garbage file reads as nothing pinned.
        let models = live_leased_models(std::process::id());
        assert!(models.is_empty());
    }

    #[serial_test::serial]
    #[test]
    fn lease_guard_removes_the_lease_on_drop() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let pid = std::process::id();
        let path = lease_path(&residency_dir(), pid);
        {
            let guard = LeaseGuard::acquire();
            guard.write(&["darkmux:held".to_string()]).unwrap();
            assert!(path.exists(), "the lease file exists while the guard is held");
        }
        assert!(!path.exists(), "the lease file is removed once the guard drops");
    }

    #[serial_test::serial]
    #[test]
    fn a_single_holders_second_write_replaces_its_own_contribution_not_a_delta() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let guard = LeaseGuard::acquire();
        guard.write(&["darkmux:a".to_string()]).unwrap();
        guard.write(&["darkmux:b".to_string()]).unwrap();

        let other_own_pid = std::process::id().wrapping_add(1);
        let models = live_leased_models(other_own_pid);
        assert_eq!(
            models,
            vec!["darkmux:b".to_string()],
            "a second write from the SAME guard replaces its own contribution wholesale, \
             never accumulates: {models:?}"
        );
    }

    #[serial_test::serial]
    #[test]
    fn live_leased_models_on_a_missing_directory_is_empty_not_an_error() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(&tmp.path().join("never-created"));

        let models = live_leased_models(std::process::id());
        assert!(models.is_empty());
    }

    // Same-process aggregation. Why: #2651.

    /// Why: #2651.
    #[serial_test::serial]
    #[test]
    fn two_concurrent_in_process_holders_union_rather_than_clobber() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let guard_a = LeaseGuard::acquire();
        guard_a.write(&["darkmux:a".to_string()]).unwrap();

        let guard_b = LeaseGuard::acquire();
        guard_b.write(&["darkmux:b".to_string()]).unwrap();

        let other_own_pid = std::process::id().wrapping_add(1);
        let models = live_leased_models(other_own_pid);
        assert_eq!(
            models,
            vec!["darkmux:a".to_string(), "darkmux:b".to_string()],
            "two concurrent in-process holders must union their leases, never clobber each other"
        );

        drop(guard_a);
        let models_after_a_drops = live_leased_models(other_own_pid);
        assert_eq!(
            models_after_a_drops,
            vec!["darkmux:b".to_string()],
            "dropping one concurrent holder must not delete another still-live holder's lease"
        );
        let path = lease_path(&residency_dir(), std::process::id());
        assert!(path.exists(), "the lease file must still exist while holder B remains active");

        drop(guard_b);
        assert!(!path.exists(), "the lease file is removed once the LAST concurrent holder drops");
    }

    /// Why: #2662.
    #[serial_test::serial]
    #[test]
    fn sort_and_dedup_are_order_independent_across_concurrent_holders() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let guard1 = LeaseGuard::acquire();
        guard1
            .write(&["darkmux:b".to_string(), "darkmux:zzdup".to_string(), "darkmux:c".to_string()])
            .unwrap();

        let guard2 = LeaseGuard::acquire();
        guard2
            .write(&["darkmux:e".to_string(), "darkmux:zzdup".to_string(), "darkmux:f".to_string()])
            .unwrap();

        let guard3 = LeaseGuard::acquire();
        guard3.write(&["darkmux:a".to_string()]).unwrap();

        let guard4 = LeaseGuard::acquire();
        guard4.write(&["darkmux:g".to_string()]).unwrap();

        let other_own_pid = std::process::id().wrapping_add(1);
        let models = live_leased_models(other_own_pid);
        assert_eq!(
            models,
            vec![
                "darkmux:a".to_string(),
                "darkmux:b".to_string(),
                "darkmux:c".to_string(),
                "darkmux:e".to_string(),
                "darkmux:f".to_string(),
                "darkmux:g".to_string(),
                "darkmux:zzdup".to_string(),
            ],
            "the union across 4 concurrent same-process holders must be fully sorted and \
             deduplicated, regardless of HashMap iteration order over ACTIVE_LEASES"
        );

        drop(guard1);
        drop(guard2);
        drop(guard3);
        drop(guard4);
    }

    /// Why: #2651.
    #[serial_test::serial]
    #[test]
    fn a_panicking_holder_releases_only_its_own_contribution_never_a_survivors() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let survivor = LeaseGuard::acquire();
        survivor.write(&["darkmux:survivor".to_string()]).unwrap();

        let unwound = std::panic::catch_unwind(|| {
            let doomed = LeaseGuard::acquire();
            doomed.write(&["darkmux:doomed".to_string()]).unwrap();
            panic!("simulated mid-dispatch panic (#2651 panic-path proof)");
        });
        assert!(unwound.is_err(), "precondition: the simulated panic must actually have unwound");

        let other_own_pid = std::process::id().wrapping_add(1);
        let models = live_leased_models(other_own_pid);
        assert_eq!(
            models,
            vec!["darkmux:survivor".to_string()],
            "a panicking holder's Drop must remove its own contribution (never pinning the \
             model forever) without touching a survivor's still-live lease (never evicting the \
             survivor's model mid-generation)"
        );

        let path = lease_path(&residency_dir(), std::process::id());
        assert!(path.exists(), "the survivor's lease file must still exist after the panic unwound");

        drop(survivor);
        assert!(!path.exists(), "the lease file is removed once the survivor itself drops");
    }

    // Same-process-inclusive read. Why: #2663.

    /// Why: #2663.
    #[serial_test::serial]
    #[test]
    fn all_live_leased_models_unions_cross_process_and_same_process_siblings_excluding_self() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());
        let dir = residency_dir();
        fs::create_dir_all(&dir).unwrap();

        let mut holder = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawning a short-lived holder process");
        let holder_pid = holder.id();
        let cross_process_lease = LeaseFile {
            pid: holder_pid,
            models: vec!["darkmux:cross-process".to_string()],
            loaded: vec![],
            started: None,
        };
        fs::write(lease_path(&dir, holder_pid), serde_json::to_string(&cross_process_lease).unwrap())
            .expect("hand-writing a lease for the external holder pid");

        let sibling = LeaseGuard::acquire();
        sibling.write(&["darkmux:sibling".to_string()]).unwrap();

        let calling = LeaseGuard::acquire();
        calling.write(&["darkmux:calling-own".to_string()]).unwrap();

        let mut models = calling.all_live_leased_models();
        models.sort();
        assert_eq!(
            models,
            vec!["darkmux:cross-process".to_string(), "darkmux:sibling".to_string()],
            "must include the cross-process lease AND the same-process sibling's lease, while \
             excluding the calling guard's own just-written contribution: {models:?}"
        );

        let _ = holder.kill();
        let _ = holder.wait();
    }

    /// Why: #2666.
    #[serial_test::serial]
    #[test]
    fn all_live_leased_models_deduplicates_the_same_model_named_by_two_siblings() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let sibling_a = LeaseGuard::acquire();
        sibling_a.write(&["darkmux:shared".to_string()]).unwrap();
        let sibling_b = LeaseGuard::acquire();
        sibling_b.write(&["darkmux:shared".to_string()]).unwrap();

        let calling = LeaseGuard::acquire();
        let models = calling.all_live_leased_models();

        assert_eq!(
            models,
            vec!["darkmux:shared".to_string()],
            "two siblings naming the same model id must collapse to ONE entry, sorted: {models:?}"
        );
    }

    /// Why: #2663.
    #[serial_test::serial]
    #[test]
    fn all_live_leased_models_stops_pinning_a_same_process_sibling_once_it_drops() {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let calling = LeaseGuard::acquire();
        calling.write(&["darkmux:calling-own".to_string()]).unwrap();

        {
            let withdrawing = LeaseGuard::acquire();
            withdrawing.write(&["darkmux:withdrawing".to_string()]).unwrap();
            assert_eq!(
                calling.all_live_leased_models(),
                vec!["darkmux:withdrawing".to_string()],
                "while still held, the sibling's model is pinned"
            );
        } // `withdrawing` drops here.

        assert!(
            calling.all_live_leased_models().is_empty(),
            "once the sibling's guard drops, its model must no longer be pinned"
        );
    }

    /// Why: #2651, #2663.
    #[serial_test::serial]
    #[test]
    fn all_live_leased_models_after_a_same_process_sibling_panics_keeps_the_survivor_drops_the_doomed(
    ) {
        let tmp = TempDir::new().unwrap();
        let _env = EnvGuard::set(tmp.path());

        let calling = LeaseGuard::acquire();
        calling.write(&["darkmux:calling-own".to_string()]).unwrap();

        let survivor = LeaseGuard::acquire();
        survivor.write(&["darkmux:survivor".to_string()]).unwrap();

        let unwound = std::panic::catch_unwind(|| {
            let doomed = LeaseGuard::acquire();
            doomed.write(&["darkmux:doomed".to_string()]).unwrap();
            panic!("simulated mid-dispatch panic (#2663 panic-path proof)");
        });
        assert!(unwound.is_err(), "precondition: the simulated panic must actually have unwound");

        assert_eq!(
            calling.all_live_leased_models(),
            vec!["darkmux:survivor".to_string()],
            "the survivor stays pinned; the panicked holder's contribution is gone (its Drop ran \
             during unwind) and the calling guard's own contribution is excluded"
        );

        drop(survivor);
    }
}
