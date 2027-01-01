//! Standalone dispatch with the Exclusive reconcile and residency lease a wave gets. Why: #2628.
//! Never call it from inside `run_step_graph`: a single-placement reconcile there evicts wave siblings (#2628).

use crate::dispatch::{DispatchOpts, DispatchResult};
use crate::step_kinds::{FixedEstimator, SeatClaim};
use anyhow::{Context, Result};
use darkmux_gestalt::ModelHost;
use darkmux_types::residency_lease;

/// Use in place of `crate::dispatch::dispatch` for a standalone (non-`StepKind`, non-wave) caller. Why: #2628.
pub fn dispatch_reconciled(opts: DispatchOpts) -> Result<DispatchResult> {
    reconcile_then(opts, crate::dispatch::dispatch)
}

pub fn dispatch_reconciled_single_shot(opts: DispatchOpts) -> Result<DispatchResult> {
    reconcile_then(opts, crate::dispatch::dispatch_local_single_shot)
}

fn reconcile_then(
    opts: DispatchOpts,
    local_dispatch: impl FnOnce(DispatchOpts) -> Result<DispatchResult>,
) -> Result<DispatchResult> {
    let seat = format!("dispatch-reconciled:{}", opts.role_id);
    let claim = crate::step_kinds::resolve_local_seat(
        &opts.role_id,
        opts.profile_name.as_deref(),
        opts.config_path.as_deref(),
        &seat,
    );
    dispatch_reconciled_with(opts, claim, local_dispatch, &crate::concurrent_dispatch::lms_host_factory)
}

