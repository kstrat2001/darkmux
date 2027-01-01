//! darkmux's LM Studio ownership contract: which instances are darkmux's, and the sweep that
//! unloads them. Why: #52, #1274. The pure vocabulary is `darkmux_gestalt::ownership`.

use darkmux_types::ProfileModel;

pub use darkmux_gestalt::is_darkmux_owned;

/// An explicit `identifier` passes through (the documented opt-out); else `darkmux:<id>`.
pub fn namespaced_identifier(m: &ProfileModel) -> String {
    darkmux_gestalt::namespaced_identifier(&m.id, m.identifier.as_deref())
}

/// Why: #2774.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectedModel {
    pub identifier: String,
    pub context: u64,
}

/// What `machine eject` prints and the tier-5 stop records, from one split: #2774.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EjectSummary {
    pub ejected: Vec<EjectedModel>,
    pub user_loaded_count: usize,
    /// Why: #2774.
    pub failed: Vec<EjectFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectFailure {
    pub identifier: String,
    pub error: String,
}

/// The one place that decides what counts as darkmux's (contract 4): #2774, #1274.
fn partition_by_ownership(loaded: &[darkmux_types::LoadedModel]) -> (Vec<&darkmux_types::LoadedModel>, usize) {
    let managed: Vec<_> = loaded.iter().filter(|m| is_darkmux_owned(&m.identifier)).collect();
    let user_loaded_count = loaded.len().saturating_sub(managed.len());
    (managed, user_loaded_count)
}

/// Unloads every `darkmux:` resident, continuing past a failure; only a failed listing is an `Err`.
/// Shared by `machine eject` and the tier-5 thermal stop: #2774.
pub fn eject_all_managed(dry_run: bool) -> anyhow::Result<EjectSummary> {
    let engine = crate::engine::lmstudio();
    let loaded = engine.loaded()?;
    eject_managed_inner(
        &loaded,
        dry_run,
        &|id| engine.unload(id),
        &|| engine.loaded(),
    )
}

pub(crate) fn eject_managed_inner(
    loaded: &[darkmux_types::LoadedModel],
    dry_run: bool,
    unload: &dyn Fn(&str) -> anyhow::Result<()>,
    recheck_loaded: &dyn Fn() -> anyhow::Result<Vec<darkmux_types::LoadedModel>>,
) -> anyhow::Result<EjectSummary> {
    let (managed, user_loaded_count) = partition_by_ownership(loaded);
    let (mut ejected, mut failed) = eject_each(&managed, dry_run, unload);
    if !dry_run && !ejected.is_empty() {
        if let Ok(recheck) = recheck_loaded() {
            let still_resident: std::collections::HashSet<String> =
                recheck.into_iter().map(|m| m.identifier).collect();
            ejected = reconcile_still_resident(ejected, &mut failed, &still_resident);
        }
    }
    Ok(EjectSummary { ejected, user_loaded_count, failed })
}

fn reconcile_still_resident(
    ejected: Vec<EjectedModel>,
    failed: &mut Vec<EjectFailure>,
    still_resident: &std::collections::HashSet<String>,
) -> Vec<EjectedModel> {
    let mut actually_ejected = Vec::with_capacity(ejected.len());
    for m in ejected {
        if still_resident.contains(&m.identifier) {
            failed.push(EjectFailure {
                identifier: m.identifier,
                error: "model still resident after unload".to_string(),
            });
        } else {
            actually_ejected.push(m);
        }
    }
    actually_ejected
}

/// The loop with the unloader injected, so continuing past a failure is tested: #2774.
fn eject_each(
    managed: &[&darkmux_types::LoadedModel],
    dry_run: bool,
    unload: &dyn Fn(&str) -> anyhow::Result<()>,
) -> (Vec<EjectedModel>, Vec<EjectFailure>) {
    let mut ejected = Vec::with_capacity(managed.len());
    let mut failed = Vec::new();
    for m in managed {
        if !dry_run {
            // (#3083) An instance already gone is the end state the eject wants.
            let outcome = unload(&m.identifier)
                .or_else(|e| if crate::engine::is_not_resident(&e) { Ok(()) } else { Err(e) });
            if let Err(e) = outcome {
                failed.push(EjectFailure {
                    identifier: m.identifier.clone(),
                    error: format!("{e:#}"),
                });
                continue;
            }
        }
        ejected.push(EjectedModel { identifier: m.identifier.clone(), context: m.context });
    }
    (ejected, failed)
}

