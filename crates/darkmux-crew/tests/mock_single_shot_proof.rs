//! Real, container-free mock-dispatch proof for the #1698 Packet B
//! container-path fix (the issue's own live dogfood finding: "the route
//! rides the FULL internal-runtime container dispatch ... for a tool-less
//! single-shot — the routing seat should take a direct single-shot HTTP
//! path").
//!
//! Runs `darkmux_crew::dispatch::dispatch_local_single_shot` — the light
//! primitive radio's ANSWERING seat (`src/radio_answer.rs`) wires into via
//! `darkmux_fleet::routing::dispatch_routed_via`; (#2914) the ROUTING seat
//! moved to the lean utility path, `mock_utility_single_shot_proof.rs` —
//! against a REAL,
//! in-process HTTP mock server (`httpmock`, genuinely bound to a real
//! local TCP port, genuinely reached over `curl` — the same hardened curl
//! path every hosted/local single-shot call in this crate uses). Zero
//! LMStudio, zero Docker, zero GPU, zero real AI anywhere in this test.
//!
//! **Not `httpmock::standalone` / `tools/darkmux-mock-model`.** That tool
//! (used by `mock_dispatch_proof.rs`'s CONTAINER-path proof) always answers
//! as an SSE STREAM by design — it exists to feed the runtime's agent loop,
//! which streams unconditionally (see that binary's own module doc). This
//! packet's light path sends `"stream": false` and expects a PLAIN JSON
//! body (`single_shot::local_chat_body`'s own documented dialect) — a
//! genuinely different response shape the streaming-only mock tool cannot
//! produce. `httpmock`'s plain (non-standalone) in-process mode answers
//! exactly the shape this path actually sends/expects, with no subprocess
//! and no port-readiness polling: `MockServer::start()` returns ready
//! synchronously.
//!
//! Needs neither Docker nor a `darkmux-runtime` image — the entire point of
//! the container-free path — so this test is NOT `#[ignore]`d: it runs in
//! the ordinary `cargo test --workspace` pass.

use httpmock::prelude::*;
use serde_json::Value;
use std::path::Path;

use darkmux_crew::dispatch::{dispatch_local_single_shot, CompactionDispatchArgs, DispatchOpts};

/// Write a minimal profiles registry naming exactly one LOCAL model (no
/// `endpoint` block) — resolves through the SAME
/// `resolve_dispatch_model_internal` path a real profile would.
/// `skip_lmstudio_residency` (derived from `opts.model_base_url_override.
/// is_some()` inside `dispatch_local_single_shot` itself, mirroring
/// `dispatch()`'s own call site) skips any real LMStudio residency probe
/// here — there is no real LMStudio to probe when the base URL points at
/// this mock server instead.
fn write_mock_profiles_registry(dir: &Path) -> std::path::PathBuf {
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
    std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).expect("writing temp profiles.json");
    path
}

/// Write a phase file under `<crew_dir>/missions/<mission_id>/phases/<phase_id>.json`
/// — the exact on-disk shape `crew::lifecycle::load_phase_by_id` (and so
/// `crew::dispatch::resolve_mission_for_phase`) reads, matching the shape
/// `dispatch.rs`'s own `resolve_mission_for_phase_returns_mission_for_known_phase`
/// unit test uses.
fn write_mock_phase(crew_dir: &Path, mission_id: &str, phase_id: &str) {
    let phases_dir = crew_dir.join("missions").join(mission_id).join("phases");
    std::fs::create_dir_all(&phases_dir).expect("creating the mock phases dir");
    std::fs::write(
        phases_dir.join(format!("{phase_id}.json")),
        format!(
            r#"{{"id":"{phase_id}","mission_id":"{mission_id}","description":"d","status":"planned","depends_on":[],"created_ts":0}}"#
        ),
    )
    .expect("writing the mock phase file");
}

/// Every flow record on disk (across every `.jsonl` day-file in `flows_dir`)
/// whose `session_id` matches — the shared readback both tests in this file
/// use, keyed the same way `dispatch_local_single_shot` stamps its own
/// records.
fn flow_records_for_session(flows_dir: &Path, session_id: &str) -> Vec<Value> {
    let mut records = Vec::new();
    for entry in std::fs::read_dir(flows_dir).expect("reading the isolated flows dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let contents = std::fs::read_to_string(&path).expect("reading a flow record file");
        for line in contents.lines() {
            let Ok(record) = serde_json::from_str::<Value>(line) else { continue };
            if record.get("session_id").and_then(Value::as_str) == Some(session_id) {
                records.push(record);
            }
        }
    }
    records
}

