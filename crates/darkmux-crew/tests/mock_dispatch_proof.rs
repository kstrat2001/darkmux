//! A real container dispatch against a separate mock-model process: a real `docker run`, real HTTP and real
//! flow records, no model. Needs Docker and `darkmux-runtime:latest`; `#[ignore]`d.

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use darkmux_crew::dispatch::{dispatch, CompactionDispatchArgs, DispatchOpts};

/// Restores an env var on drop, even after a panic; duplicated per test binary, with no shared `tests/common/`.
struct EnvVarGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &Path) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: `set_var`/`remove_var` are unsafe because of the
        // possibility of a concurrent `getenv` from another thread in
        // this process. `#[serial_test::serial]` on every caller of this
        // guard only bounds concurrency BETWEEN TESTS in this binary —
        // it says nothing about threads a single test's own call to
        // `dispatch()` spawns. The actual guarantee: this guard sets the
        // var BEFORE `dispatch()` is called and restores it only AFTER
        // `dispatch()` returns, and `dispatch_internal::dispatch` joins
        // its watchdog/sampler/tailer threads on every ORDINARY
        // (non-panicking) exit path before returning (see
        // `dispatch_internal.rs`) — so by construction no thread
        // `dispatch()` spawned is still alive, and therefore no thread
        // still reading env, at either mutation point.
        //
        // (#2234 follow-up review; wording corrected #2641 follow-up
        // review, CONSIDER 3) NOT true of a panicking `dispatch()` call:
        // `StopFlagGuard`'s Drop on unwind only SIGNALS each background
        // thread to stop (an atomic store) — it does not synchronously
        // `.join()` any of them, so a thread can remain alive for up to
        // its own poll interval, and longer if a tick is blocked in
        // `lms list_loaded` (the sampler's own doc, `dispatch_internal.rs`,
        // documents that call as able to stall up to ~30s — roughly 60x
        // `SAMPLER_POLL_INTERVAL`'s 500ms, which bounds only the SLEEP
        // between ticks, not a tick already in flight). This file's
        // tests all call `dispatch()` and let it return normally (`Ok`
        // or `Err`, never letting a panic propagate out of it), so the
        // guarantee above holds for what these tests actually do — but it
        // is a property of THIS file's call sequence, not an unconditional
        // property of `dispatch()` itself, and would need re-stating if a
        // future test here ever drove `dispatch()` into its panic path
        // (e.g. via `mock_dispatch_proof`-style injected-panic testing of
        // #2234's own guards). Also not something `serial_test` itself
        // proves.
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

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/darkmux-crew has a repo root two levels up")
        .to_path_buf()
}

/// The mock model needs an explicit `--port`: httpmock's standalone entry point reports no assigned one.
fn free_port() -> u16 {
    // A fixture port (reserved, below every ephemeral range), not a dropped
    // `bind(0)`, which the next `bind(0)` anywhere can be given.
    darkmux_types::test_ports::fixture_port()
}

/// Debug build, rebuilt each run; `cargo build` is a no-op when nothing changed.
fn build_mock_model_binary() -> PathBuf {
    let manifest = repo_root().join("tools/darkmux-mock-model/Cargo.toml");
    let status = Command::new("cargo")
        .args(["build", "--quiet", "--manifest-path"])
        .arg(&manifest)
        .status()
        .expect("spawning `cargo build` for darkmux-mock-model");
    assert!(status.success(), "darkmux-mock-model failed to build — see cargo output above");

    let bin = repo_root().join("tools/darkmux-mock-model/target/debug/darkmux-mock-model");
    assert!(bin.is_file(), "expected mock-model binary at {}", bin.display());
    bin
}

