//! Dispatch liveness floor: markers to stderr and `<darkmux-home>/liveness/<pid>.log` that depend on
//! no config, Redis, audit or flow and never fail. Why: #1311; retention and its known gaps: #2653, #2654.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default retention for heartbeat files: 7 days.
const DEFAULT_LIVENESS_RETENTION_HOURS: u64 = 24 * 7;

/// The first marker of this process: the origin of the elapsed stamp.
fn start_instant() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// A marker before a case id is known: the case field is the pid.
pub fn liveness(phase: &str) {
    let pid = std::process::id();
    emit(phase, &pid.to_string(), "");
}

pub fn liveness_case(phase: &str, case: &str) {
    emit(phase, case, "");
}

/// `detail` must never carry a secret: host-only and item-name-only for anything credential-adjacent.
pub fn liveness_detail(phase: &str, case: &str, detail: &str) {
    emit(phase, case, detail);
}

fn emit(phase: &str, case: &str, detail: &str) {
    let pid = std::process::id();
    let ms = start_instant().elapsed().as_millis();
    let tail = if detail.is_empty() { String::new() } else { format!(" | {detail}") };
    let line = format!("{ts} +{ms}ms {phase} pid={pid} case={case}{tail}", ts = ts_utc_now());
    // stderr first, greppable in a run log; a quiet terminal skips the echo. Why: #563.
    echo_to(crate::diagnostics::verbose(), &mut std::io::stderr(), &line);
    // Every failure is swallowed: a marker never panics or blocks a dispatch. Why: #1311.
    let _ = append_heartbeat(pid, &line);
}

/// A closed stderr must never fail a marker.
fn echo_to(echo: bool, w: &mut dyn Write, line: &str) {
    if echo {
        let _ = writeln!(w, "[darkmux-liveness] {line}");
    }
}

fn append_heartbeat(pid: u32, line: &str) -> std::io::Result<()> {
    let dir = liveness_dir();
    fs::create_dir_all(&dir)?;
    // Prune before opening, so a recycled pid's aged-out file is gone first. Why: #2653.
    prune_once_per_dir(&dir);
    let path = dir.join(format!("{pid}.log"));
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")
}

/// Path resolution only: the floor cannot afford a config load.
fn darkmux_home_dir() -> PathBuf {
    crate::paths::user_root_guarded()
}

/// `pub` so every consumer targets the directory this module writes. Why: #2653.
pub fn liveness_dir() -> PathBuf {
    darkmux_home_dir().join("liveness")
}

/// A raw config peek, never `config_access`: the floor works before config loads. Why: #1311, #2653.
fn retention_hours() -> u64 {
    #[cfg(any(test, feature = "test-support"))]
    crate::env_audit::audit_env_read("DARKMUX_LIVENESS_RETENTION_HOURS");
    if let Ok(v) = std::env::var("DARKMUX_LIVENESS_RETENTION_HOURS") {
        if let Ok(n) = v.trim().parse::<u64>() {
            return n;
        }
    }
    raw_config_liveness_retention_hours().unwrap_or(DEFAULT_LIVENESS_RETENTION_HOURS)
}