/// Why: #3450.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectedServer {
    pub endpoint: String,
    pub model: String,
    pub pid: u32,
    /// The thermal stop only: #3450.
    pub without_lock: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerEjectSummary {
    pub stopped: Vec<EjectedServer>,
    pub held: Vec<EjectedServer>,
    /// Its record no longer matched a live process of darkmux's (`StopOutcome::NotRunning`).
    pub skipped: Vec<EjectedServer>,
    /// `identifier` is the endpoint id.
    pub failed: Vec<EjectFailure>,
}

impl ServerEjectSummary {
    pub fn is_empty(&self) -> bool {
        self.stopped.is_empty() && self.held.is_empty() && self.skipped.is_empty() && self.failed.is_empty()
    }
}

/// Only a server whose record matches the live process (contract 4); a held one is kept: #3450.
pub fn eject_servers(dry_run: bool) -> ServerEjectSummary {
    let probe = darkmux_types::residency_lease::LeaseGuard::acquire();
    let dirs = crate::engine::server::Dirs::under_home();
    let held = dispatch_holds(&probe);
    eject_servers_in(&dirs, dry_run, crate::engine::server::Bounds::default(), &held)
}

/// Held or not, the thermal tier-5 stop; only a process its record matches is signaled: #3450.
pub fn stop_all_servers() -> ServerEjectSummary {
    stop_all_servers_in(&crate::engine::server::Dirs::under_home(), crate::engine::server::Bounds::default())
}

pub(crate) fn stop_all_servers_in(dirs: &crate::engine::server::Dirs, bounds: crate::engine::server::Bounds) -> ServerEjectSummary {
    eject_servers_with(dirs, false, &|_| false, &|rec| crate::engine::server::stop_for_thermal(dirs, rec, bounds))
}

/// `probe` leases nothing, so every dispatch's lease counts, in this process or another.
fn dispatch_holds(probe: &darkmux_types::residency_lease::LeaseGuard) -> impl Fn(&darkmux_types::engine_record::EngineRecord) -> bool + '_ {
    move |rec| probe.all_live_leased_models().contains(&crate::engine::server::served_name(rec))
}

pub(crate) fn eject_servers_in(
    dirs: &crate::engine::server::Dirs,
    dry_run: bool,
    bounds: crate::engine::server::Bounds,
    held: crate::engine::server::Held<'_>,
) -> ServerEjectSummary {
    eject_servers_with(dirs, dry_run, held, &|rec| crate::engine::server::stop_if_idle(dirs, rec, bounds, held))
}

type StopOne<'a> = &'a dyn Fn(
    &darkmux_types::engine_record::EngineRecord,
) -> Result<crate::engine::server::StopOutcome, crate::engine::server::ServerError>;

/// The stop is injected so each outcome's report is tested without racing a process's exit.
fn eject_servers_with(
    dirs: &crate::engine::server::Dirs,
    dry_run: bool,
    held: crate::engine::server::Held<'_>,
    stop: StopOne<'_>,
) -> ServerEjectSummary {
    use crate::engine::server::{self, StopOutcome};
    let mut summary = ServerEjectSummary::default();
    // Including leaders that exited leaving workers on the port: still darkmux's, still holding memory.
    let ours = darkmux_types::engine_record::list_in(&dirs.records)
        .0
        .into_iter()
        .filter(|r| server::alive(r) || server::left_behind(dirs, &r.endpoint).is_some());
    for rec in ours {
        let entry = EjectedServer { endpoint: rec.endpoint.clone(), model: rec.model.clone(), pid: rec.pid, without_lock: false };
        let outcome = match dry_run {
            true if held(&rec) => Ok(StopOutcome::Held),
            true => Ok(StopOutcome::Stopped),
            false => stop(&rec),
        };
        summary.file(entry, outcome);
    }
    summary
}