#[test]
// Prophylactic, not a fix for an observed race: this is the only test in
// this file today, so DARKMUX_FLOWS_DIR isn't actually contested yet. But
// mock_dispatch_proof.rs in this same directory just shipped the exact
// failure mode a second test added to THIS file would reproduce — a
// process-wide env var mutated by two tests with no `#[ignore]` gate to
// hide the race behind (#2486). Serializing now is cheap and means the
// next person who adds a second test here inherits safety instead of
// inheriting the bug.
#[serial_test::serial]
fn container_free_single_shot_dispatch_round_trips_through_a_real_http_mock_server() {
    let server = MockServer::start();
    // The exact request-body SHAPE this path sends (local dialect:
    // `"stream": false`, `"max_tokens"`, never the hosted
    // `"max_completion_tokens"` form) is already golden-tested directly
    // against `single_shot::local_chat_body` (a pure function, no network)
    // — this integration test's OWN job is proving the REAL network round
    // trip works, via `mock.assert()` below, not re-asserting a request
    // shape a faster unit test already pins byte-for-byte.
    let mock = server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions");
        then.status(200).header("content-type", "application/json").json_body(serde_json::json!({
            "id": "mock-1",
            "object": "chat.completion",
            "created": 0,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "mock dispatch complete — no tool calls." },
                "finish_reason": "stop",
            }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 },
        }));
    });

    let registry_dir = tempfile::tempdir().expect("tempdir for profiles registry");
    let profiles_path = write_mock_profiles_registry(registry_dir.path());
    let flows_dir = tempfile::tempdir().expect("tempdir for flow records");

    // SAFETY (matches `mock_dispatch_proof.rs`'s own pattern for this exact
    // env var): each `tests/*.rs` integration-test file is its own
    // process, and no OTHER test in THIS file mutates DARKMUX_FLOWS_DIR, so
    // there is no cross-test race.
    let prev_flows_dir = std::env::var("DARKMUX_FLOWS_DIR").ok();
    unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path()) };

    let session = darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::standalone("test").unwrap(), "coder", format!("mock-single-shot-proof-{}", std::process::id()));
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
        // `radio-host` (the ANSWERING seat) is this primitive's surviving
        // real caller — a BUILT-IN role, so no on-disk role manifest is
        // needed for this test to resolve it. (#2914) The ROUTING seat no
        // longer rides this path: it is a utility job on the lean path,
        // proven in `mock_utility_single_shot_proof.rs`.
        role_id: "radio-host".to_string(),
        message: "the exact routing-seat user message doesn't matter here — the mock \
                  server ignores request content and returns its fixed scripted reply \
                  regardless"
            .to_string(),
        session: session.clone(),
        timeout_seconds: 30,
        skip_preflight: true,
        json: false,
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
        model_base_url_override: Some(server.base_url()),
        step_id: None,
        system_prompt_override: None,
        lab_inputs: None,
    };

    let result = dispatch_local_single_shot(opts);

    if let Some(prev) = prev_flows_dir {
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", prev) };
    } else {
        unsafe { std::env::remove_var("DARKMUX_FLOWS_DIR") };
    }

    let result = result.expect("dispatch_local_single_shot must return Ok — the mock round-trip succeeded");
    eprintln!("--- dispatch stdout ---\n{}", result.stdout);
    assert_eq!(result.exit_code, 0);

    // The mock server's own scripted content — PROVING the completion
    // genuinely came back over the network from the mock HTTP server, not
    // from any fallback/default text baked into `single_shot_chat` or
    // `dispatch_local_single_shot` itself.
    assert!(
        result.stdout.contains("mock dispatch complete"),
        "stdout must be the mock server's own scripted content, got: {:?}",
        result.stdout
    );

    // The request actually landed exactly once, with the local dialect's
    // "stream": false — `mock.assert()` fails loud if the endpoint was
    // never hit (proving this path is genuinely making the call, not
    // silently short-circuiting) or hit more than once.
    mock.assert();

    // Real flow records: dispatch.start + a terminal dispatch.complete for
    // THIS session_id, on disk under the isolated flows dir (contract #2,
    // "dispatch liveness" — CLAUDE.md's cross-system contracts section) —
    // proving the container-free path honors the SAME liveness bookend
    // contract the container path does, not a lighter/different one.
    let records = flow_records_for_session(flows_dir.path(), &session_id);
    let mut saw_start = false;
    let mut saw_complete = false;
    for record in &records {
        match record.get("action").and_then(Value::as_str) {
            Some("dispatch.start") => saw_start = true,
            Some("dispatch.complete") | Some("dispatch.error") => saw_complete = true,
            _ => {}
        }
    }
    assert!(saw_start, "no dispatch.start flow record found for session {session_id}");
    assert!(saw_complete, "no terminal dispatch.complete/dispatch.error flow record found for session {session_id}");
    // (#3363) The start records what the system prompt was built from, as on
    // every dispatch path: its SHA-256 and which additions applied.
    let start = records.iter().find(|r| r["action"] == "dispatch.start").expect("checked above");
    let sha = start["payload"]["system_sha256"].as_str().unwrap_or_default();
    assert!(sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()), "{start}");
    assert!(start["payload"]["prompt_additions"].is_object(), "{start}");

    // One call is one role execution: its bookends and its usage record all
    // name the id the result carries, and no other.
    let execution = result.execution.as_ref().expect("a local single-shot dispatch is one execution");
    assert!(!records.is_empty());
    for record in &records {
        assert_eq!(
            record["execution_id"],
            execution.as_str(),
            "every record of the execution names it: {record:?}"
        );
    }

    // (#2902 step 1a, usage conformance: `dispatch_local_single_shot`) The
    // one model call emits exactly one `telemetry.tokens` usage record with
    // the canonical fields. The same check the in-crate conformance tests
    // run through `usage::assert_one_usage_record`, inlined because an
    // integration test cannot reach a `#[cfg(test)]` helper.
    let usage: Vec<&Value> = records
        .iter()
        .filter(|r| r["category"] == "telemetry" && r["source"] == "tokens")
        .collect();
    assert_eq!(usage.len(), 1, "usage conformance, dispatch_local_single_shot: {usage:#?}");
    let p = &usage[0]["payload"];
    assert_eq!(usage[0]["action"], "telemetry.tokens");
    assert_eq!(p["call_kind"], "single_shot");
    assert_eq!(p["reported_model"], "mock-model");
    assert!(p["requested_model"].as_str().is_some_and(|s| !s.is_empty()), "{p}");
    assert_eq!(p["endpoint"], format!("{}/v1", server.base_url()));
    assert_eq!(p["token_source"], "provider");
    assert_eq!(p["total_tokens"], 10);
    // (#2914) This dispatch runs the radio ANSWERING role, ordinary work,
    // so its record is `purpose: work` end to end. (The ROUTING seat, a
    // utility job, is proven `utility` on the lean path in
    // `mock_utility_single_shot_proof.rs`.)
    assert_eq!(
        p["purpose"],
        serde_json::json!(darkmux_crew::usage::UsagePurpose::Work),
        "a radio-host call is work: {p}"
    );

    // (#1645 inverted case) This dispatch set `phase_id: None` — the exact
    // shape RADIO's answering seat (`src/radio.rs`, `src/radio_answer.rs`)
    // uses in production, a genuinely mission-less single-shot dispatch.
    // Every record must carry NO `mission_id` — fabricating one here would
    // be worse than the bug #1645 fixes (a phantom mission grouping in the
    // viewer for a dispatch that was never part of one).
    for record in &records {
        assert!(
            record.get("mission_id").is_none_or(Value::is_null),
            "a phase_id-less dispatch must never gain a fabricated mission_id, got: {record:?}"
        );
    }
}