fn spawn_mock_model(bin: &Path, port: u16, script: Option<&Path>) -> Child {
    let mut cmd = Command::new(bin);
    cmd.args(["--port", &port.to_string()]);
    if let Some(script) = script {
        cmd.args(["--script"]).arg(script);
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning darkmux-mock-model as a real child process");

    // A bounded wait for the listening line, not a fixed sleep.
    let stdout = child.stdout.take().expect("mock-model stdout piped");
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let ready = line.starts_with("MOCK-MODEL-READY");
            let _ = tx.send(line);
            if ready {
                break;
            }
        }
    });

    let mut saw_ready = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                eprintln!("[mock-model stdout] {line}");
                if line.starts_with("MOCK-MODEL-READY") {
                    saw_ready = true;
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(
        saw_ready,
        "darkmux-mock-model never printed MOCK-MODEL-READY within 10s — it did not come up"
    );
    child
}

/// One local model with no `endpoint` block, resolved by name with no `lms` involvement.
fn write_mock_profiles_registry(dir: &Path) -> PathBuf {
    let path = dir.join("profiles.json");
    let body = serde_json::json!({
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
    std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap())
        .expect("writing temp profiles.json");
    path
}

/// `message` stays distinct per test so trigger-based scripts can key off it.
fn run_mock_dispatch(
    bin: &Path,
    script: Option<&Path>,
    message: &str,
) -> (darkmux_crew::dispatch::DispatchResult, tempfile::TempDir, String) {
    let port = free_port();
    let mut mock = spawn_mock_model(bin, port, script);

    let flows_dir = tempfile::tempdir().expect("tempdir for flow records");
    let registry_dir = tempfile::tempdir().expect("tempdir for profiles registry");
    let profiles_path = write_mock_profiles_registry(registry_dir.path());

    // Serial: `--ignored` runs this file's tests in parallel, and a shared DARKMUX_FLOWS_DIR sent records to the
    // other test's dir in 5 of 6 runs (#2486).
    let flows_dir_guard = EnvVarGuard::set("DARKMUX_FLOWS_DIR", flows_dir.path());

    let session = darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::standalone("test").unwrap(), "coder", format!("mock-model-proof-{}-{}", std::process::id(), port));
    let session_id = session.wire();
    let opts = DispatchOpts {
        declared_runtimes: Default::default(),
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
        timeout_override_seconds: None, // (#2480)
        role_id: "analyst".to_string(),
        message: message.to_string(),
        session: session.clone(),
        timeout_seconds: 120,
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
        model_base_url_override: Some(format!("http://host.docker.internal:{port}/v1")),
        step_id: None, // (#1483) set on the graph-step path only
        system_prompt_override: None,
        lab_inputs: None,
    };

    let result = dispatch(opts);

    drop(flows_dir_guard);

    // Kill the mock regardless of outcome, so a failed assertion never leaks the child.
    let _ = mock.kill();
    let _ = mock.wait();

    let result = result.expect("dispatch() must return Ok — the container path ran to completion");
    eprintln!("--- dispatch stdout ---\n{}", result.stdout);
    eprintln!("--- dispatch stderr (tail) ---\n{}", tail(&result.stderr, 4000));
    (result, flows_dir, session_id)
}

