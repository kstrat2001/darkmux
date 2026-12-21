//! (#2718) The conformance assertion the module-local state guards in this crate have to pass.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// `findings_dir()`, `mods_dir()` and `darkmux_flow::record()` never call `user_state_root()`, so the root
/// pin alone does not cover them (#2718).
pub(crate) struct RecordDestinationProbe {
    pub root: PathBuf,
    /// Whether each path existed while the guard was held: its `TempDir` root is gone once the probe returns.
    pub written: Vec<(PathBuf, bool)>,
}

/// `DARKMUX_AUDIT_DIR` is pinned, not just named: its presence switches the chained sink on (#2697).
/// RAII, so a panicking assertion still restores the environment.
struct SentinelRecordDirs {
    tmp: tempfile::TempDir,
    prev: Vec<(&'static str, Option<OsString>)>,
}

impl SentinelRecordDirs {
    const VARS: [(&'static str, &'static str); 4] = [
        ("DARKMUX_FINDINGS_DIR", "findings"),
        ("DARKMUX_MODS_DIR", "mods"),
        ("DARKMUX_FLOWS_DIR", "flows"),
        ("DARKMUX_AUDIT_DIR", "audit"),
    ];

    fn pin() -> Self {
        let tmp = tempfile::TempDir::new().expect("sentinel record dirs");
        let mut prev = Vec::new();
        for (var, sub) in Self::VARS {
            prev.push((var, std::env::var_os(var)));
            // SAFETY: caller holds #[serial_test::serial].
            unsafe { std::env::set_var(var, tmp.path().join(sub)) };
        }
        Self { tmp, prev }
    }

    fn path(&self) -> &Path {
        self.tmp.path()
    }

    /// Asserts on files, never on the run's status: a leaking run was EXIT=0.
    fn files(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(t) if t.is_dir() => walk(&path, out),
                    Ok(_) => out.push(path),
                    Err(_) => {}
                }
            }
        }
        let mut out = Vec::new();
        walk(self.tmp.path(), &mut out);
        out.sort();
        out
    }
}

impl Drop for SentinelRecordDirs {
    fn drop(&mut self) {
        // SAFETY: caller holds #[serial_test::serial].
        unsafe {
            for (var, prev) in &self.prev {
                match prev {
                    Some(v) => std::env::set_var(var, v),
                    None => std::env::remove_var(var),
                }
            }
        }
    }
}

/// `probe` must write through the production resolvers and drop the guard before returning; hand-built
/// paths would make this vacuous. The caller holds `#[serial_test::serial]`.
pub(crate) fn assert_guard_isolates_the_record_destinations(
    probe: impl FnOnce() -> RecordDestinationProbe,
) {
    let sentinel = SentinelRecordDirs::pin();
    let observed = probe();

    assert!(
        !observed.written.is_empty(),
        "the probe reported no writes at all; two path assertions over a write that never \
         happened prove nothing"
    );
    for (written, existed) in &observed.written {
        assert!(
            written.starts_with(&observed.root),
            "a record write must land under the guard's own root ({}), got {}",
            observed.root.display(),
            written.display()
        );
        assert!(
            existed,
            "the probe says it wrote {} but nothing was there while the guard was held",
            written.display()
        );
    }

    let leaked = sentinel.files();
    assert!(
        leaked.is_empty(),
        "{} file(s) reached the operator's pinned record destinations under {}. With a \
         normal environment these are their real findings store, their real flow day-file \
         and their hash-chained audit sink — and a chained record cannot be removed \
         without breaking the chain:\n{}",
        leaked.len(),
        sentinel.path().display(),
        leaked.iter().map(|p| format!("  {}", p.display())).collect::<Vec<_>>().join("\n"),
    );

    for (var, sub) in SentinelRecordDirs::VARS {
        assert_eq!(
            std::env::var_os(var).as_deref(),
            Some(sentinel.path().join(sub).as_os_str()),
            "the guard must restore the {var} it displaced"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial] // mutates DARKMUX_FINDINGS_DIR, a process-global
    fn the_sentinel_restores_the_ambient_findings_dir_even_when_the_assertion_panics() {
        const VAR: &str = "DARKMUX_FINDINGS_DIR";
        let ambient = std::env::var_os(VAR);
        // SAFETY: #[serial]. A value to be handed back, so "restored" is a
        // real observation rather than a coincidence of the environment.
        unsafe { std::env::set_var(VAR, "/darkmux-sentinel-ambient") };

        let prior_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_guard_isolates_the_record_destinations(|| panic!("a probe that blows up mid-write"));
        }));
        std::panic::set_hook(prior_hook);

        assert!(unwound.is_err(), "the probe's panic must propagate, not be swallowed");
        assert_eq!(
            std::env::var_os(VAR).as_deref(),
            Some(std::ffi::OsStr::new("/darkmux-sentinel-ambient")),
            "a panicking assertion must still hand the ambient {VAR} back"
        );

        // SAFETY: #[serial].
        unsafe {
            match ambient {
                Some(v) => std::env::set_var(VAR, v),
                None => std::env::remove_var(VAR),
            }
        }
    }

    /// Proves the guard covers these four destinations; a new writer is the execution-side check's job (#2717).
    #[test]
    #[serial_test::serial]
    fn the_guard_isolates_findings_mods_flows_and_the_audit_chain() {
        assert_guard_isolates_the_record_destinations(|| {
            let isolated = darkmux_types::test_isolation::IsolatedState::new();
            let root = isolated.path().to_path_buf();

            darkmux_flow::record(darkmux_flow::FlowRecord {
                ts: darkmux_flow::ts_utc_now(),
                level: darkmux_flow::Level::Info,
                category: darkmux_flow::Category::Work,
                tier: darkmux_flow::Tier::Darkmux,
                stage: darkmux_flow::Stage::Dispatch,
                action: darkmux_flow::FlowAction::DispatchTool,
                handle: "conformance".to_string(),
                phase_id: None,
                session_id: Some("sess-conformance".to_string()),
                execution_id: Some(darkmux_types::execution_id::ExecutionId::mint()),
                source: Some(darkmux_flow::FlowSource::CrewDispatch),
                model: None,
                reasoning: None,
                mission_id: None,
                machine_id: None,
                machine_uid: None,
                prev_hash: None,
                hash: None,
                payload: None,
            })
            .expect("the flow write must succeed, or this probe proves nothing");

            let record = crate::findings::build_record(
                "sess-conformance",
                1,
                darkmux_flow::ts_utc_now(),
                "create_finding",
                crate::findings::Proposer {
                    handle: "conformance".to_string(),
                    model: "test-model".to_string(),
                    machine_id: None,
                },
                crate::findings::Scope::default(),
                None,
                serde_json::json!({"note": "conformance"}),
            );
            let findings_root = crate::findings::findings_dir();
            crate::findings::materialize(&findings_root, &record).expect("finding write");

            let finding_path =
                crate::findings::record_path_at(&findings_root, "sess-conformance", 1);
            let finding_exists = finding_path.is_file();
            let mut written = vec![(finding_path, finding_exists)];
            // Read the day-file's name back, so a clock-boundary run reports the file that was created.
            let flows = darkmux_types::config_access::flows_dir();
            if let Ok(entries) = std::fs::read_dir(&flows) {
                let mut day_files: Vec<PathBuf> =
                    entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
                day_files.sort();
                written.extend(day_files.into_iter().map(|p| (p, true)));
            }

            RecordDestinationProbe { root, written }
        });
    }

}