/// A local single-shot call the server refuses ends in ONE `dispatch.error`
/// carrying the failure text, the call's wall time and the endpoint, not the
/// generic `aborted` terminal the bookend guard writes when nothing closed it.
#[test]
#[serial_test::serial]
fn a_refused_local_single_shot_ends_in_an_error_terminal_with_its_context() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions");
        then.status(500).body("model exploded");
    });
    let registry_dir = tempfile::tempdir().expect("tempdir for profiles registry");
    let profiles_path = write_mock_profiles_registry(registry_dir.path());
    let flows_dir = tempfile::tempdir().expect("tempdir for flow records");
    let prev_flows_dir = std::env::var("DARKMUX_FLOWS_DIR").ok();
    unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path()) };

    let session = darkmux_types::session_id::SessionId::adhoc(
        darkmux_types::session_id::RunId::standalone("test").unwrap(),
        "coder",
        format!("mock-single-shot-error-{}", std::process::id()),
    );
    let session_id = session.wire();
    let opts = DispatchOpts {
        declared_runtimes: Default::default(),
        workdir_git_writable: false,
        finding_sites: None,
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
        role_id: "radio-host".to_string(),
        message: "hello".to_string(),
        session: session.clone(),
        timeout_seconds: 30,
        skip_preflight: true,
        json: false,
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
        model_base_url_override: Some(server.base_url()),
        step_id: None,
        system_prompt_override: None,
        lab_inputs: None,
    };
    let result = dispatch_local_single_shot(opts);
    match prev_flows_dir {
        Some(prev) => unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", prev) },
        None => unsafe { std::env::remove_var("DARKMUX_FLOWS_DIR") },
    }
    let err = result.expect_err("a 500 fails the dispatch");

    let records = flow_records_for_session(flows_dir.path(), &session_id);
    let terminals: Vec<&Value> = records.iter().filter(|r| r["action"] == "dispatch.error").collect();
    assert_eq!(terminals.len(), 1, "exactly one error terminal: {records:#?}");
    assert!(
        !records.iter().any(|r| r["action"] == "dispatch.complete"),
        "a failed call has no completion: {records:#?}"
    );
    let p = &terminals[0]["payload"];
    assert_eq!(p["error"], err.to_string(), "the terminal carries the error the caller got: {p}");
    assert!(p["error"].as_str().is_some_and(|e| e.contains("500") || e.contains("exploded")), "{p}");
    assert!(p["wall_ms"].is_u64(), "the call's wall time is recorded: {p}");
}