#[test]
#[ignore = "requires Docker + a local darkmux-runtime:latest image"]
#[serial_test::serial] // env-scoped DARKMUX_FLOWS_DIR, like its neighbor below (#2486)
fn real_container_dispatch_round_trips_through_a_standalone_mock_model_process() {
    let bin = build_mock_model_binary();
    let (result, flows_dir, session_id) = run_mock_dispatch(
        &bin,
        None,
        "Say something short. This is the darkmux mock-model harness proof — \
         there is no real model on the other end of this dispatch.",
    );

    assert_eq!(result.exit_code, 0, "the runtime container must exit 0 on a clean stop");

    // `final_assistant` carries the mock's scripted content: proof the reply came over the network.
    let envelope: Value =
        serde_json::from_str(&result.stdout).expect("stdout is the runtime's JSON envelope");
    assert_eq!(
        envelope.get("result").and_then(Value::as_str),
        Some("stop"),
        "envelope: {envelope}"
    );
    let final_assistant = envelope
        .get("final_assistant")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        final_assistant.contains("mock dispatch complete"),
        "final_assistant must be the mock server's scripted content, not a fallback \
         string, got: {final_assistant:?}"
    );
    let changes = envelope.get("workspace_changes").expect("a container dispatch describes its workspace");
    assert_eq!(changes.get("files_changed").and_then(Value::as_u64), Some(0), "envelope: {envelope}");
    assert_eq!(changes.get("method").and_then(Value::as_str), Some("snapshot"), "a fresh tempdir is not a repository");

    let (saw_start, saw_complete) = scan_flow_records_for_session(flows_dir.path(), &session_id);
    assert!(saw_start, "no dispatch.start flow record found for session {session_id}");
    assert!(
        saw_complete,
        "no terminal dispatch.complete/dispatch.error flow record found for session {session_id}"
    );
}

#[test]
#[ignore = "requires Docker + a local darkmux-runtime:latest image"]
#[serial_test::serial] // env-scoped DARKMUX_FLOWS_DIR, like its neighbor above (#2486)
fn real_container_dispatch_executes_a_scripted_multi_turn_tool_call_sequence() {
    let bin = build_mock_model_binary();

    let script_dir = tempfile::tempdir().expect("tempdir for the script file");
    let script_path = script_dir.path().join("read-then-stop.json");
    let script = serde_json::json!([
        {
            // Fires once the runtime has appended the tool's result as a
            // `role: "tool"` message — i.e. turn 2 onward.
            "trigger": "\"role\":\"tool\"",
            "response": {
                "id": "turn2", "object": "chat.completion", "created": 0, "model": "mock-model",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "all done after reading the file", "tool_calls": null },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 },
            },
        },
        {
            // No trigger ⇒ matches turn 1 (no tool-role message yet).
            "response": {
                "id": "turn1", "object": "chat.completion", "created": 0, "model": "mock-model",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": "{\"path\":\"nope.txt\",\"offset\":1,\"limit\":0}",
                            },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 },
            },
        },
    ]);
    std::fs::write(&script_path, serde_json::to_string_pretty(&script).unwrap())
        .expect("writing the scripted-turn JSON file");

    let (result, _flows_dir, _session_id) = run_mock_dispatch(
        &bin,
        Some(&script_path),
        "Read a file, then tell me you're done. This is the darkmux mock-model \
         harness's scripted multi-turn proof.",
    );

    assert_eq!(result.exit_code, 0, "the runtime container must exit 0 on a clean stop");

    let envelope: Value =
        serde_json::from_str(&result.stdout).expect("stdout is the runtime's JSON envelope");
    assert_eq!(envelope.get("result").and_then(Value::as_str), Some("stop"), "envelope: {envelope}");
    assert_eq!(
        envelope.get("metrics").and_then(|m| m.get("turns")).and_then(Value::as_u64),
        Some(2),
        "the script's two turns must have driven exactly two loop iterations — proves the \
         tool-call turn genuinely round-tripped before the trigger-matched stop turn fired, \
         not that the loop got lucky and matched the fallback stop response first"
    );
    assert_eq!(
        result.trajectory.as_ref().map(|fold| fold.turns()),
        Some(2),
        "the result carries the tailer's fold, the same reading the envelope's turns came from"
    );
    let final_assistant = envelope
        .get("final_assistant")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        final_assistant.contains("all done after reading the file"),
        "final_assistant must be turn 2's scripted content, got: {final_assistant:?}"
    );
}