impl ServerEjectSummary {
    fn file(
        &mut self,
        entry: EjectedServer,
        outcome: Result<crate::engine::server::StopOutcome, crate::engine::server::ServerError>,
    ) {
        use crate::engine::server::StopOutcome;
        match outcome {
            Ok(StopOutcome::Stopped) => self.stopped.push(entry),
            Ok(StopOutcome::StoppedWithoutLock) => self.stopped.push(EjectedServer { without_lock: true, ..entry }),
            Ok(StopOutcome::Held) => self.held.push(entry),
            Ok(StopOutcome::NotRunning) => self.skipped.push(entry),
            Err(e) => self.failed.push(EjectFailure { identifier: entry.endpoint, error: e.to_string() }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lease is written under `<DARKMUX_HOME>/residency`, so the test owns its home: #3674.
    /// Declare it before any `LeaseGuard` so the guards drop first.
    struct TempHome {
        dir: tempfile::TempDir,
        prev: Option<std::ffi::OsString>,
    }

    impl TempHome {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let prev = std::env::var_os("DARKMUX_HOME");
            // SAFETY: every caller is #[serial]; restored in Drop.
            unsafe { std::env::set_var("DARKMUX_HOME", dir.path()) };
            Self { dir, prev }
        }

        fn own_lease(&self) -> std::path::PathBuf {
            self.dir.path().join("residency").join(format!("{}.lease", std::process::id()))
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            // SAFETY: as in `new`.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    #[test]
    fn namespaced_identifier_uses_prefix_when_no_override() {
        let m = ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            endpoint: None,
            extras: Default::default(),
            id: "qwen3.6-35b-a3b".into(),
            n_ctx: Some(100_000),
            capabilities: Default::default(),
            identifier: None,
        };
        assert_eq!(namespaced_identifier(&m), "darkmux:qwen3.6-35b-a3b");
    }

    #[test]
    fn namespaced_identifier_passes_through_explicit_id() {
        let m = ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            endpoint: None,
            extras: Default::default(),
            id: "qwen3.6-35b-a3b".into(),
            n_ctx: Some(100_000),
            capabilities: Default::default(),
            identifier: Some("my-custom-alias".into()),
        };
        assert_eq!(namespaced_identifier(&m), "my-custom-alias");
    }

    #[test]
    fn is_darkmux_owned_detects_namespace() {
        assert!(is_darkmux_owned("darkmux:qwen3.6-35b-a3b"));
        assert!(is_darkmux_owned("darkmux:anything-after"));
        assert!(!is_darkmux_owned("qwen3.6-35b-a3b"));
        assert!(!is_darkmux_owned("user-loaded-model"));
        assert!(!is_darkmux_owned("my-custom-alias"));
        assert!(!is_darkmux_owned("dark:foo"));
        assert!(!is_darkmux_owned("predarkmux:foo"));
    }

    fn loaded(identifier: &str) -> darkmux_types::LoadedModel {
        darkmux_types::LoadedModel {
            identifier: identifier.to_string(),
            model: identifier.to_string(),
            status: "loaded".to_string(),
            size: "18GB".to_string(),
            context: 100_000,
            queued: None,
        }
    }

    #[test]
    fn partition_by_ownership_splits_on_the_namespace_only() {
        let rows = vec![loaded("darkmux:qwen3.6-35b-a3b"), loaded("user-loaded-model"), loaded("darkmux:coder")];
        let (managed, user_loaded_count) = partition_by_ownership(&rows);
        assert_eq!(managed.len(), 2, "only the two darkmux: entries are ours to touch");
        assert_eq!(user_loaded_count, 1, "the bare identifier is user state, counted but untouched");
        assert!(managed.iter().all(|m| m.identifier.starts_with("darkmux:")));
    }

    #[test]
    fn partition_by_ownership_on_all_user_state_ejects_nothing() {
        let rows = vec![loaded("user-a"), loaded("user-b")];
        let (managed, user_loaded_count) = partition_by_ownership(&rows);
        assert!(managed.is_empty(), "no darkmux: entries — nothing is ours");
        assert_eq!(user_loaded_count, 2);
    }

    /// Why: #2774.
    #[test]
    fn one_stuck_model_does_not_stop_the_rest_of_the_eject() {
        let rows = vec![loaded("darkmux:a"), loaded("darkmux:stuck"), loaded("darkmux:c")];
        let (managed, _) = partition_by_ownership(&rows);
        let (ejected, failed) = eject_each(&managed, false, &|id| {
            if id == "darkmux:stuck" {
                anyhow::bail!("lms unload failed: device busy");
            }
            Ok(())
        });
        let ejected_ids: Vec<&str> = ejected.iter().map(|m| m.identifier.as_str()).collect();
        assert_eq!(
            ejected_ids,
            vec!["darkmux:a", "darkmux:c"],
            "the model AFTER the failure must still be attempted and released"
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].identifier, "darkmux:stuck");
        assert!(failed[0].error.contains("device busy"), "the cause must survive: {:?}", failed[0]);
    }

    /// Why: #3083.
    #[test]
    fn eject_of_an_already_gone_model_is_not_a_failure() {
        let rows = vec![loaded("darkmux:gone")];
        let summary = eject_managed_inner(
            &rows,
            false,
            &|id| crate::lms::verify_unload_outcome(true, "Model Not Found\nCannot find a model with the identifier darkmux:gone", id),
            &|| Ok(Vec::new()),
        )
        .unwrap();
        assert!(summary.failed.is_empty(), "got {:?}", summary.failed);
        assert_eq!(summary.ejected.len(), 1);
    }

    #[test]
    fn a_clean_eject_reports_no_failures_and_a_dry_run_attempts_nothing() {
        let rows = vec![loaded("darkmux:a"), loaded("darkmux:b")];
        let (managed, _) = partition_by_ownership(&rows);

        let (ejected, failed) = eject_each(&managed, false, &|_| Ok(()));
        assert_eq!(ejected.len(), 2);
        assert!(failed.is_empty());

        let attempts = std::cell::RefCell::new(0u32);
        let (would_eject, failed) = eject_each(&managed, true, &|_| {
            *attempts.borrow_mut() += 1;
            anyhow::bail!("a dry run must never reach the unloader");
        });
        assert_eq!(*attempts.borrow(), 0, "dry_run calls the unloader zero times");
        assert_eq!(would_eject.len(), 2, "a dry run still reports what WOULD come out");
        assert!(failed.is_empty());
    }

    #[test]
    fn eject_sweep_rechecks_residency_and_fails_still_resident_models() {
        let rows = vec![loaded("darkmux:ghost"), loaded("darkmux:gone")];
        let recheck = vec![loaded("darkmux:ghost")];
        let summary = eject_managed_inner(
            &rows,
            false,
            &|_| Ok(()),
            &|| Ok(recheck.clone()),
        ).expect("sweep completes");

        assert_eq!(summary.ejected.len(), 1);
        assert_eq!(summary.ejected[0].identifier, "darkmux:gone");
        assert_eq!(summary.failed.len(), 1);
        assert_eq!(summary.failed[0].identifier, "darkmux:ghost");
        assert!(summary.failed[0].error.contains("still resident"));
    }

    #[test]
    fn a_dry_run_reports_what_would_come_out_without_rechecking_residency() {
        let rows = vec![loaded("darkmux:a"), loaded("user-model")];
        let rechecks = std::cell::Cell::new(0u32);
        let summary = eject_managed_inner(&rows, true, &|_| anyhow::bail!("a dry run never unloads"), &|| {
            rechecks.set(rechecks.get() + 1);
            Ok(rows.clone())
        })
        .unwrap();
        assert_eq!(rechecks.get(), 0, "a dry run must not recheck residency");
        let ids: Vec<&str> = summary.ejected.iter().map(|m| m.identifier.as_str()).collect();
        assert_eq!(ids, vec!["darkmux:a"]);
        assert!(summary.failed.is_empty(), "nothing was attempted, nothing failed: {:?}", summary.failed);
        assert_eq!(summary.user_loaded_count, 1);
    }

    /// `ps --json` lists `darkmux:a` until its unload is logged, and always `user-model`.
    fn fake_lms_with_two_residents(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let log = dir.join("unloads.log");
        let bin = dir.join("fake-lms");
        let user = r#"{"identifier":"user-model","modelKey":"user-model","contextLength":4096}"#;
        let ours = r#"{"identifier":"darkmux:a","modelKey":"a","contextLength":8192}"#;
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nLOG='{log}'\ncase \"$1\" in\n  ps)\n    if grep -qx 'darkmux:a' \"$LOG\" 2>/dev/null; then echo '[{user}]'; else echo '[{ours},{user}]'; fi ;;\n  unload) echo \"$2\" >> \"$LOG\" ;;\nesac\nexit 0\n",
                log = log.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (bin, log)
    }

    /// Why: #1274.
    #[test]
    #[serial_test::serial]
    fn eject_all_managed_unloads_only_the_darkmux_namespace() {
        let prev = std::env::var("DARKMUX_LMS_BIN").ok();
        let tmp = tempfile::tempdir().unwrap();
        let (bin, log) = fake_lms_with_two_residents(tmp.path());
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };

        let dry = eject_all_managed(true);
        let dry_unloads = std::fs::read_to_string(&log).unwrap_or_default();
        let real = eject_all_managed(false);
        let unloads = std::fs::read_to_string(&log).unwrap_or_default();

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        let expected = EjectSummary {
            ejected: vec![EjectedModel { identifier: "darkmux:a".into(), context: 8192 }],
            user_loaded_count: 1,
            failed: Vec::new(),
        };
        assert_eq!(dry.unwrap(), expected, "a dry run reports what would come out");
        assert_eq!(dry_unloads, "", "a dry run unloads nothing");
        assert_eq!(real.unwrap(), expected);
        assert_eq!(unloads, "darkmux:a\n", "only the darkmux: resident is unloaded; user state is never touched");
    }

