//! (#2774) Pins the one assignment that hands the container the staleness ceiling, not the raw `max_pause_ms`:
//! a literal `0` there ignores every pause. Not `#[ignore]`d, since a pin CI does not run pins nothing.

use serde_json::json;
use std::fs;
use std::path::Path;

use darkmux_crew::dispatch::{dispatch, CompactionDispatchArgs, DispatchOpts};

/// Restores an env var on drop; duplicated per test binary, since there is no shared `tests/common/`.
struct EnvVarGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: this test is `#[serial_test::serial]`; no other test in
        // this binary reads or writes these keys concurrently.
        unsafe { std::env::set_var(key, value) };
        EnvVarGuard { key, prev }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn write_profiles_registry(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("profiles.json");
    let body = json!({
        "schema_version": "1.5",
        "default_profile": "mock",
        "profiles": {
            "mock": { "models": [ { "id": "mock-model", "n_ctx": 8192 } ] }
        }
    });
    fs::write(&path, serde_json::to_string_pretty(&body).unwrap())
        .expect("writing temp profiles.json");
    path
}

/// Env vars the stable fakes read their per-call parameters from.
const RECORD_VAR: &str = "THERMAL_PROOF_DOCKER_RECORD";
const LMS_PS_VAR: &str = "THERMAL_PROOF_LMS_PS_JSON";

/// (#2923) Written once per build at a stable path and parameterized by env: macOS XProtect serializes the first
/// exec of each new executable, which turned a loaded run into a 15s inspect timeout (#2930).
fn stable_fake_bin() -> std::path::PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("thermal-proof-fake-bin");
    fs::create_dir_all(&dir).expect("creating the fake bin dir");
    let docker = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"${RECORD_VAR}\"\n\
         if [ \"$1\" = image ] && [ \"$2\" = inspect ]; then echo 'sha256:fake|{}'; fi\nexit 0\n",
        env!("CARGO_PKG_VERSION")
    );
    let lms = format!(
        "#!/bin/sh\nif [ \"$1\" = \"ps\" ]; then\nprintf '%s\\n' \"${LMS_PS_VAR}\"\nexit 0\nfi\nexit 0\n"
    );
    for (name, body) in [("docker", docker), ("lms", lms)] {
        write_executable_once(&dir.join(name), &body);
    }
    dir
}

/// Written only when absent or different, via a temp file and a rename, so no process execs a half-written fake.
/// The temp name is unique per call: test threads share a pid.
fn write_executable_once(path: &Path, body: &str) {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if fs::read_to_string(path).ok().as_deref() == Some(body) {
        return;
    }
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, body).expect("writing a fake");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::rename(&tmp, path).expect("publishing a fake");
}

#[test]
fn concurrent_first_writes_of_one_fake_all_succeed() {
    let dir = tempfile::TempDir::new().unwrap();
    let target = dir.path().join("fake");
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| {
                start.wait();
                write_executable_once(&target, "#!/bin/sh\nexit 0\n");
            }))
            .collect();
        for h in handles {
            h.join().expect("a concurrent first write panicked");
        }
    });
    assert_eq!(fs::read_to_string(&target).unwrap(), "#!/bin/sh\nexit 0\n");
}

/// Serial: it asserts on the fakes' mtime, which any other test here can change by writing them.
#[test]
#[serial_test::serial]
fn the_fakes_are_written_once_not_per_test() {
    let first = stable_fake_bin();
    let modified = |d: &Path| fs::metadata(d.join("docker")).unwrap().modified().unwrap();
    let before = modified(&first);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let second = stable_fake_bin();
    assert_eq!(first, second, "one stable location");
    assert_eq!(before, modified(&second), "an unchanged fake must not be rewritten");
}

fn captured_docker_argv(max_pause_ms: &str) -> String {
    captured_docker_argv_with(max_pause_ms, Some("http://127.0.0.1:1/v1"), None, "[]", None)
}

/// A resident set in `lms_ps_json` lets the host-side residency path, which runs without an override, find
/// the model loaded.
fn captured_docker_argv_with(
    max_pause_ms: &str,
    base_url_override: Option<&str>,
    lmstudio_url: Option<&str>,
    lms_ps_json: &str,
    remote_origin: Option<&str>,
) -> String {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home_dir = tmp.path().join("home");
    let flows_dir = tmp.path().join("flows");
    for d in [&home_dir, &flows_dir] {
        fs::create_dir_all(d).unwrap();
    }
    let record = tmp.path().join("docker-argv.txt");
    let profiles_path = write_profiles_registry(tmp.path());
    let fake_bin_dir = stable_fake_bin();
    let fake_lms = fake_bin_dir.join("lms");
    let _record = EnvVarGuard::set(RECORD_VAR, &record);
    let _lms_ps = EnvVarGuard::set(LMS_PS_VAR, lms_ps_json);

    let real_path = std::env::var("PATH").unwrap_or_default();

    let _home = EnvVarGuard::set("DARKMUX_HOME", &home_dir);
    let _flows = EnvVarGuard::set("DARKMUX_FLOWS_DIR", &flows_dir);
    let _lms = EnvVarGuard::set("DARKMUX_LMS_BIN", &fake_lms);
    let _path = EnvVarGuard::set("PATH", format!("{}:{real_path}", fake_bin_dir.display()));
    let _thermal = EnvVarGuard::set("DARKMUX_THERMAL_MAX_PAUSE_MS", max_pause_ms);
    let _lmstudio_url = lmstudio_url.map(|u| EnvVarGuard::set("DARKMUX_LMSTUDIO_URL", u));

    let opts = DispatchOpts {
        declared_runtimes: Default::default(),
        workdir_git_writable: false,
        finding_sites: None,
        // (#2914) Work never runs on the utility model.
        allow_utility_model: false,
        remote_origin: remote_origin.map(str::to_string),
        live_channel: true,
        brief_refs: Vec::new(),
        workspace_read_only: false,
        record_context: None,
        resume_from: None,
        host_out: None,
        max_turns_override: None,
        timeout_override_seconds: None,
        role_id: "analyst".to_string(),
        message: "#2774 pace-ceiling forwarding proof — never reaches a model.".to_string(),
        session: darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::standalone("test").unwrap(), "coder", format!(
            "thermal-pace-ceiling-forwarding-proof-{}-{max_pause_ms}",
            std::process::id()
        )),
        timeout_seconds: 60,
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
        model_base_url_override: base_url_override.map(str::to_string),
        step_id: None,
        system_prompt_override: None,
        lab_inputs: None,
    };

    // The dispatch fails, since the shim writes no result envelope; the argv under test is built before that.
    let _ = dispatch(opts);

    fs::read_to_string(&record).unwrap_or_default()
}