/// The mock's first turn runs `sleep 300`, so the budget pacer holds the run where the abandon reaches it.
#[test]
#[ignore = "requires Docker + a local darkmux-runtime:latest image"]
#[serial_test::serial]
fn real_container_dispatch_ends_alone_on_a_phase_stop_and_refuses_a_live_resume() {
    let bin = build_mock_model_binary();
    let script_dir = tempfile::tempdir().unwrap();
    let script_path = script_dir.path().join("read-then-stop.json");
    let turn = |id: &str, message: Value, finish: &str| {
        serde_json::json!({"id": id, "object": "chat.completion", "created": 0, "model": "mock-model",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10}})
    };
    let script = serde_json::json!([
        {"trigger": "\"role\":\"tool\"", "response": turn("t2", serde_json::json!({"role": "assistant", "content": "done", "tool_calls": null}), "stop")},
        {"response": turn("t1", serde_json::json!({"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
            "function": {"name": "bash", "arguments": "{\"command\":\"sleep 300\"}"}}]}), "tool_calls")},
    ]);
    std::fs::write(&script_path, script.to_string()).unwrap();

    let port = free_port();
    let mut mock = spawn_mock_model(&bin, port, Some(&script_path));
    let home = tempfile::tempdir().unwrap();
    let flows_dir = tempfile::tempdir().unwrap();
    let out_root = tempfile::tempdir().unwrap();
    let registry_dir = tempfile::tempdir().unwrap();
    let profiles = registry_dir.path().join("profiles.json");
    std::fs::write(
        &profiles,
        serde_json::json!({
            "schema_version": "1.5",
            "default_profile": "mock",
            "profiles": {"mock": {"models": [{"id": "mock-model", "n_ctx": 8192, "endpoint": "lms"}]}},
            "endpoints": {"lms": {"managed": "lmstudio", "limits": {"policy": "wait", "window": {"period": "1d", "tokens": 1}}}},
        })
        .to_string(),
    )
    .unwrap();
    let _home_guard = EnvVarGuard::set("DARKMUX_HOME", home.path());
    let _flows_guard = EnvVarGuard::set("DARKMUX_FLOWS_DIR", flows_dir.path());

    let write_status = |path: PathBuf, status: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!(r#"{{"status":"{status}"}}"#)).unwrap();
    };
    write_status(darkmux_crew::lifecycle::mission_path("m-live-stop"), "active");
    write_status(darkmux_crew::lifecycle::phase_path("m-live-stop", "p1"), "running");

    let out_dir = out_root.path().join("darkmux-out-live-stop");
    let session = darkmux_types::session_id::SessionId::adhoc(
        darkmux_types::session_id::RunId::mission("m-live-stop").unwrap(),
        "coder",
        format!("live-stop-{}", std::process::id()),
    );
    let session_id = session.wire();
    let opts = |session: darkmux_types::session_id::SessionId, resume: Option<PathBuf>, host_out: Option<PathBuf>| DispatchOpts {
        declared_runtimes: Default::default(),
        workdir_git_writable: false,
        finding_sites: None,
        allow_utility_model: false,
        remote_origin: None,
        live_channel: true,
        brief_refs: Vec::new(),
        workspace_read_only: false,
        record_context: None,
        resume_from: resume,
        host_out,
        max_turns_override: None,
        timeout_override_seconds: None,
        role_id: "coder".to_string(),
        message: "Read a file, then say you are done. Lifecycle proof.".to_string(),
        session,
        timeout_seconds: 120,
        skip_preflight: true,
        json: true,
        workdir: None,
        phase_id: Some("p1".to_string()),
        machine: None,
        wait: true,
        compaction: CompactionDispatchArgs::default(),
        profile_name: Some("mock".to_string()),
        config_path: Some(profiles.to_string_lossy().to_string()),
        force_container: false,
        max_completion_tokens: None,
        image: None,
        sandbox: None,
        model_base_url_override: Some(format!("http://host.docker.internal:{port}/v1")),
        step_id: None,
        system_prompt_override: None,
        lab_inputs: None,
    };

    let running = opts(session.clone(), None, Some(out_dir.clone()));
    let handle = std::thread::spawn(move || dispatch(running));

    // Wait (bounded) for the budget pacer to hold the run after turn 1.
    let held = wait_for(Duration::from_secs(120), || {
        flow_actions(flows_dir.path(), &session_id).iter().any(|a| a == "dispatch.rest")
    });
    let live_containers = docker_names("darkmux-dispatch-");
    // The origin record names the container docker is actually running, which
    // is what a resume after a SIGKILL of darkmux asks docker about.
    let origin_record: Value = serde_json::from_str(
        &std::fs::read_to_string(darkmux_types::paths::resume_origin_record_path(&out_dir).unwrap()).unwrap(),
    )
    .unwrap();
    let recorded_container = origin_record.get("container").and_then(Value::as_str).unwrap_or_default().to_string();
    let resume_err = dispatch(opts(
        darkmux_types::session_id::SessionId::adhoc(
            darkmux_types::session_id::RunId::mission("m-live-stop").unwrap(),
            "coder",
            "live-stop-resume",
        ),
        Some(out_dir.clone()),
        None,
    ))
    .map(|_| ())
    .unwrap_err();
    let lock_held_during = darkmux_types::flock::try_lock_exclusive(&darkmux_types::paths::execution_lock_path(&out_dir).unwrap())
        .unwrap()
        .is_none();

    write_status(darkmux_crew::lifecycle::phase_path("m-live-stop", "p1"), "abandoned");
    let ended = wait_for(Duration::from_secs(60), || handle.is_finished());
    let _ = mock.kill();
    let _ = mock.wait();
    assert!(held, "the pacer never held the run; flow actions: {:?}", flow_actions(flows_dir.path(), &session_id));
    assert!(ended, "the dispatch did not end after its phase was abandoned");
    let stop_err = format!("{:#}", handle.join().unwrap().map(|_| ()).unwrap_err());

    assert!(!live_containers.is_empty(), "a real container was running when the stop landed");
    assert!(
        live_containers.contains(&recorded_container),
        "the origin record's `container` ({recorded_container:?}) must be the running docker container, not one of {live_containers:?}"
    );
    assert!(format!("{resume_err:#}").contains("still running"), "{resume_err:#}");
    assert!(lock_held_during, "the running dispatch held its execution lock");
    assert!(stop_err.contains("was stopped") && stop_err.contains("phase `p1`"), "{stop_err}");
    assert!(
        live_containers.iter().all(|n| !docker_names("darkmux-dispatch-").contains(n)),
        "the container was killed, not left running"
    );
    assert!(flow_actions(flows_dir.path(), &session_id).iter().any(|a| a == "dispatch.error"), "terminal bookend emitted");
    assert!(!darkmux_types::interrupt::is_set(), "a phase stop must not raise the process-wide interrupt");
    assert!(
        darkmux_types::flock::try_lock_exclusive(&darkmux_types::paths::execution_lock_path(&out_dir).unwrap())
            .unwrap()
            .is_some(),
        "the lock is released once the dispatch ended"
    );
}