/// `None` on any failure. `config_access` falls back to this too, so doctor and the prune pass agree.
/// Why: #2653.
pub(crate) fn raw_config_liveness_retention_hours() -> Option<u64> {
    let text = fs::read_to_string(darkmux_home_dir().join("config.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("runtime")?.get("liveness_retention_hours")?.as_u64()
}

/// A `.log` stem of ASCII digits only (no sign, no leading zero) that fits a `u32`; doctor shares it.
/// Why: #2653.
pub fn is_pid_log_file(path: &Path) -> bool {
    if path.extension().and_then(|e| e.to_str()) != Some("log") {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { return false };
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if stem.len() > 1 && stem.starts_with('0') {
        return false;
    }
    stem.parse::<u32>().is_ok()
}

/// Removes canonical `<pid>.log` regular files strictly older than `retention`; never a symlink, never
/// a future mtime, never fails. Why: #2653.
fn prune_stale_heartbeats(dir: &Path, retention: Duration, now: SystemTime) -> usize {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !is_pid_log_file(&path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else { continue };
        let age = now.duration_since(modified).unwrap_or(Duration::ZERO);
        if age > retention && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// At most once per (process, directory).
fn prune_once_per_dir(dir: &Path) {
    static PRUNED_DIRS: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    let set = PRUNED_DIRS.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let mut guard = match set.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.insert(dir.to_path_buf()) {
        drop(guard);
        let hours = retention_hours();
        // Why: #2653.
        if hours == 0 {
            return;
        }
        let retention = Duration::from_secs(hours.saturating_mul(3600));
        prune_stale_heartbeats(dir, retention, SystemTime::now());
    }
}

/// Why: #1311.
fn ts_utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, mo, d) = epoch_to_yyyymmdd(secs);
    let secs_of_day = secs.rem_euclid(86_400);
    let (h, mi, s) = (secs_of_day / 3600, (secs_of_day % 3600) / 60, secs_of_day % 60);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Unix epoch seconds -> (year, month, day) in UTC (Howard Hinnant, public
/// domain). Same algorithm as `darkmux_flow::schema::epoch_to_yyyymmdd`.
fn epoch_to_yyyymmdd(epochs: i64) -> (i32, u8, u8) {
    let days = epochs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z / 146_097 } else { (z - 146_096) / 146_097 };
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i32 + era as i32 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp as i32 + 3 } else { mp as i32 - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u8, d as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn echo_prints_the_prefixed_line_only_when_verbose() {
        let mut out = Vec::new();
        echo_to(true, &mut out, "T +1ms phase pid=1 case=c");
        assert_eq!(String::from_utf8(out).unwrap(), "[darkmux-liveness] T +1ms phase pid=1 case=c\n");
        let mut quiet = Vec::new();
        echo_to(false, &mut quiet, "T +1ms phase pid=1 case=c");
        assert!(quiet.is_empty());
    }

    #[serial_test::serial]
    #[test]
    fn heartbeat_file_is_written_when_the_echo_is_suppressed() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()); }
        let mut quiet = Vec::new();
        echo_to(false, &mut quiet, "quiet-line");
        append_heartbeat(std::process::id(), "quiet-line").unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert!(quiet.is_empty());
        assert!(read_only_heartbeat(&tmp.path().join("liveness")).contains("quiet-line"));
    }

    fn read_only_heartbeat(liveness_dir: &std::path::Path) -> String {
        let mut logs: Vec<_> = fs::read_dir(liveness_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "log"))
            .collect();
        assert_eq!(logs.len(), 1, "expected exactly one heartbeat file, got {logs:?}");
        fs::read_to_string(logs.pop().unwrap()).unwrap()
    }

    #[serial_test::serial]
    #[test]
    fn the_floor_home_is_the_resolved_root_and_never_the_real_home_in_tests() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", format!(" {} ", tmp.path().display())); }
        let set = liveness_dir();
        unsafe { std::env::remove_var("DARKMUX_HOME"); }
        let unset = liveness_dir();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(set, tmp.path().join("liveness"));
        assert_eq!(unset, crate::paths::test_isolated_root().join("liveness"));
    }

    #[serial_test::serial]
    #[test]
    fn liveness_writes_markers_to_the_heartbeat_file_in_order() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()); }

        liveness("process-start");
        liveness_case("config-resolved", "acme/repo@abc123");
        liveness_detail("bundling-done", "acme/repo@abc123", "bundles=3 files=2");
        liveness("done");

        let body = read_only_heartbeat(&tmp.path().join("liveness"));
        // Line shape: `<ts> +<ms>ms <phase> pid=.. case=.. [| detail]`; phase is the third token.
        let phases: Vec<&str> = body
            .lines()
            .filter_map(|l| l.split_whitespace().nth(2))
            .collect();
        assert_eq!(
            phases,
            ["process-start", "config-resolved", "bundling-done", "done"],
            "body was:\n{body}"
        );
        assert!(body.contains("case=acme/repo@abc123"), "body was:\n{body}");
        assert!(body.contains(&format!("case={}", std::process::id())), "body was:\n{body}");
        assert!(body.lines().all(|l| l.contains("ms ")), "elapsed stamp missing:\n{body}");
        assert!(body.contains("| bundles=3 files=2"), "detail missing:\n{body}");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn liveness_is_infallible_when_the_dir_cannot_be_created() {
        // Why: #1311.
        let tmp = TempDir::new().unwrap();
        let a_file = tmp.path().join("not-a-dir");
        fs::write(&a_file, b"x").unwrap();
        let unwritable_home = a_file.join("home"); // a child path of a plain file
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", &unwritable_home); }

        // No panic is the assertion.
        liveness("process-start");
        liveness_case("credential-read:darkmux-azure", "acme/repo@abc123");

        assert!(!unwritable_home.join("liveness").exists());

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    #[test]
    fn ts_utc_now_is_rfc3339_ish_20_chars() {
        let ts = ts_utc_now();
        assert_eq!(ts.len(), 20, "expected YYYY-MM-DDTHH:MM:SSZ (20 chars), got {ts:?}");
        assert!(ts.ends_with('Z') && ts.as_bytes()[10] == b'T', "shape wrong: {ts:?}");
    }

    // Retention pruning. Why: #2653.

    struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }
    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var(key).ok();
            unsafe { std::env::set_var(key, value) };
            Self { key, prev }
        }
        fn unset(key: &'static str) -> Self {
            let prev = std::env::var(key).ok();
            unsafe { std::env::remove_var(key) };
            Self { key, prev }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    fn touch_with_mtime(path: &std::path::Path, mtime: SystemTime) {
        let f = fs::File::create(path).unwrap();
        f.set_modified(mtime).unwrap();
    }

    fn set_mtime(path: &std::path::Path, mtime: SystemTime) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(mtime).unwrap();
    }

    #[test]
    fn prune_stale_heartbeats_boundary_cases() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let now = SystemTime::now();
        let retention = Duration::from_secs(3600);

        touch_with_mtime(&dir.join("100.log"), now - retention - Duration::from_secs(1));
        touch_with_mtime(&dir.join("200.log"), now - retention + Duration::from_secs(1));
        // Exactly at the cutoff: kept (removal is on strictly greater age).
        touch_with_mtime(&dir.join("300.log"), now - retention);
        // Future mtime (clock skew) reads as age zero: never removed.
        touch_with_mtime(&dir.join("400.log"), now + Duration::from_secs(3600));
        touch_with_mtime(&dir.join("not-a-pid.log"), now - retention - Duration::from_secs(1_000));
        touch_with_mtime(&dir.join("500.lock"), now - retention - Duration::from_secs(1_000));
        fs::create_dir(dir.join("600.log")).unwrap();

        let removed = prune_stale_heartbeats(dir, retention, now);

        assert_eq!(removed, 1, "only the strictly-aged-out pid file is removed");
        assert!(!dir.join("100.log").exists(), "aged-out pid file must be gone");
        assert!(dir.join("200.log").exists(), "just inside the window is kept");
        assert!(dir.join("300.log").exists(), "exactly at the cutoff is kept (exclusive boundary)");
        assert!(dir.join("400.log").exists(), "a future mtime (clock skew) is never removed");
        assert!(dir.join("not-a-pid.log").exists(), "a non-pid filename is never touched");
        assert!(dir.join("500.lock").exists(), "a non-.log file (e.g. host-sampler.lock) is never touched");
        assert!(dir.join("600.log").exists(), "a directory, not a regular file, is never touched");
    }

    /// Why: #2653.
    #[test]
    fn prune_stale_heartbeats_never_deletes_a_symlink_even_when_it_looks_ancient() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let target = dir.join("target-file.txt");
        fs::write(&target, "target").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("777.log")).unwrap();

        let now = SystemTime::now() + Duration::from_secs(1_000 * 3600);
        let retention = Duration::from_secs(3600);

        let removed = prune_stale_heartbeats(dir, retention, now);

        assert_eq!(removed, 0, "a symlink must never be treated as a prunable regular file");
        assert!(dir.join("777.log").exists(), "the symlink itself must survive");
        assert!(target.exists(), "the symlink's target must survive too");
    }

    /// Why: #2653.
    #[test]
    fn prune_stale_heartbeats_rejects_a_leading_plus_or_leading_zeros() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let now = SystemTime::now();
        let retention = Duration::from_secs(3600);
        let old = now - retention - Duration::from_secs(1);

        touch_with_mtime(&dir.join("+5.log"), old);
        touch_with_mtime(&dir.join("0012345.log"), old);
        touch_with_mtime(&dir.join("5.log"), old);

        let removed = prune_stale_heartbeats(dir, retention, now);

        assert_eq!(removed, 1, "only the canonical `5.log` is removed");
        assert!(dir.join("+5.log").exists(), "a leading `+` is not a canonical pid stem");
        assert!(dir.join("0012345.log").exists(), "a leading zero is not a canonical pid stem");
        assert!(!dir.join("5.log").exists(), "the canonical pid file is removed as normal");
    }

    #[test]
    fn prune_stale_heartbeats_on_a_dir_with_nothing_prunable_removes_nothing() {
        let tmp = TempDir::new().unwrap();
        touch_with_mtime(&tmp.path().join("1.log"), SystemTime::now());
        assert_eq!(
            prune_stale_heartbeats(tmp.path(), Duration::from_secs(3600), SystemTime::now()),
            0
        );
        assert!(tmp.path().join("1.log").exists());
    }

    #[test]
    fn prune_stale_heartbeats_on_an_empty_dir_removes_nothing() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(
            prune_stale_heartbeats(tmp.path(), Duration::from_secs(3600), SystemTime::now()),
            0
        );
    }

    #[test]
    fn prune_stale_heartbeats_on_a_missing_dir_is_a_noop_not_a_panic() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist");
        assert_eq!(
            prune_stale_heartbeats(&missing, Duration::from_secs(3600), SystemTime::now()),
            0
        );
    }

    #[serial_test::serial]
    #[test]
    fn retention_hours_env_override_wins() {
        let _g = EnvGuard::set("DARKMUX_LIVENESS_RETENTION_HOURS", "42");
        assert_eq!(retention_hours(), 42);
    }

    #[serial_test::serial]
    #[test]
    fn retention_hours_reads_the_config_json_field_when_env_is_unset() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("config.json"), r#"{"runtime":{"liveness_retention_hours":42}}"#)
            .unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", tmp.path().to_str().unwrap());
        let _ret = EnvGuard::unset("DARKMUX_LIVENESS_RETENTION_HOURS");
        assert_eq!(retention_hours(), 42);
    }

    #[serial_test::serial]
    #[test]
    fn retention_hours_falls_back_to_the_default_on_malformed_config_json() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("config.json"), "{not valid json").unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", tmp.path().to_str().unwrap());
        let _ret = EnvGuard::unset("DARKMUX_LIVENESS_RETENTION_HOURS");
        assert_eq!(retention_hours(), DEFAULT_LIVENESS_RETENTION_HOURS);
    }

    #[serial_test::serial]
    #[test]
    fn retention_hours_falls_back_to_the_default_with_no_config_json_at_all() {
        let tmp = TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", tmp.path().to_str().unwrap());
        let _ret = EnvGuard::unset("DARKMUX_LIVENESS_RETENTION_HOURS");
        assert_eq!(retention_hours(), DEFAULT_LIVENESS_RETENTION_HOURS);
    }

    /// Why: #2653.
    #[serial_test::serial]
    #[test]
    fn liveness_prunes_an_unrelated_stale_heartbeat_file_on_write() {
        let tmp = TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", tmp.path().to_str().unwrap());
        let _ret = EnvGuard::set("DARKMUX_LIVENESS_RETENTION_HOURS", "1");

        let dir = tmp.path().join("liveness");
        fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("999999.log");
        fs::write(&stale, "an old, unrelated dispatch's leftover marker\n").unwrap();
        set_mtime(&stale, SystemTime::now() - Duration::from_secs(2 * 3600));

        liveness("process-start");

        assert!(!stale.exists(), "a heartbeat file older than the retention window must be pruned on write");
    }

    /// Why: #2653.
    #[serial_test::serial]
    #[test]
    fn liveness_recovers_from_a_same_pid_collision_instead_of_appending_into_the_stale_file() {
        let tmp = TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", tmp.path().to_str().unwrap());
        let _ret = EnvGuard::set("DARKMUX_LIVENESS_RETENTION_HOURS", "1");

        let dir = tmp.path().join("liveness");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let stale = dir.join(format!("{pid}.log"));
        fs::write(&stale, "leftover from an unrelated dispatch that once held this same pid\n").unwrap();
        set_mtime(&stale, SystemTime::now() - Duration::from_secs(2 * 3600));

        liveness("process-start");

        let body = fs::read_to_string(&stale).unwrap();
        assert!(
            !body.contains("leftover from an unrelated dispatch"),
            "a stale same-pid file past the retention window must be replaced, not appended \
             into — body was:\n{body}"
        );
        assert!(body.contains("process-start"), "the new marker must still land: {body}");
    }

    /// Why: #2653.
    #[serial_test::serial]
    #[test]
    fn retention_zero_disables_pruning_instead_of_deleting_everything() {
        let tmp = TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", tmp.path().to_str().unwrap());
        let _ret = EnvGuard::set("DARKMUX_LIVENESS_RETENTION_HOURS", "0");

        let dir = tmp.path().join("liveness");
        fs::create_dir_all(&dir).unwrap();
        let old = SystemTime::now() - Duration::from_secs(1);
        // Above any real pid: in a PID namespace this process's own is a small one. Why: #3710.
        for pid in (u32::MAX - 49)..=u32::MAX {
            let p = dir.join(format!("{pid}.log"));
            fs::write(&p, "x").unwrap();
            set_mtime(&p, old);
        }

        liveness("process-start");

        let survivors = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("log"))
            .count();
        assert_eq!(
            survivors, 51,
            "retention=0 must prune NOTHING (50 seeded files + this process's own new heartbeat)"
        );
    }
}