/// The `docker run` line, the only one carrying the env block; the kill guard's `docker kill` lands here too.
fn docker_run_line(recorded: &str) -> &str {
    recorded
        .lines()
        .find(|l| l.contains("DARKMUX_INACTIVITY_TIMEOUT_SECONDS="))
        .unwrap_or_else(|| {
            panic!(
                "no `docker run` invocation reached the PATH shim — this test proves nothing \
                 about the value forwarded. recorded:\n{recorded}"
            )
        })
}

#[test]
#[serial_test::serial] // mutates PATH, DARKMUX_HOME, DARKMUX_LMS_BIN and the thermal knob
fn an_unbounded_max_pause_forwards_the_default_staleness_ceiling_not_a_literal_zero() {
    let recorded = captured_docker_argv("0");
    let run_line = docker_run_line(&recorded);

    assert!(
        !run_line.contains("DARKMUX_MAX_PAUSE_MS=0 ")
            && !run_line.ends_with("DARKMUX_MAX_PAUSE_MS=0"),
        "forwarding a literal 0 tells the container to expire every pause instantly \
         (`now - written_at > 0`), so the runtime keeps working on a machine the host has \
         stopped: {run_line}"
    );
    let expected = format!(
        "DARKMUX_MAX_PAUSE_MS={}",
        darkmux_types::config_access::THERMAL_MAX_PAUSE_MS_DEFAULT
    );
    assert!(
        run_line.contains(&expected),
        "expected the staleness-ceiling reading ({expected}) in the container's env block: \
         {run_line}"
    );
}

#[test]
#[serial_test::serial]
fn a_finite_max_pause_forwards_the_operators_own_value() {
    let recorded = captured_docker_argv("120000");
    let run_line = docker_run_line(&recorded);
    assert!(
        run_line.contains("DARKMUX_MAX_PAUSE_MS=120000"),
        "a finite cap is both the episode cap AND the staleness ceiling — it must reach the \
         container verbatim: {run_line}"
    );
}

/// No override, so the host-side residency path runs: the fake `lms` reports the model already resident.
#[test]
#[serial_test::serial]
fn a_configured_lmstudio_url_reaches_the_container_translated_for_docker() {
    let resident = r#"[{"identifier":"darkmux:mock-model","modelKey":"mock-model","contextLength":8192,"status":"idle"}]"#;
    let recorded = captured_docker_argv_with("120000", None, Some("http://localhost:4321"), resident, None);
    // The runtime args follow the multi-line `--system` prompt, so assert against the whole record.
    let _ = docker_run_line(&recorded);
    assert!(
        recorded.contains("--base-url http://host.docker.internal:4321/v1"),
        "the configured lmstudio_url must reach the container as its --base-url: {recorded}"
    );
}

/// The shim's `image inspect` answers `sha256:fake` for a matching `darkmux-runtime:latest`.
#[test]
#[serial_test::serial] // mutates PATH, DARKMUX_HOME, DARKMUX_LMS_BIN and the thermal knob
fn the_container_runs_by_the_checked_image_id_not_by_tag() {
    let recorded = captured_docker_argv("1000");
    let run_line = docker_run_line(&recorded);
    assert!(run_line.contains(" -- sha256:fake "), "runs by id: {run_line}");
    assert!(
        !run_line.contains("darkmux-runtime:latest"),
        "a tag can be re-pointed after the check: {run_line}"
    );
}

#[test]
#[serial_test::serial]
fn a_remote_origin_dispatch_really_mounts_no_shared_cache() {
    let local = captured_docker_argv_with("1000", Some("http://127.0.0.1:1/v1"), None, "[]", None);
    assert!(docker_run_line(&local).contains(":/darkmux-cache"), "a local dispatch keeps its cache mount");
    let remote = captured_docker_argv_with("1000", Some("http://127.0.0.1:1/v1"), None, "[]", Some("laptop"));
    let line = docker_run_line(&remote);
    assert!(!line.contains("darkmux-cache"), "a remote-origin dispatch must not mount the shared cache: {line}");
}