fn wait_for(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + limit;
    while std::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    cond()
}

fn flow_actions(flows_dir: &Path, session_id: &str) -> Vec<String> {
    let mut actions = Vec::new();
    let Ok(entries) = std::fs::read_dir(flows_dir) else { return actions };
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            if v.get("session_id").and_then(Value::as_str) == Some(session_id) {
                if let Some(a) = v.get("action").and_then(Value::as_str) {
                    actions.push(a.to_string());
                }
            }
        }
    }
    actions
}

fn docker_names(prefix: &str) -> Vec<String> {
    let out = Command::new("docker").args(["ps", "--format", "{{.Names}}"]).output().expect("docker ps");
    String::from_utf8_lossy(&out.stdout).lines().filter(|n| n.starts_with(prefix)).map(str::to_string).collect()
}

fn tail(s: &str, max: usize) -> &str {
    let n = s.len();
    if n <= max {
        s
    } else {
        &s[n - max..]
    }
}

fn scan_flow_records_for_session(flows_dir: &Path, session_id: &str) -> (bool, bool) {
    let mut saw_start = false;
    let mut saw_complete = false;
    let Ok(entries) = std::fs::read_dir(flows_dir) else {
        return (false, false);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        for line in content.lines() {
            let Ok(record) = serde_json::from_str::<Value>(line) else { continue };
            if record.get("session_id").and_then(Value::as_str) != Some(session_id) {
                continue;
            }
            match record.get("action").and_then(Value::as_str) {
                Some("dispatch.start") => saw_start = true,
                Some("dispatch.complete") | Some("dispatch.error") => saw_complete = true,
                _ => {}
            }
        }
    }
    (saw_start, saw_complete)
}