/// (#1645) `dispatch_local_single_shot`'s hosted/local single-shot records
/// (`dispatch start`/`dispatch complete`, built by `dispatch_internal.rs`'s
/// `build_unmanaged_record`) used to hardcode `mission_id: None` regardless of
/// `opts.phase_id` — a #1177-era TODO ("resolved from phase in a follow-up")
/// that never got its follow-up. A `dispatch.internal` step targeting a
/// remote/hosted profile takes exactly this branch (`dispatch()` routes to
/// `dispatch_unmanaged` BEFORE it ever reaches the container path's own
/// `resolve_mission_for_phase` call), so a graph step whose `phase_id`
/// resolved to a real mission still produced unstamped heartbeat/dispatch
/// records — silently dropping out of the mission view's drill-in, the same
/// class of gap #1645 names for the container-agentic path.
///
/// This test pins the fix on the container-FREE single-shot primitive
/// directly: a real `phase_id` (backed by a real on-disk phase file naming
/// its mission) must produce records carrying that SAME `mission_id`.
#[test]
#[serial_test::serial]
fn container_free_single_shot_dispatch_stamps_mission_id_resolved_from_phase() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions");
        then.status(200).header("content-type", "application/json").json_body(serde_json::json!({
            "id": "mock-1",
            "object": "chat.completion",
            "created": 0,
            "model": "mock-model",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "mock dispatch complete — mission-stamped." },
                "finish_reason": "stop",
            }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 },
        }));
    });

    let registry_dir = tempfile::tempdir().expect("tempdir for profiles registry");
    let profiles_path = write_mock_profiles_registry(registry_dir.path());
    let flows_dir = tempfile::tempdir().expect("tempdir for flow records");
    let crew_dir = tempfile::tempdir().expect("tempdir for the crew/phase registry");

    const MISSION_ID: &str = "mock-mission-1645";
    const PHASE_ID: &str = "mock-phase-1645";
    write_mock_phase(crew_dir.path(), MISSION_ID, PHASE_ID);

    // SAFETY: same reasoning as the sibling test above — this is the only
    // OTHER test in this file, both are `#[serial_test::serial]`, so there
    // is no cross-test race on either env var this test mutates.
    let prev_flows_dir = std::env::var("DARKMUX_FLOWS_DIR").ok();
    let prev_crew_dir = std::env::var("DARKMUX_HOME").ok();
    unsafe {
        std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
        std::env::set_var("DARKMUX_HOME", crew_dir.path());
    }

    let session = darkmux_types::session_id::SessionId::adhoc(
        darkmux_types::session_id::RunId::mission(MISSION_ID).unwrap(),
        "radio-host",
        format!("mock-single-shot-mission-proof-{}", std::process::id()),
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
        timeout_override_seconds: None,
        // (#2914) The answering seat; see the sibling test above.
        role_id: "radio-host".to_string(),
        message: "content doesn't matter — the mock server ignores it".to_string(),
        session: session.clone(),
        timeout_seconds: 30,
        skip_preflight: true,
        json: false,
        workdir: None,
        // The one variable under test: a real phase id, backed by the real
        // on-disk phase file written above.
        phase_id: Some(PHASE_ID.to_string()),
        machine: None,
        wait: true,
        compaction: CompactionDispatchArgs::default(),
        profile_name: Some("mock".to_string()),
        config_path: Some(profiles_path.to_string_lossy().to_string()),
        force_container: false,
        max_completion_tokens: None,
        image: None,
        sandbox: None,
        model_base_url_override: Some(server.base_url()),
        step_id: None,
        system_prompt_override: None,
        lab_inputs: None,
    };

    let result = dispatch_local_single_shot(opts);

    if let Some(prev) = prev_flows_dir {
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", prev) };
    } else {
        unsafe { std::env::remove_var("DARKMUX_FLOWS_DIR") };
    }
    if let Some(prev) = prev_crew_dir {
        unsafe { std::env::set_var("DARKMUX_HOME", prev) };
    } else {
        unsafe { std::env::remove_var("DARKMUX_HOME") };
    }

    let result = result.expect("dispatch_local_single_shot must return Ok — the mock round-trip succeeded");
    assert_eq!(result.exit_code, 0);
    mock.assert();

    let records = flow_records_for_session(flows_dir.path(), &session_id);
    let mut saw_start = false;
    let mut saw_complete = false;
    for record in &records {
        match record.get("action").and_then(Value::as_str) {
            Some("dispatch.start") => saw_start = true,
            Some("dispatch.complete") | Some("dispatch.error") => saw_complete = true,
            _ => {}
        }
        // EVERY record this dispatch emits carries its session's mission.
        assert_eq!(
            record.get("mission_id").and_then(Value::as_str),
            Some(MISSION_ID),
            "record must carry its session's mission, got: {record:?}"
        );
        assert_eq!(
            record.get("phase_id").and_then(Value::as_str),
            Some(PHASE_ID),
            "record must still carry the phase_id itself, got: {record:?}"
        );
    }
    assert!(saw_start, "no dispatch.start flow record found for session {session_id}");
    assert!(saw_complete, "no terminal dispatch.complete/dispatch.error flow record found for session {session_id}");
}

