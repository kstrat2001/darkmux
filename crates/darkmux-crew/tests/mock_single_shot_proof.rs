//! (#1698) The container-free local single-shot against an in-process `httpmock` server, over the crate's curl
//! path: plain JSON, which the streaming-only mock model cannot answer. Not `#[ignore]`d.

use httpmock::prelude::*;
use serde_json::Value;
use std::path::Path;

use darkmux_crew::dispatch::{dispatch_local_single_shot, CompactionDispatchArgs, DispatchOpts};

/// One local model with no `endpoint` block; the mock base URL skips the LM Studio residency probe.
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
// Serial even alone: a second test here would race on DARKMUX_FLOWS_DIR (#2486).
#[serial_test::serial]
fn container_free_single_shot_dispatch_round_trips_through_a_real_http_mock_server() {
    let server = MockServer::start();
    // The request body's shape is golden-tested on `single_shot::local_chat_body`; this proves the round trip.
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

    // SAFETY: each `tests/*.rs` file is its own process, and no other test here mutates DARKMUX_FLOWS_DIR, so
    // there is no cross-test race.
    let prev_flows_dir = std::env::var("DARKMUX_FLOWS_DIR").ok();
    unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path()) };

    let session = darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::standalone("test").unwrap(), "coder", format!("mock-single-shot-proof-{}", std::process::id()));
    let session_id = session.wire();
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
        timeout_override_seconds: None, // (#2480)
        // `radio-host`, this primitive's remaining caller, is a built-in role; routing moved to the utility path (#2914).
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
        project_role_commit: None,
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

    assert!(
        result.stdout.contains("mock dispatch complete"),
        "stdout must be the mock server's own scripted content, got: {:?}",
        result.stdout
    );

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
    }
    assert!(saw_start, "no dispatch.start flow record found for session {session_id}");
    assert!(saw_complete, "no terminal dispatch.complete/dispatch.error flow record found for session {session_id}");
    let start = records.iter().find(|r| r["action"] == "dispatch.start").expect("checked above");
    let sha = start["payload"]["system_sha256"].as_str().unwrap_or_default();
    assert!(sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()), "{start}");
    assert!(start["payload"]["prompt_additions"].is_object(), "{start}");

    let execution = result.execution.as_ref().expect("a local single-shot dispatch is one execution");
    assert!(!records.is_empty());
    for record in &records {
        assert_eq!(
            record["execution_id"],
            execution.as_str(),
            "every record of the execution names it: {record:?}"
        );
    }

    // (#2902) Inlined from `usage::assert_one_usage_record`: an integration test cannot reach a `#[cfg(test)]` helper.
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
    assert_eq!(
        p["purpose"],
        serde_json::json!(darkmux_crew::usage::UsagePurpose::Work),
        "a radio-host call is work: {p}"
    );

    // (#1645) A mission-less dispatch: a fabricated `mission_id` would group it under a phantom mission.
    for record in &records {
        assert!(
            record.get("mission_id").is_none_or(Value::is_null),
            "a phase_id-less dispatch must never gain a fabricated mission_id, got: {record:?}"
        );
    }
}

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
        model_endpoint_only: false,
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
        project_role_commit: None,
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

    // SAFETY: the only other test in this file, both `#[serial_test::serial]`, so no cross-test race on
    // either env var.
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
        role_id: "radio-host".to_string(),
        message: "content doesn't matter — the mock server ignores it".to_string(),
        session: session.clone(),
        timeout_seconds: 30,
        skip_preflight: true,
        json: false,
        workdir: None,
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
        project_role_commit: None,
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
            model_endpoint_only: false,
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
            project_role_commit: None,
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