// #2596: the inactivity-budget hop, read off a real `docker run` argv through a capturing wrapper.
// The runtime's own parse of the forwarded value stays unpinned (#2621).

/// Resolved before the wrapper is prepended to `PATH`, where a lookup would find the wrapper itself.
fn real_docker_path() -> PathBuf {
    let output = Command::new("sh")
        .arg("-c")
        .arg("command -v docker")
        .output()
        .expect("locating the real docker binary via `command -v docker`");
    assert!(
        output.status.success(),
        "`command -v docker` failed — is Docker installed on PATH?"
    );
    let path = String::from_utf8(output.stdout)
        .expect("docker path is valid UTF-8")
        .trim()
        .to_string();
    assert!(!path.is_empty(), "`command -v docker` returned nothing");
    PathBuf::from(path)
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// A transparent tee, not a mock: it records the argv, then `exec`s the real docker with it.
fn write_docker_argv_capture_wrapper(dir: &Path, real_docker: &Path, capture_file: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let wrapper_path = dir.join("docker");
    let script = format!(
        "#!/bin/sh\n\
         {{\n\
         for a in \"$@\"; do printf '%s\\n' \"$a\"; done\n\
         printf -- '---END---\\n'\n\
         }} >> {capture}\n\
         exec {real} \"$@\"\n",
        capture = shell_quote(capture_file),
        real = shell_quote(real_docker),
    );
    std::fs::write(&wrapper_path, script).expect("writing the docker argv-capture wrapper");
    let mut perms = std::fs::metadata(&wrapper_path)
        .expect("stat the wrapper we just wrote")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&wrapper_path, perms).expect("chmod +x the docker argv-capture wrapper");
}

struct PathPrependGuard {
    prev: Option<String>,
}

impl PathPrependGuard {
    fn new(dir: &Path) -> Self {
        let prev = std::env::var("PATH").ok();
        let joined = match &prev {
            Some(existing) => format!("{}:{}", dir.display(), existing),
            None => dir.display().to_string(),
        };
        // SAFETY: matches `EnvVarGuard`'s own safety note above — the
        // guarantee is the call sequence (mutate before `dispatch()`,
        // restore only after it returns, and `dispatch()` joins every
        // thread it spawned on every exit path before returning), not
        // `serial_test` alone. `serial_test` only bounds concurrency
        // BETWEEN tests in this binary.
        unsafe { std::env::set_var("PATH", &joined) };
        PathPrependGuard { prev }
    }
}

impl Drop for PathPrependGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => unsafe { std::env::set_var("PATH", v) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }
}