    /// Why: #3450.
    struct Stand(std::process::Child);

    impl Drop for Stand {
        fn drop(&mut self) {
            let _ = darkmux_types::child_registry::kill_group(self.0.id(), darkmux_types::child_registry::SIGKILL);
            let _ = self.0.wait();
        }
    }

    fn stand_in() -> Stand {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        Stand(cmd.spawn().unwrap())
    }

    fn record(dirs: &crate::engine::server::Dirs, endpoint: &str, pid: u32, stamp: Option<u64>) -> darkmux_types::engine_record::EngineRecord {
        use darkmux_types::engine_record::{self, EngineRecord, ENGINE_RECORD_SCHEMA};
        let real = (0..50).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            darkmux_platform::current().process_start_stamp(pid)
        });
        let rec = EngineRecord {
            schema: ENGINE_RECORD_SCHEMA,
            endpoint: endpoint.into(),
            engine: "tensorfold".into(),
            model: format!("m/{endpoint}"),
            n_ctx: 8192,
            port: 1,
            pid,
            start_stamp: stamp.or(real).expect("a start stamp"),
            owner_pid: std::process::id(),
            argv: vec!["tf".into(), "--name".into(), format!("darkmux:m/{endpoint}")],
            log: dirs.log_for(endpoint),
            started_at_ms: 0,
            engine_version: "fake 1.2.4".into(),
            model_dir: None,
            model_files: None,
        };
        engine_record::write_in(&dirs.records, &rec).unwrap();
        rec
    }

    fn quick() -> crate::engine::server::Bounds {
        crate::engine::server::Bounds {
            start: std::time::Duration::from_secs(5),
            stop_grace: std::time::Duration::from_secs(2),
            poll: std::time::Duration::from_millis(50),
        }
    }

    fn dirs_in(tmp: &tempfile::TempDir) -> crate::engine::server::Dirs {
        crate::engine::server::Dirs { records: tmp.path().join("run"), logs: tmp.path().join("logs") }
    }

    /// Why: #3450.
    #[test]
    fn eject_stops_darkmuxs_idle_servers_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs_in(&tmp);
        let idle = stand_in();
        let busy = stand_in();
        let stranger = stand_in();
        record(&dirs, "idle", idle.0.id(), None);
        record(&dirs, "busy", busy.0.id(), None);
        record(&dirs, "reused", stranger.0.id(), Some(7));
        let held = |r: &darkmux_types::engine_record::EngineRecord| r.endpoint == "busy";

        let dry = eject_servers_in(&dirs, true, quick(), &held);
        assert_eq!(dry.stopped.iter().map(|s| s.endpoint.as_str()).collect::<Vec<_>>(), vec!["idle"]);
        assert_eq!(dry.held.iter().map(|s| s.endpoint.as_str()).collect::<Vec<_>>(), vec!["busy"]);
        let alive = |s: &Stand| darkmux_platform::current().process_start_stamp(s.0.id()).is_some() && !std::process::Command::new("ps").args(["-o", "stat=", "-p", &s.0.id().to_string()]).output().unwrap().stdout.starts_with(b"Z");
        assert!(alive(&idle), "a dry run stops nothing");

        let real = eject_servers_in(&dirs, false, quick(), &held);
        assert_eq!(real.stopped.iter().map(|s| (s.endpoint.as_str(), s.model.as_str())).collect::<Vec<_>>(), vec![("idle", "m/idle")]);
        assert_eq!(real.held.len(), 1);
        assert!(real.failed.is_empty(), "{:?}", real.failed);
        assert!(!alive(&idle), "darkmux's idle server is stopped");
        assert!(alive(&busy), "a server a running dispatch holds is kept");
        assert!(alive(&stranger), "a process its record no longer matches is never signaled");
        assert!(darkmux_types::engine_record::read_in(&dirs.records, "idle").unwrap().is_none(), "its record is gone");
    }

    /// Why: #3450.
    #[test]
    #[serial_test::serial]
    fn stopping_every_server_takes_held_ones_and_nothing_else() {
        let home = TempHome::new();
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs_in(&tmp);
        let (idle, busy, stranger) = (stand_in(), stand_in(), stand_in());
        record(&dirs, "idle", idle.0.id(), None);
        record(&dirs, "busy", busy.0.id(), None);
        record(&dirs, "reused", stranger.0.id(), Some(7));
        let dispatch = darkmux_types::residency_lease::LeaseGuard::acquire();
        dispatch.write(&["darkmux:m/busy".to_string()]).unwrap();
        assert!(home.own_lease().exists(), "the lease is written under this test's own home (#3674)");
        let summary = stop_all_servers_in(&dirs, quick());
        let mut stopped: Vec<&str> = summary.stopped.iter().map(|s| s.endpoint.as_str()).collect();
        stopped.sort();
        assert_eq!(stopped, vec!["busy", "idle"], "{summary:?}");
        assert!(summary.held.is_empty() && summary.failed.is_empty(), "{summary:?}");
        let alive = |s: &Stand| darkmux_platform::current().process_start_stamp(s.0.id()).is_some()
            && !std::process::Command::new("ps").args(["-o", "stat=", "-p", &s.0.id().to_string()]).output().unwrap().stdout.starts_with(b"Z");
        assert!(!alive(&busy), "the held server is stopped too");
        assert!(alive(&stranger), "a reused pid is never signaled");
    }

    /// Why: #3450.
    #[test]
    fn a_server_stopped_without_its_lock_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs_in(&tmp);
        let s = stand_in();
        record(&dirs, "tf", s.0.id(), None);
        let unlocked = |_: &darkmux_types::engine_record::EngineRecord| Ok(crate::engine::server::StopOutcome::StoppedWithoutLock);
        let summary = eject_servers_with(&dirs, false, &|_| false, &unlocked);
        assert_eq!(summary.stopped.iter().map(|e| (e.endpoint.as_str(), e.without_lock)).collect::<Vec<_>>(), vec![("tf", true)]);
    }

    /// Why: #3450.
    #[test]
    fn eject_reports_a_server_it_found_gone_as_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs_in(&tmp);
        let s = stand_in();
        record(&dirs, "tf", s.0.id(), None);
        let gone = |_: &darkmux_types::engine_record::EngineRecord| Ok(crate::engine::server::StopOutcome::NotRunning);
        let summary = eject_servers_with(&dirs, false, &|_| false, &gone);
        assert!(summary.stopped.is_empty(), "{summary:?}");
        assert_eq!(summary.skipped.iter().map(|e| e.endpoint.as_str()).collect::<Vec<_>>(), vec!["tf"]);
    }

    /// Why: #3450.
    #[test]
    #[serial_test::serial]
    fn a_server_another_dispatch_leases_is_held() {
        let home = TempHome::new();
        let tmp = tempfile::tempdir().unwrap();
        let rec = record(&dirs_in(&tmp), "tf", std::process::id(), None);
        let probe = darkmux_types::residency_lease::LeaseGuard::acquire();
        assert!(!dispatch_holds(&probe)(&rec), "nothing leases it yet");
        let dispatch = darkmux_types::residency_lease::LeaseGuard::acquire();
        dispatch.write(&["darkmux:m/tf".to_string()]).unwrap();
        assert!(home.own_lease().exists(), "the lease is written under this test's own home (#3674)");
        assert!(dispatch_holds(&probe)(&rec), "a running dispatch's lease holds it");
        drop(dispatch);
        assert!(!dispatch_holds(&probe)(&rec), "released with the dispatch");
    }
}