pub(crate) fn dispatch_reconciled_with(
    opts: DispatchOpts,
    claim: SeatClaim,
    local_dispatch: impl FnOnce(DispatchOpts) -> Result<DispatchResult>,
    host_factory: &(dyn Fn() -> Box<dyn ModelHost> + Sync),
) -> Result<DispatchResult> {
    // Bad enum config refuses before any reconcile can evict or load a model. Why: #2947.
    crate::user_files::preflight(darkmux_types::config_enum::Scope::Dispatch)?;
    match claim {
        SeatClaim::LocalModel(placement) => {
            // Drop withdraws only this guard's share of the lease, on return or unwind; passed explicitly because
            // a same-process sibling holds its own guard (#2651, #2663).
            let lease_guard = residency_lease::LeaseGuard::acquire();
            let est = FixedEstimator::default();
            let mut host = host_factory();
            let room = crate::lms_room::ServerRoom::for_host(host.as_ref());
            crate::concurrent_dispatch::ensure_wave_loaded(
                &[placement],
                &est,
                host.as_mut(),
                &lease_guard,
                crate::concurrent_dispatch::standing_utility_binding(opts.config_path.as_deref()).as_deref(),
                &room,
            )
            .with_context(
                || {
                    format!(
                        "darkmux: reconciling darkmux-owned residency before dispatching role `{}`",
                        opts.role_id
                    )
                },
            )?;
            local_dispatch(opts)
        }
        SeatClaim::UnmanagedEndpoint(_) => local_dispatch(opts),
        // `resolve_local_seat` never returns this; matched for exhaustiveness.
        SeatClaim::NoModel => local_dispatch(opts),
        // Fail-open: runs with no lease, so a concurrent reconcile could evict its model. Why: #2394.
        SeatClaim::LocalModelUnresolved { reason } => {
            eprintln!(
                "darkmux: dispatching role `{}` claims a LOCAL model seat but its placement \
                 could not be resolved ({reason}) — running it with NO reconcile and NO #1487 \
                 residency lease. A concurrent darkmux command's reconcile could evict its \
                 model mid-generation. (#2628)",
                opts.role_id
            );
            local_dispatch(opts)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_gestalt::mock::{HostOp, MockHost};
    use darkmux_gestalt::{ModelHost, Placement};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    /// Points `DARKMUX_HOME` at a tempdir; pair with `#[serial_test::serial]`.
    struct LeaseTestEnv {
        _tmp: TempDir,
        prev: Option<String>,
    }
    impl LeaseTestEnv {
        fn new() -> Self {
            let tmp = TempDir::new().expect("tempdir for DARKMUX_HOME");
            let prev = std::env::var("DARKMUX_HOME").ok();
            unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
            Self { _tmp: tmp, prev }
        }
    }
    impl Drop for LeaseTestEnv {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    fn test_opts(role: &str) -> DispatchOpts {
        DispatchOpts {
            declared_runtimes: Default::default(),
            model_endpoint_only: false,
            workdir_git_writable: false,
            finding_sites: None,
            // (#2914) Work never runs on the utility model.
            allow_utility_model: false,
            remote_origin: None,
            live_channel: true,
            brief_refs: Vec::new(),
            workspace_read_only: false,
            record_context: None,
            resume_from: None,
            host_out: None,
            max_turns_override: None,
            timeout_override_seconds: None,
            role_id: role.to_string(),
            message: "hi".to_string(),
            session: crate::test_session("n"),
            timeout_seconds: 3600,
            skip_preflight: false,
            json: true,
            workdir: None,
            phase_id: None,
            machine: None,
            wait: true,
            compaction: crate::dispatch::CompactionDispatchArgs::default(),
            profile_name: None,
            config_path: None,
            force_container: false,
            max_completion_tokens: None,
            image: None,
            sandbox: None,
            model_base_url_override: None,
            step_id: None,
            project_role_commit: None,
            system_prompt_override: None,
            lab_inputs: None,
        }
    }

    fn placement(model_key: &str, min_ctx: u32) -> Placement {
        Placement {
            model_key: model_key.to_string(),
            identifier: format!("darkmux:{model_key}"),
            min_ctx,
            seat: "dispatch-reconciled:test".to_string(),
        }
    }

    fn host_factory_over(host: Arc<Mutex<MockHost>>) -> Box<dyn Fn() -> Box<dyn ModelHost> + Sync> {
        Box::new(move || -> Box<dyn ModelHost> { Box::new(SharedMockHost(host.clone())) })
    }

    /// Shares one `MockHost` so the test reads `.ops` after the factory's box is consumed.
    struct SharedMockHost(Arc<Mutex<MockHost>>);
    impl ModelHost for SharedMockHost {
        fn list_resident(
            &mut self,
        ) -> std::result::Result<Vec<darkmux_gestalt::ResidentFact>, darkmux_gestalt::HostError> {
            self.0.lock().unwrap().list_resident()
        }
        fn list_catalog(
            &mut self,
        ) -> std::result::Result<Vec<darkmux_gestalt::CatalogFact>, darkmux_gestalt::HostError> {
            self.0.lock().unwrap().list_catalog()
        }
        fn load(
            &mut self,
            model_key: &str,
            identifier: &str,
            min_ctx: u32,
            deadline: darkmux_gestalt::Deadline,
        ) -> std::result::Result<darkmux_gestalt::LoadReport, darkmux_gestalt::HostError> {
            self.0.lock().unwrap().load(model_key, identifier, min_ctx, deadline)
        }
        fn unload(
            &mut self,
            target: &darkmux_gestalt::plan::OwnedTarget,
            deadline: darkmux_gestalt::Deadline,
        ) -> std::result::Result<(), darkmux_gestalt::HostError> {
            self.0.lock().unwrap().unload(target, deadline)
        }
    }

    #[serial_test::serial]
    #[test]
    fn a_bad_enum_value_refuses_before_any_residency_operation() {
        let _env = LeaseTestEnv::new();
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("m", 1_000)));
        let factory = host_factory_over(host.clone());
        let prev = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        unsafe { std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "seroius") };
        let dispatched = Arc::new(AtomicUsize::new(0));
        let d2 = dispatched.clone();
        let result = dispatch_reconciled_with(
            test_opts("coder"),
            SeatClaim::LocalModel(placement("m", 8_000)),
            move |_| {
                d2.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("the dispatch must never be reached")
            },
            factory.as_ref(),
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
        }
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("dispatch: refusing to start: bad config") && msg.contains("`seroius`"), "{msg}");
        assert_eq!(host.lock().unwrap().ops, Vec::<HostOp>::new(), "host touched before the refusal");
        assert_eq!(dispatched.load(Ordering::SeqCst), 0);
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_never_plans_a_doubles_load_against_this_machine() {
        let _env = LeaseTestEnv::new();
        let factory = || -> Box<dyn ModelHost> {
            let inner = MockHost::new().cataloged("m", 1u64 << 50);
            Box::new(crate::lms_room::tests::ArchHost::new(inner, crate::lms_room::tests::Format::Gguf))
        };
        let result = dispatch_reconciled_with(
            test_opts("coder"),
            SeatClaim::LocalModel(placement("m", 8_000)),
            |opts| {
                Ok(DispatchResult {
                    exit_code: 0,
                    stdout: format!("dispatched {}", opts.role_id),
                    stderr: String::new(),
                    session_id: crate::test_session("n"),
                    runtimes: Default::default(),
                    execution: None,
                    out_dir: None,
                    trajectory: None,
                    recorded: None,
                })
            },
            &factory,
        );
        assert!(result.is_ok(), "{:?}", result.err());
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_evicts_a_darkmux_owned_orphan_before_dispatching() {
        let _env = LeaseTestEnv::new();
        let host = Arc::new(Mutex::new(
            MockHost::new().resident("darkmux:orphan", "orphan", 32_000, Some(1_000)).cataloged("m", 1_000),
        ));
        let factory = host_factory_over(host.clone());
        let dispatched = Arc::new(AtomicUsize::new(0));
        let dispatched_clone = dispatched.clone();
        // Snapshot ops when `local_dispatch` runs: the end-state asserts cannot see a reordering (#2628).
        let host_for_snapshot = host.clone();
        let ops_at_dispatch_time = Arc::new(Mutex::new(Vec::new()));
        let ops_at_dispatch_time_clone = ops_at_dispatch_time.clone();

        let result = dispatch_reconciled_with(
            test_opts("coder"),
            SeatClaim::LocalModel(placement("m", 8_000)),
            move |opts| {
                *ops_at_dispatch_time_clone.lock().unwrap() = host_for_snapshot.lock().unwrap().ops.clone();
                dispatched_clone.fetch_add(1, Ordering::SeqCst);
                Ok(DispatchResult {
                    exit_code: 0,
                    stdout: format!("dispatched {}", opts.role_id),
                    stderr: String::new(),
                    session_id: crate::test_session("n"),
                    runtimes: Default::default(),
                    execution: None,
                    out_dir: None,
                    trajectory: None,
                    recorded: None,
                })
            },
            factory.as_ref(),
        )
        .expect("reconcile + dispatch succeeds");

        assert_eq!(result.exit_code, 0);
        assert_eq!(dispatched.load(Ordering::SeqCst), 1, "local_dispatch ran exactly once");

        assert_eq!(
            *ops_at_dispatch_time.lock().unwrap(),
            vec![
                HostOp::ListResident,
                // The load is priced off LM Studio's catalog (#3508), and the
                // residents re-read right before the unload (#3511).
                HostOp::ListCatalog,
                HostOp::ListResident,
                HostOp::Unload { identifier: "darkmux:orphan".to_string() },
                HostOp::Load { model_key: "m".to_string(), identifier: "darkmux:m".to_string(), min_ctx: 8_000 },
            ],
            "reconcile must complete BEFORE local_dispatch runs, not merely before this function returns"
        );

        let ops = host.lock().unwrap().ops.clone();
        assert_eq!(
            ops,
            vec![
                HostOp::ListResident,
                HostOp::ListCatalog,
                HostOp::ListResident,
                HostOp::Unload { identifier: "darkmux:orphan".to_string() },
                HostOp::Load { model_key: "m".to_string(), identifier: "darkmux:m".to_string(), min_ctx: 8_000 },
            ],
            "the stale orphan is evicted (Exclusive pass 1) before the wanted model loads: {ops:?}"
        );
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_holds_the_registrys_standing_utility_resident() {
        let _env = LeaseTestEnv::new();
        let dir = tempfile::TempDir::new().unwrap();
        let mut evictions = Vec::new();
        for (name, internal) in [
            ("with", r#","internal":{"utility":{"id":"util-4b","n_ctx":32000}}"#),
            ("without", ""),
        ] {
            let pf = dir.path().join(format!("{name}.json"));
            std::fs::write(&pf, format!(r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":4096}}]}}}}{internal}}}"#)).unwrap();
            let host = Arc::new(Mutex::new(
                MockHost::new().resident("darkmux:util-4b", "util-4b", 32_000, Some(1_000)).cataloged("m", 1_000),
            ));
            let factory = host_factory_over(host.clone());
            let mut opts = test_opts("coder");
            opts.config_path = Some(pf.to_string_lossy().to_string());
            dispatch_reconciled_with(
                opts,
                SeatClaim::LocalModel(placement("m", 8_000)),
                |_| {
                    Ok(DispatchResult {
                        exit_code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        session_id: crate::test_session("n"),
                        runtimes: Default::default(),
                        execution: None,
                        out_dir: None,
                        trajectory: None,
                        recorded: None,
                    })
                },
                factory.as_ref(),
            )
            .unwrap();
            let evicted = host
                .lock()
                .unwrap()
                .ops
                .iter()
                .any(|op| matches!(op, HostOp::Unload { identifier } if identifier == "darkmux:util-4b"));
            evictions.push((name, evicted));
        }
        assert_eq!(evictions, vec![("with", false), ("without", true)]);
    }

    /// `not-darkmux:m` is a near-miss: a `contains` widening of `is_darkmux_owned` would evict it.
    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_never_unloads_a_non_namespaced_user_owned_resident() {
        let _env = LeaseTestEnv::new();
        let host = Arc::new(Mutex::new(
            MockHost::new()
                // identifier == model_key: a hand-loaded, operator-owned resident.
                .resident("foreign-model", "foreign-model", 32_000, Some(1_000))
                .resident("not-darkmux:m", "not-darkmux:m", 32_000, Some(1_000))
                .cataloged("m", 1_000),
        ));
        let factory = host_factory_over(host.clone());

        let result = dispatch_reconciled_with(
            test_opts("coder"),
            SeatClaim::LocalModel(placement("m", 8_000)),
            |opts| {
                Ok(DispatchResult {
                    exit_code: 0,
                    stdout: format!("dispatched {}", opts.role_id),
                    stderr: String::new(),
                    session_id: crate::test_session("n"),
                    runtimes: Default::default(),
                    execution: None,
                    out_dir: None,
                    trajectory: None,
                    recorded: None,
                })
            },
            factory.as_ref(),
        )
        .expect("reconcile + dispatch succeeds");
        assert_eq!(result.exit_code, 0);

        let locked = host.lock().unwrap();
        assert!(
            !locked.ops.iter().any(|op| matches!(op, HostOp::Unload { .. })),
            "neither non-namespaced resident (foreign-model, not-darkmux:m) may ever be unloaded: {:?}",
            locked.ops
        );
        assert!(
            locked.residents.iter().any(|r| r.identifier == "foreign-model"),
            "the foreign resident must still be present afterward: {:?}",
            locked.residents
        );
        assert!(
            locked.residents.iter().any(|r| r.identifier == "not-darkmux:m"),
            "the near-miss resident must still be present afterward: {:?}",
            locked.residents
        );
        assert!(
            locked.ops.iter().any(|op| matches!(
                op,
                HostOp::Load { identifier, .. } if identifier == "darkmux:m"
            )),
            "darkmux still loads its OWN namespaced copy alongside the untouched foreign ones: {:?}",
            locked.ops
        );
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_skips_reconcile_for_a_remote_endpoint_seat() {
        let host = Arc::new(Mutex::new(MockHost::new()));
        let factory = host_factory_over(host.clone());

        let result = dispatch_reconciled_with(
            test_opts("radio-router"),
            SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None)),
            |_opts| {
                Ok(DispatchResult {
                    exit_code: 0,
                    stdout: "remote ok".to_string(),
                    stderr: String::new(),
                    session_id: crate::test_session("n"),
                    runtimes: Default::default(),
                    execution: None,
                    out_dir: None,
                    trajectory: None,
                    recorded: None,
                })
            },
            factory.as_ref(),
        )
        .expect("remote seat dispatches without any host interaction");

        assert_eq!(result.stdout, "remote ok");
        assert!(host.lock().unwrap().ops.is_empty(), "a remote seat must never touch the local host");
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_falls_through_unprotected_when_the_seat_is_unresolved() {
        let host = Arc::new(Mutex::new(MockHost::new()));
        let factory = host_factory_over(host.clone());

        let result = dispatch_reconciled_with(
            test_opts("ghost-role"),
            SeatClaim::LocalModelUnresolved { reason: "role `ghost-role` not found".to_string() },
            |_opts| {
                Ok(DispatchResult {
                    exit_code: 0,
                    stdout: "ran anyway".to_string(),
                    stderr: String::new(),
                    session_id: crate::test_session("n"),
                    runtimes: Default::default(),
                    execution: None,
                    out_dir: None,
                    trajectory: None,
                    recorded: None,
                })
            },
            factory.as_ref(),
        )
        .expect("an unresolved seat still dispatches (fail-open, unchanged pre-#2628 behavior)");

        assert_eq!(result.stdout, "ran anyway");
        assert!(host.lock().unwrap().ops.is_empty(), "no placement to reconcile means no host interaction");
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_production_entry_point_resolves_and_falls_through_for_an_unknown_role() {
        let _env = LeaseTestEnv::new();
        let opts = test_opts("this-role-does-not-exist-2628");
        let result = dispatch_reconciled(opts);
        let err = result.expect_err("an unknown role fails at the raw dispatch primitive, not before it");
        let msg = format!("{err:#}");
        // With Docker the primitive names the role; without it (every `macos-latest` runner) its preflight
        // names Docker. Either error came from `crate::dispatch::dispatch`.
        let named_the_role = msg.contains("this-role-does-not-exist-2628");
        let named_the_runtime_precondition = msg.contains("requires Docker");
        assert!(
            named_the_role || named_the_runtime_precondition,
            "the failure must come from the raw dispatch primitive (role lookup \
             or its Docker preflight), not from the reconcile layer: {msg}"
        );
    }

    /// Mirrors `residency_lease::residency_dir()`'s private `<DARKMUX_HOME>/residency/<pid>.lease` path.
    fn lease_file_path(env: &LeaseTestEnv, pid: u32) -> std::path::PathBuf {
        env._tmp.path().join("residency").join(format!("{pid}.lease"))
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_holds_and_releases_the_lease_on_normal_return() {
        let env = LeaseTestEnv::new();
        let pid = std::process::id();
        let path = lease_file_path(&env, pid);
        assert!(!path.exists(), "no lease file before the call: {path:?}");

        let host = Arc::new(Mutex::new(MockHost::new().cataloged("m", 1_000)));
        let factory = host_factory_over(host.clone());
        let path_for_closure = path.clone();

        let result = dispatch_reconciled_with(
            test_opts("coder"),
            SeatClaim::LocalModel(placement("m", 8_000)),
            move |opts| {
                assert!(path_for_closure.exists(), "lease file must exist while the guard is held: {path_for_closure:?}");
                Ok(DispatchResult {
                    exit_code: 0,
                    stdout: format!("dispatched {}", opts.role_id),
                    stderr: String::new(),
                    session_id: crate::test_session("n"),
                    runtimes: Default::default(),
                    execution: None,
                    out_dir: None,
                    trajectory: None,
                    recorded: None,
                })
            },
            factory.as_ref(),
        )
        .expect("reconcile + dispatch succeeds");
        assert_eq!(result.exit_code, 0);

        assert!(!path.exists(), "lease file must be gone after a normal return: {path:?}");
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_releases_the_lease_on_a_panicking_dispatch() {
        let env = LeaseTestEnv::new();
        let pid = std::process::id();
        let path = lease_file_path(&env, pid);
        assert!(!path.exists(), "no lease file before the call: {path:?}");

        let host = Arc::new(Mutex::new(MockHost::new().cataloged("m", 1_000)));
        let factory = host_factory_over(host.clone());

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dispatch_reconciled_with(
                test_opts("coder"),
                SeatClaim::LocalModel(placement("m", 8_000)),
                |_opts| panic!("W18A-CONSIDER-4: simulated dispatch panic"),
                factory.as_ref(),
            )
        }));
        assert!(outcome.is_err(), "the injected local_dispatch panic must propagate, not be swallowed");

        assert!(!path.exists(), "lease file must be released even when local_dispatch panics: {path:?}");
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_reconciled_never_evicts_a_live_same_process_sibling_lease() {
        let _env = LeaseTestEnv::new();

        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:sibling".to_string()]).expect("sibling writes its lease");

        let host = Arc::new(Mutex::new(
            MockHost::new().resident("darkmux:sibling", "sibling", 32_000, Some(1_000)).cataloged("m", 1_000),
        ));
        let factory = host_factory_over(host.clone());

        let result = dispatch_reconciled_with(
            test_opts("coder"),
            SeatClaim::LocalModel(placement("m", 8_000)),
            |opts| {
                Ok(DispatchResult {
                    exit_code: 0,
                    stdout: format!("dispatched {}", opts.role_id),
                    stderr: String::new(),
                    session_id: crate::test_session("n"),
                    runtimes: Default::default(),
                    execution: None,
                    out_dir: None,
                    trajectory: None,
                    recorded: None,
                })
            },
            factory.as_ref(),
        )
        .expect("reconcile + dispatch succeeds");
        assert_eq!(result.exit_code, 0);

        let ops = host.lock().unwrap().ops.clone();
        assert!(
            !ops.iter().any(|op| matches!(op, HostOp::Unload { identifier } if identifier == "darkmux:sibling")),
            "a live SAME-PROCESS sibling's model must never be evicted by a DIFFERENT \
             dispatch_reconciled call's own reconcile: {ops:?}"
        );
        assert!(
            ops.iter().any(|op| matches!(op, HostOp::Load { identifier, .. } if identifier == "darkmux:m")),
            "this dispatch's own wanted model still loads: {ops:?}"
        );

        drop(sibling_guard);
    }
}