fn captured_container_inactivity_budget(capture_file: &Path) -> (String, String) {
    let content = std::fs::read_to_string(capture_file).unwrap_or_else(|e| {
        panic!("reading docker argv capture file {}: {e}", capture_file.display())
    });
    // The last invocation carrying a bare `run`; `--rm` means one per dispatch.
    let mut value = None;
    let mut source = None;
    for invocation in content.split("---END---\n") {
        let lines: Vec<&str> = invocation.lines().collect();
        if !lines.contains(&"run") {
            continue;
        }
        // Reset per match, so an earlier invocation's values never pass as a later one's.
        value = None;
        source = None;
        for line in &lines {
            if let Some(v) = line.strip_prefix("DARKMUX_INACTIVITY_TIMEOUT_SECONDS=") {
                value = Some(v.to_string());
            } else if let Some(s) = line.strip_prefix("DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE=") {
                source = Some(s.to_string());
            }
        }
    }
    (
        value.unwrap_or_else(|| {
            panic!(
                "no `docker run` invocation with a forwarded \
                 DARKMUX_INACTIVITY_TIMEOUT_SECONDS env var found in {}:\n{content}",
                capture_file.display()
            )
        }),
        source.unwrap_or_else(|| {
            panic!(
                "no `docker run` invocation with a forwarded \
                 DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE env var found in {}:\n{content}",
                capture_file.display()
            )
        }),
    )
}

fn dispatch_start_inactivity_bounds(flows_dir: &Path, session_id: &str) -> Value {
    let entries = std::fs::read_dir(flows_dir).expect("reading the isolated flows dir");
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let content = std::fs::read_to_string(&path).unwrap_or_default();
        for line in content.lines() {
            let Ok(record) = serde_json::from_str::<Value>(line) else { continue };
            if record.get("session_id").and_then(Value::as_str) != Some(session_id) {
                continue;
            }
            if record.get("action").and_then(Value::as_str) != Some("dispatch.start") {
                continue;
            }
            return record
                .pointer("/payload/bounds/inactivity_timeout_seconds")
                .cloned()
                .unwrap_or_else(|| {
                    panic!(
                        "dispatch.start record for {session_id} has no \
                         payload.bounds.inactivity_timeout_seconds: {record}"
                    )
                });
        }
    }
    panic!(
        "no dispatch.start flow record found for session {session_id} under {}",
        flows_dir.display()
    );
}

fn run_mock_dispatch_with_timeout_override(
    bin: &Path,
    message: &str,
    timeout_override_seconds: u32,
) -> (
    darkmux_crew::dispatch::DispatchResult,
    tempfile::TempDir,
    String,
    PathBuf,
    tempfile::TempDir,
) {
    let port = free_port();
    let mut mock = spawn_mock_model(bin, port, None);

    let flows_dir = tempfile::tempdir().expect("tempdir for flow records");
    let registry_dir = tempfile::tempdir().expect("tempdir for profiles registry");
    let profiles_path = write_mock_profiles_registry(registry_dir.path());

    let wrapper_dir = tempfile::tempdir().expect("tempdir for the docker argv-capture wrapper");
    let capture_file = wrapper_dir.path().join("docker-argv.log");
    std::fs::write(&capture_file, "").expect("creating the empty capture file");
    let real_docker = real_docker_path();
    write_docker_argv_capture_wrapper(wrapper_dir.path(), &real_docker, &capture_file);

    let flows_dir_guard = EnvVarGuard::set("DARKMUX_FLOWS_DIR", flows_dir.path());
    let path_guard = PathPrependGuard::new(wrapper_dir.path());

    let session = darkmux_types::session_id::SessionId::adhoc(
        darkmux_types::session_id::RunId::standalone("test").unwrap(),
        "coder",
        format!("mock-model-proof-i2596-{}-{}", std::process::id(), port),
    );
    let session_id = session.wire();
    let opts = DispatchOpts {
        declared_runtimes: Default::default(),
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
        timeout_override_seconds: Some(timeout_override_seconds), // (#2596) the hop under test
        role_id: "analyst".to_string(),
        message: message.to_string(),
        session: session.clone(),
        timeout_seconds: 120,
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
        model_base_url_override: Some(format!("http://host.docker.internal:{port}/v1")),
        step_id: None, // (#1483) set on the graph-step path only
        system_prompt_override: None,
        lab_inputs: None,
    };

    let result = dispatch(opts);

    drop(path_guard);
    drop(flows_dir_guard);

    let _ = mock.kill();
    let _ = mock.wait();

    let result = result.expect("dispatch() must return Ok — the container path ran to completion");
    eprintln!("--- dispatch stdout ---\n{}", result.stdout);
    eprintln!("--- dispatch stderr (tail) ---\n{}", tail(&result.stderr, 4000));
    // `wrapper_dir` must outlive the caller's read: dropping it deletes the capture file.
    (result, flows_dir, session_id, capture_file, wrapper_dir)
}

