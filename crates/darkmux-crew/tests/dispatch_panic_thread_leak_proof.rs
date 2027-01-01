//! (#2642) A panic mid-`dispatch()` leaves no tailer, sampler or watchdog thread, counted by
//! `active_detached_thread_count`. Fake `docker` and `lms`; `#[ignore]`d with the other dispatch-level proofs.

use serde_json::json;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use darkmux_crew::concurrent_dispatch::active_detached_thread_count;
use darkmux_crew::dispatch::{dispatch, CompactionDispatchArgs, DispatchOpts};

/// Restores an env var on drop; duplicated per test binary, since there is no shared `tests/common/`.
struct EnvVarGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: this whole test is `#[serial_test::serial]`; no other
        // test in this binary reads or writes these keys concurrently.
        unsafe { std::env::set_var(key, value) };
        EnvVarGuard { key, prev }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => unsafe { std::env::set_var(self.key, v) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

fn write_profiles_registry(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("profiles.json");
    let body = json!({
        "schema_version": "1.5",
        "default_profile": "mock",
        "profiles": {
            "mock": {
                "models": [
                    { "id": "mock-model", "n_ctx": 8192 }
                ]
            }
        }
    });
    fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).expect("writing temp profiles.json");
    path
}

/// A fake `docker` that exits 0 and a fake `lms` that answers `ps --json` with nothing.
fn install_fake_docker_and_lms(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let fake_docker = dir.join("docker");
    fs::write(&fake_docker, "#!/bin/sh\nexit 0\n").expect("writing fake docker");

    let fake_lms = dir.join("lms");
    fs::write(
        &fake_lms,
        "#!/bin/sh\n\
         if [ \"$1\" = \"ps\" ]; then\n\
         echo '[]'\n\
         exit 0\n\
         fi\n\
         exit 0\n",
    )
    .expect("writing fake lms");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [&fake_docker, &fake_lms] {
            let mut perms = fs::metadata(p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(p, perms).unwrap();
        }
    }

    (fake_docker, fake_lms)
}

/// Bounded, so a regression fails the test instead of hanging the suite.
fn wait_for_thread_count(baseline: usize, deadline: Duration) -> Result<(), usize> {
    let start = Instant::now();
    loop {
        let current = active_detached_thread_count();
        if current == baseline {
            return Ok(());
        }
        if start.elapsed() >= deadline {
            return Err(current);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "heavy dispatch()-level proof — drives the real dispatch_internal::dispatch() \
            control flow end to end (real subprocess spawn, three real OS threads); \
            grouped with mock_dispatch_proof.rs's Docker-gated tier per project convention \
            rather than the fast unit tier, even though PATH-shimmed docker/lms mean it \
            needs no live daemon"]
#[serial_test::serial] // mutates PATH, DARKMUX_LMS_BIN, DARKMUX_HOME, and the panic hook
fn dispatch_panic_mid_run_leaves_no_tailer_sampler_watchdog_thread() {
    let baseline = active_detached_thread_count();
    assert_eq!(
        baseline, 0,
        "test harness assumption: this process has spawned no darkmux-managed detached \
         thread yet — a non-zero baseline means an earlier test in this binary leaked one, \
         which this test cannot distinguish from the regression it exists to catch"
    );

    let tmp = tempfile::tempdir().expect("tempdir");
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();
    let flows_dir = tmp.path().join("flows");
    fs::create_dir_all(&flows_dir).unwrap();
    let fake_bin_dir = tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();

    let profiles_path = write_profiles_registry(tmp.path());
    let (_fake_docker, fake_lms) = install_fake_docker_and_lms(&fake_bin_dir);

    let real_path = std::env::var("PATH").unwrap_or_default();

    let _home_guard = EnvVarGuard::set("DARKMUX_HOME", &home_dir);
    let _flows_guard = EnvVarGuard::set("DARKMUX_FLOWS_DIR", &flows_dir);
    // The always-on telemetry sampler runs `lms ps --json` whatever the profile, so a fake `lms` is required.
    let _lms_guard = EnvVarGuard::set("DARKMUX_LMS_BIN", &fake_lms);
    let _path_guard = EnvVarGuard::set("PATH", format!("{}:{real_path}", fake_bin_dir.display()));
    // The panic-injection trigger named in `dispatch_internal.rs`.
    let _panic_guard = EnvVarGuard::set("DARKMUX_TEST_PANIC_AFTER_GUARD_SPAWN", "1");

    let opts = DispatchOpts {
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
        role_id: "analyst".to_string(),
        message: "#2642 thread-leak proof — never actually reaches a model.".to_string(),
        session: darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::standalone("test").unwrap(), "coder", format!("dispatch-panic-thread-leak-proof-{}", std::process::id())),
        // Far past this test's wait: the watchdog ends because the unwind abandons it, not on its own deadline.
        timeout_seconds: 3600,
        skip_preflight: true,
        json: true,
        workdir: None,
        phase_id: None,
        machine: None,
        wait: true,
        compaction: CompactionDispatchArgs::default(),
        profile_name: Some("mock".to_string()),
        config_path: Some(profiles_path.to_string_lossy().to_string()),
        force_container: false,
        max_completion_tokens: None,
        image: None,
        sandbox: None,
        // Skips the host-side compactor-residency block, so only the sampler calls `lms`; the URL is never dialed.
        model_base_url_override: Some("http://127.0.0.1:1/v1".to_string()),
        step_id: None,
        project_role_commit: None,
        system_prompt_override: None,
        lab_inputs: None,
    };

    // Silences the expected panic's backtrace.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dispatch(opts)));
    std::panic::set_hook(prev_hook);

    assert!(
        outcome.is_err(),
        "dispatch() must actually have panicked — if this is Ok/Err instead, the \
         DARKMUX_TEST_PANIC_AFTER_GUARD_SPAWN hook in dispatch_internal.rs did not fire, \
         and this test is not exercising the panic path it exists to prove at all"
    );

    match wait_for_thread_count(baseline, Duration::from_secs(20)) {
        Ok(()) => {}
        Err(still_alive) => panic!(
            "expected all detached threads spawned by the panicked dispatch() to have exited \
             within 20s of the panic; {still_alive} still alive (baseline was {baseline}) — a \
             tailer/sampler/watchdog thread leaked past its guard's Drop"
        ),
    }
}
