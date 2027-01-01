//! A separate binary on purpose: `resolve_machine_id()` caches its answer once per process, so only a fresh
//! process reaches the `local_unknown: true` arm. Why: #2609.

use darkmux_crew::dispatch::{CompactionDispatchArgs, DispatchOpts};
use std::time::Duration;

/// As `routing.rs`'s `local_opts`, which this binary cannot reach.
fn opts_for(role_id: &str) -> DispatchOpts {
    DispatchOpts {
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
        role_id: role_id.to_string(),
        message: "hi".to_string(),
        session: darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::mission("m-1").unwrap(), "coder", "n"),
        timeout_seconds: 60,
        skip_preflight: false,
        json: true,
        workdir: None,
        phase_id: None,
        machine: None,
        wait: true,
        compaction: CompactionDispatchArgs::default(),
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

/// As `routing.rs`'s helper of the same name, which this binary cannot reach.
fn spawn_connection_counting_peer() -> (u16, std::sync::mpsc::Receiver<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(_stream) = stream else { continue };
            let _ = tx.send(());
        }
    });
    std::thread::sleep(Duration::from_millis(50));
    (port, rx)
}

/// Restores on unwind too. `OsString`, so a value that is not UTF-8 is restored, not removed.
struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvRestore {
    fn capture(vars: &[&'static str]) -> Self {
        Self(vars.iter().map(|&k| (k, std::env::var_os(k))).collect())
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        unsafe {
            for (k, v) in &self.0 {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

#[test]
fn dispatch_routed_via_refuses_resume_from_on_the_local_unknown_arm_before_anything_is_sent()
{
    // Captured before any mutation below.
    let _restore_env = EnvRestore::capture(&[
        "DARKMUX_MACHINE_ID",
        "PATH",
        "DARKMUX_FLEET_FILE",
        "DARKMUX_FLEET_LISTENER_PORT",
        "DARKMUX_SERVE_TOKEN",
        "DARKMUX_FLOWS_DIR",
    ]);

    // Makes `resolve_machine_id()` cache `None` before anything else calls it.
    unsafe {
        std::env::remove_var("DARKMUX_MACHINE_ID");
        // An empty entry searches only the current directory; an unset `PATH` can fall back to a default list.
        std::env::set_var("PATH", "");
    }

    let (port, rx) = spawn_connection_counting_peer();
    let flows_dir = tempfile::TempDir::new().unwrap();
    // Without the refusal, the submission would dial this listener.
    let roster_dir = tempfile::TempDir::new().unwrap();
    let roster = roster_dir.path().join("fleet.json");
    std::fs::write(
        &roster,
        r#"{"version":"2","machines":{"peer-b":{"id":"peer-b","address":"127.0.0.1","added_unix_ms":1}}}"#,
    )
    .unwrap();
    unsafe {
        std::env::set_var("DARKMUX_FLEET_FILE", &roster);
        std::env::set_var("DARKMUX_FLEET_LISTENER_PORT", port.to_string());
        std::env::set_var("DARKMUX_SERVE_TOKEN", "test-fleet-token");
        std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
    }

    // Proves the arm was reached; otherwise the checks below could pass through the other arm.
    let local = darkmux_flow::resolve_machine_id();
    assert!(
        local.is_none(),
        "resolve_machine_id() must resolve to None for this test to reach the \
         `local_unknown: true` arm — got {local:?}. Either DARKMUX_MACHINE_ID leaked in \
         from the ambient environment, or this platform's `hostname` shell-out succeeded \
         despite the emptied PATH."
    );

    let mut opts = opts_for("pr-reviewer");
    opts.profile_name = Some("host@peer-b".to_string());
    opts.resume_from = Some(std::path::PathBuf::from("/tmp/darkmux-2584-checkpoint"));

    let err = darkmux_fleet::dispatch_routed_via(opts, |_opts| {
        panic!(
            "local_dispatch must never be invoked for a host@peer-b dispatch on the \
             local_unknown arm either"
        );
    })
    .expect_err("--resume-from with a remote profile address must refuse on this arm too, not submit");
    let msg = format!("{err:#}");


    assert!(
        msg.contains("`host@peer-b`"),
        "must name the pinned target machine as the reason: {msg}"
    );
    assert!(
        msg.contains(
            "darkmux never silently starts a dispatch fresh under a name that looked \
             like a resume"
        ),
        "must carry the same promise the other two guards state: {msg}"
    );

    match rx.recv_timeout(Duration::from_millis(300)) {
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        Ok(()) => panic!(
            "dispatch_via_submission must never run for a refused resume, but the mock \
             peer listener accepted a connection"
        ),
        Err(e) => panic!("unexpected mock channel state: {e:?}"),
    }

    let files: Vec<_> = std::fs::read_dir(flows_dir.path())
        .map(|rd| rd.filter_map(|e| e.ok()).collect())
        .unwrap_or_default();
    assert!(
        files.is_empty(),
        "no flow record may be written before the resume-from refusal fires; \
         found in {}: {files:?}",
        flows_dir.path().display()
    );
}
