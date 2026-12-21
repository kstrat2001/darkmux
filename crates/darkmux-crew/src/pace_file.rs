//! (#2706) `<host_out>/pace.json`, read by `runtime/src/pace.rs`, one module for every writer. A pause holds only while
//! re-stamped (#2114), and no release is written over another writer's live pause. Why: #3638.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Must match `runtime/src/pace.rs`'s `pace_file_path`; `pace_file_path_matches_runtime_out_base` pins it.
pub fn path(host_out: &Path) -> PathBuf {
    host_out.join("pace.json")
}

/// Mirrors `runtime/src/pace.rs`'s `PaceFile` fields. Why: #2114.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct PaceFile<'a> {
    pause: bool,
    reason: &'a str,
    state: String,
    written_at_ms: u64,
    /// (#2774 tier 2) A host-set turn delay the runtime applies at the next turn boundary; absent means none.
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_delay_ms: Option<u64>,
}

/// Read from the other writers' live state, not the file. Why: #3638.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OtherPacing {
    pub pausing: bool,
    /// The thermal duty cycle in force, `(turn_delay_ms, state)`, written back by a writer that lets go.
    pub duty_cycle: Option<(u64, String)>,
}

pub const THERMAL_DUTY_REASON: &str = "thermal-duty-cycle";

/// Writes nothing while another writer holds a live pause; else the duty cycle in force, else a plain release.
/// Returns whether it wrote. Why: #3638.
pub(crate) fn release(host_out: &Path, others: &OtherPacing, reason: &str, state: &str) -> bool {
    if others.pausing {
        return false;
    }
    match &others.duty_cycle {
        Some((delay, thermal_state)) => {
            write_with_turn_delay(host_out, false, THERMAL_DUTY_REASON, thermal_state, Some(*delay))
        }
        None => write(host_out, false, reason, state),
    }
    true
}

fn now_epoch_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Atomic (a same-directory temp file renamed onto the path), so the runtime's poll never reads a torn file.
/// Best-effort; `reason` is opaque text the runtime echoes back.
pub(crate) fn write(host_out: &Path, pause: bool, reason: &str, state: &str) {
    write_with_turn_delay(host_out, pause, reason, state, None)
}

/// (#2774 tier 2) [`write`] plus a host-set turn delay.
pub(crate) fn write_with_turn_delay(
    host_out: &Path,
    pause: bool,
    reason: &str,
    state: &str,
    turn_delay_ms: Option<u64>,
) {
    let pace =
        PaceFile { pause, reason, state: state.to_string(), written_at_ms: now_epoch_ms(), turn_delay_ms };
    let _ = std::fs::create_dir_all(host_out);
    let Ok(json) = serde_json::to_string(&pace) else { return };
    // Unique per write (pid + epoch-ns): more than one governor writes this file.
    let tmp_path = host_out.join(format!(
        ".pace.json.tmp.{}.{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    ));
    if std::fs::write(&tmp_path, &json).is_ok() {
        let _ = std::fs::rename(&tmp_path, path(host_out));
    }
    #[cfg(test)]
    write_log::record(host_out, pause, reason, turn_delay_ms);
}

/// Every write this thread made, so a test can check each write inside a tick. Thread-local, test builds only.
#[cfg(test)]
pub(crate) mod write_log {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Write {
        pub pause: bool,
        pub reason: String,
        pub turn_delay_ms: Option<u64>,
    }

    thread_local! {
        static LOG: RefCell<Vec<(PathBuf, Write)>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn record(host_out: &Path, pause: bool, reason: &str, turn_delay_ms: Option<u64>) {
        let write = Write { pause, reason: reason.to_string(), turn_delay_ms };
        LOG.with(|l| l.borrow_mut().push((host_out.to_path_buf(), write)));
    }

    pub(crate) fn take(host_out: &Path) -> Vec<Write> {
        LOG.with(|l| {
            let mut log = l.borrow_mut();
            let (mine, rest): (Vec<_>, Vec<_>) = log.drain(..).partition(|(p, _)| p == host_out);
            *log = rest;
            mine.into_iter().map(|(_, w)| w).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_written_shape_is_exactly_what_the_runtime_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), true, "battery", "38%");
        let raw = std::fs::read_to_string(path(dir.path())).expect("pace file written");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(v["pause"], true);
        assert_eq!(v["reason"], "battery");
        assert_eq!(v["state"], "38%");
        assert!(v["written_at_ms"].as_u64().unwrap_or(0) > 0, "the heartbeat stamp is load-bearing: {raw}");
        assert!(
            v.get("expires").is_none(),
            "#2114 cf1b1993 replaced the expires flag with a pure heartbeat contract — writing \
             one would be dead data the runtime no longer reads"
        );
    }

    #[test]
    fn a_second_write_replaces_the_first_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), true, "battery", "38%");
        write(dir.path(), false, "battery", "62%");
        let raw = std::fs::read_to_string(path(dir.path())).expect("pace file");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(v["pause"], false, "the newer write wins");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("readdir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".pace.json.tmp."))
            .collect();
        assert!(leftovers.is_empty(), "the rename must consume the temp file: {leftovers:?}");
    }

    #[test]
    fn write_with_turn_delay_carries_the_third_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_with_turn_delay(dir.path(), false, "thermal-duty-cycle", "fair", Some(15_000));
        let raw = std::fs::read_to_string(path(dir.path())).expect("pace file written");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(v["pause"], false, "duty-cycle is NOT a pause");
        assert_eq!(v["turn_delay_ms"], 15_000);
    }

    #[test]
    fn plain_write_omits_turn_delay_ms_entirely() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), true, "thermal", "serious");
        let raw = std::fs::read_to_string(path(dir.path())).expect("pace file written");
        let v: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert!(
            v.get("turn_delay_ms").is_none(),
            "an ordinary pause/resume write must not carry a stale or spurious turn_delay_ms key: {raw}"
        );
    }

    #[test]
    fn a_release_writes_nothing_over_another_writers_live_pause() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), true, "battery", "38%");
        let held = OtherPacing { pausing: true, duty_cycle: Some((15_000, "fair".into())) };
        assert!(!release(dir.path(), &held, "budget", "ep"), "a live pause is never written over");
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path(dir.path())).unwrap()).unwrap();
        assert_eq!((v["pause"].as_bool(), v["reason"].as_str()), (Some(true), Some("battery")));
    }

    #[test]
    fn a_release_restores_the_duty_cycle_or_writes_a_plain_resume() {
        let dir = tempfile::tempdir().expect("tempdir");
        let duty = OtherPacing { pausing: false, duty_cycle: Some((15_000, "fair".into())) };
        assert!(release(dir.path(), &duty, "battery", "60%"));
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path(dir.path())).unwrap()).unwrap();
        assert_eq!(
            (v["pause"].as_bool(), v["reason"].as_str(), v["state"].as_str(), v["turn_delay_ms"].as_u64()),
            (Some(false), Some(THERMAL_DUTY_REASON), Some("fair"), Some(15_000))
        );
        assert!(release(dir.path(), &OtherPacing::default(), "battery", "60%"));
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path(dir.path())).unwrap()).unwrap();
        assert_eq!((v["pause"].as_bool(), v["reason"].as_str(), v.get("turn_delay_ms")), (Some(false), Some("battery"), None));
    }

    #[test]
    fn the_path_is_the_out_dir_join_the_runtime_performs() {
        assert_eq!(path(Path::new("/darkmux-out")), PathBuf::from("/darkmux-out/pace.json"));
    }
}