/// (#3125) The local single-shot's `dispatch.start` promises the session beat
/// (`beats: true`) exactly when its emitter's first beat landed, and says
/// nothing when the hub refused it. A reader reads a promised beat gone as the
/// dispatch having ended, so this promise is the whole of the SIGKILL fix on
/// this path.
#[test]
#[serial_test::serial]
fn a_local_single_shot_promises_its_beat_exactly_when_the_first_beat_landed() {
    let (port, _log) = darkmux_flow::spawn_acking_redis_peer();
    for (url, landed) in [
        (format!("redis://127.0.0.1:{port}"), true),
        (format!("redis://127.0.0.1:{}", darkmux_flow::refused_redis_port()), false),
    ] {
        let server = MockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).header("content-type", "application/json").json_body(serde_json::json!({
                "id": "mock-1", "object": "chat.completion", "created": 0, "model": "mock-model",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 },
            }));
        });
        let registry_dir = tempfile::tempdir().unwrap();
        let profiles_path = write_mock_profiles_registry(registry_dir.path());
        let flows_dir = tempfile::tempdir().unwrap();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        unsafe {
            std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            std::env::set_var("DARKMUX_REDIS_URL", &url);
        }
        let session = darkmux_types::session_id::SessionId::adhoc(
            darkmux_types::session_id::RunId::standalone("test").unwrap(),
            "coder",
            format!("beats-3125-local-{landed}-{}", std::process::id()),
        );
        let opts = DispatchOpts {
            declared_runtimes: Default::default(),
            workdir_git_writable: false,
            finding_sites: None,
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
            role_id: "radio-host".to_string(),
            message: "hello".to_string(),
            session: session.clone(),
            timeout_seconds: 30,
            skip_preflight: true,
            json: false,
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
            model_base_url_override: Some(server.base_url()),
            step_id: None,
            system_prompt_override: None,
            lab_inputs: None,
        };
        let result = dispatch_local_single_shot(opts);
        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
            match prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }
        result.expect("the mock round trip succeeds");
        let records = flow_records_for_session(flows_dir.path(), &session.wire());
        let start = records.iter().find(|r| r["action"] == "dispatch.start").expect("a dispatch.start");
        let beats = start.get("payload").and_then(|p| p.get("beats")).and_then(Value::as_bool);
        assert_eq!(beats, landed.then_some(true), "hub {url}: {start}");
    }
}