#[test]
#[ignore = "requires Docker + a local darkmux-runtime:latest image"]
#[serial_test::serial]
fn dispatch_i2596_forwards_the_cli_timeout_override_into_the_container() {
    let bin = build_mock_model_binary();
    let (result, _flows_dir, _session_id, capture_file, _wrapper_dir) =
        run_mock_dispatch_with_timeout_override(
            &bin,
            "Say something short. #2596 proof: the container's ACTUAL inactivity \
             budget must be the --timeout override, not the built-in default.",
            45,
        );
    assert_eq!(result.exit_code, 0, "the runtime container must exit 0 on a clean stop");

    let (value, source) = captured_container_inactivity_budget(&capture_file);
    assert_eq!(
        value, "45",
        "the container's forwarded DARKMUX_INACTIVITY_TIMEOUT_SECONDS must be the \
         --timeout override (45), not the built-in default (600) — #2596: this is \
         `effective_inactivity_timeout_seconds(opts.timeout_override_seconds)`'s call \
         site in dispatch_internal::dispatch, mutable to `None` with the whole crate \
         suite staying green before this test existed"
    );
    assert_eq!(
        source, "cli",
        "the companion DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE must name the cli \
         tier for an explicit --timeout override"
    );
}

#[test]
#[ignore = "requires Docker + a local darkmux-runtime:latest image"]
#[serial_test::serial]
fn dispatch_i2596_start_record_and_container_budget_must_agree() {
    let bin = build_mock_model_binary();
    let (result, flows_dir, session_id, capture_file, _wrapper_dir) =
        run_mock_dispatch_with_timeout_override(
            &bin,
            "Say something short. #2596 proof: whatever dispatch.start's bounds record \
             claims the inactivity budget is, that must be the budget the container \
             actually ran on.",
            77,
        );
    assert_eq!(result.exit_code, 0, "the runtime container must exit 0 on a clean stop");

    let (container_value, container_source) = captured_container_inactivity_budget(&capture_file);
    let record_bounds = dispatch_start_inactivity_bounds(flows_dir.path(), &session_id);
    let record_value = record_bounds
        .get("value")
        .and_then(Value::as_u64)
        .expect("record bounds.inactivity_timeout_seconds.value is a number");
    let record_source = record_bounds
        .get("source")
        .and_then(Value::as_str)
        .expect("record bounds.inactivity_timeout_seconds.source is a string");

    // Anchored to the override itself: two sides sharing one broken helper would agree at 600.
    assert_eq!(
        container_value, "77",
        "the container's forwarded DARKMUX_INACTIVITY_TIMEOUT_SECONDS must be the \
         --timeout override (77) actually passed to this dispatch, not any other \
         value both call sites might agree on"
    );

    assert_eq!(
        record_value.to_string(),
        container_value,
        "dispatch.start's bounds.inactivity_timeout_seconds.value ({record_value}) must \
         equal what the container was ACTUALLY given \
         (DARKMUX_INACTIVITY_TIMEOUT_SECONDS={container_value}): #2596: these are \
         resolved on two SEPARATE call sites (`resolved_runtime_bounds` for the \
         record, `effective_inactivity_timeout_seconds` for the container) that can \
         independently drift; a mismatch here means the record is lying about what \
         governed this run"
    );
    assert_eq!(
        record_source, container_source,
        "the record's bounds.inactivity_timeout_seconds.source ({record_source}) must \
         agree with the container's DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE \
         ({container_source})"
    );
}
