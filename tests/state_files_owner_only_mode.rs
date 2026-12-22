//! Why: #255.

#![cfg(unix)]

use darkmux_flow::FlowSinkWrite as _;
use std::os::unix::fs::PermissionsExt;

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#2710) ==========================
use darkmux_types::test_isolation::neutralize_state_vars;

/// Neutralize first, then pin: `Command` applies env calls in order.
fn darkmux_cmd(home: &std::path::Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_darkmux"));
    neutralize_state_vars(&mut cmd);
    cmd.env("HOME", home);
    cmd
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

/// Never sets this process's own home: tests run concurrently, and each child gets its home per spawn.
/// Why: #2715.
fn with_home<F: FnOnce(&std::path::Path) -> R, R>(f: F) -> R {
    let tmp = tempfile::tempdir().expect("tempdir");
    f(tmp.path())
}

/// Why: #2715.
#[test]
fn with_home_never_mutates_the_process_global_home() {
    let before = std::env::var_os("HOME");
    let observed_inside = with_home(|home| {
        assert!(home.is_dir(), "the closure must still receive a usable directory");
        std::env::var_os("HOME")
    });
    assert_eq!(
        observed_inside, before,
        "with_home must not touch this process's HOME. Twelve tests in this binary run \
         concurrently, so a writer here races every reader — and serializing the writer \
         would not help, because `serial_test::serial` coordinates only among annotated \
         tests. A child that needs a different HOME gets it from `.env(\"HOME\", …)` on its \
         own Command."
    );
    assert_eq!(
        std::env::var_os("HOME"),
        before,
        "with_home must leave HOME exactly as it found it"
    );
}

fn mode_bits(p: &std::path::Path) -> u32 {
    std::fs::metadata(p)
        .unwrap_or_else(|e| panic!("metadata({}): {e}", p.display()))
        .permissions()
        .mode()
        & 0o777
}

/// Control: under a 0077 umask every `0o600` assertion here passes with no mode set. Why: #2458.
/// The umask is observed, never set: `umask(2)` is process-global and would race sibling tests.
#[test]
fn umask_control_bare_create_is_world_readable() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("no-mode-set.control");
    std::fs::write(&path, b"control").expect("write control file");

    let actual = mode_bits(&path);
    assert_eq!(
        actual,
        0o644,
        "ANTI-VACUITY CONTROL FAILED (got {actual:o}, expected 644).\n\
         This is NOT a bug in the control — it is a statement about every OTHER \
         assertion in this file.\n\
         A file created with no `.mode()` landed at {actual:o}, which means this \
         runner's umask is more restrictive than the 0o022 these tests assume \
         (0o077 produces 600).\n\
         Under that umask a bare create is ALREADY owner-only, so the \
         `== 0o600` assertions in this file cannot tell a real `.mode(0o600)` \
         fix from the ambient default: they would pass even with every \
         `.mode()` deleted from the production code.\n\
         Treat this failure as INVALIDATING the other results in this file, \
         not as an isolated failure. Re-run under `umask 0o022` to get \
         assertions that mean something."
    );
}

#[test]
fn fleet_roster_is_owner_only_mode() {
    with_home(|home| {
        let out = darkmux_cmd(home)
            .args(["machine", "add", "test-node", "--address", "127.0.0.1:9999", "--allow-loopback"])
            .output()
            .expect("running `darkmux fleet add`");
        assert!(
            out.status.success(),
            "fleet add failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );

        let roster_path = home.join(".darkmux").join("fleet.json");
        assert!(roster_path.exists(), "roster not at {}", roster_path.display());
        assert_eq!(
            mode_bits(&roster_path),
            0o600,
            "fleet.json must be mode 0o600 to protect machine addresses + future bearer-token fields; got {:o}",
            mode_bits(&roster_path)
        );
    });
}

#[test]
fn lifecycle_save_json_is_owner_only_mode() {
    // `mission abort` on a staged file: every other verb that reaches `save_json` needs a live model.
    with_home(|home| {
        let mission_id = "test-mission-e11";
        let mission_dir = home.join(".darkmux").join("missions").join(mission_id);
        std::fs::create_dir_all(mission_dir.join("phases")).unwrap();
        let mission_path = mission_dir.join("mission.json");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        // Active with no phases: a terminal mission bails before `save_json`.
        let body = serde_json::json!({
            "id": mission_id,
            "description": "e11 mode test",
            "status": "active",
            "phase_ids": [],
            "created_ts": now,
        });
        std::fs::write(&mission_path, serde_json::to_string_pretty(&body).unwrap())
            .unwrap();
        // Control: the staged file is not already `0o600`.
        let pre_mode = mode_bits(&mission_path);
        assert_ne!(
            pre_mode, 0o600,
            "staged fixture is already 0o600 (umask is restrictive?); test would pass for the wrong reason"
        );

        let out = darkmux_cmd(home)
            .args(["mission", "abort", mission_id])
            .output()
            .expect("running `darkmux mission abort`");
        // A bail is not the failure under test; the file mode below is.
        if !out.status.success() {
            eprintln!(
                "mission abort failed (expected in isolated env); stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }

        assert_eq!(
            mode_bits(&mission_path),
            0o600,
            "mission.json must be mode 0o600 after lifecycle::save_json rewrite; got {:o}",
            mode_bits(&mission_path)
        );
    });
}


/// Hook filenames are keyed on a content hash, so tests match the stable suffix.
fn wait_for_file_with_suffix(dir: &std::path::Path, suffix: &str, timeout: std::time::Duration) -> std::path::PathBuf {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().ends_with(suffix) {
                    return entry.path();
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            panic!("timed out waiting for a *{suffix} file under {}", dir.display());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The one creator behind the outbox, audit, roster and registry files. Why: #2259.
#[test]
fn flock_lock_exclusive_creates_files_owner_only_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("some-nested-dir").join("state.lock");
    let _guard = darkmux_types::flock::lock_exclusive(&path).expect("lock_exclusive");
    assert!(path.exists(), "lock_exclusive must create the file");
    assert_eq!(
        mode_bits(&path),
        0o600,
        "flock::lock_exclusive must create files at mode 0o600 (owner read/write only); got {:o}",
        mode_bits(&path)
    );
}

#[test]
fn flock_try_lock_exclusive_creates_files_owner_only_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join("drain.lock");
    let guard = darkmux_types::flock::try_lock_exclusive(&path).expect("try_lock_exclusive");
    assert!(guard.is_some(), "an unheld lock must be acquired");
    assert_eq!(
        mode_bits(&path),
        0o600,
        "flock::try_lock_exclusive must create files at mode 0o600; got {:o}",
        mode_bits(&path)
    );
}

struct NullSink;
impl darkmux_flow::FlowSink for NullSink {
    fn persist(&self, _record: darkmux_flow::CheckedRecord<'_>) -> anyhow::Result<()> {
        Ok(())
    }
    fn info(&self) -> darkmux_flow::SinkInfo {
        darkmux_flow::SinkInfo { kind: "Null".into(), config: Default::default(), children: vec![], raw_url: None }
    }
}

fn sample_record(action: darkmux_flow::FlowAction) -> darkmux_flow::FlowRecord {
    let execution_id = (action.grain() == Some(darkmux_flow::Grain::Execution))
        .then(darkmux_types::execution_id::ExecutionId::mint);
    darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level: darkmux_flow::Level::Info,
        category: darkmux_flow::Category::Work,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Dispatch,
        action,
        handle: "h".to_string(),
        phase_id: None,
        session_id: None,
        execution_id,
        source: None,
        model: None,
        reasoning: None,
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: None,
    }
}

/// Why: #2259.
#[test]
fn hook_outbox_and_status_sidecar_are_owner_only_mode() {
    with_home(|home| {
        let outbox_dir = home.join(".darkmux").join("hooks").join("outbox");
        let receiver = darkmux_flow::hooks::test_receiver::HookReceiver::start();
        let rules = vec![darkmux_types::config::HookRule {
            r#match: Some(darkmux_types::config::HookMatch {
                action: Some("*".to_string()),
                ..Default::default()
            }),
            http: Some(receiver.url("/events")),
            ..Default::default()
        }];
        let report: std::sync::Arc<dyn darkmux_flow::FlowSink> = std::sync::Arc::new(NullSink);
        let sink = darkmux_flow::hooks::HookSink::new(&rules, outbox_dir.clone(), report).expect("HookSink::new");

        sink.write(&sample_record(darkmux_flow::FlowAction::DispatchStart)).expect("write");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while receiver.request_count() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(receiver.request_count(), 1, "the drainer must have delivered the one matching record");

        let outbox_path = wait_for_file_with_suffix(&outbox_dir, ".outbox.jsonl", std::time::Duration::from_secs(3));
        let status_path = wait_for_file_with_suffix(&outbox_dir, ".last", std::time::Duration::from_secs(3));

        assert_eq!(
            mode_bits(&outbox_path),
            0o600,
            "hook outbox ({}) carries whole flow records verbatim and must be mode 0o600; got {:o}",
            outbox_path.display(),
            mode_bits(&outbox_path)
        );
        assert_eq!(
            mode_bits(&status_path),
            0o600,
            "hook status sidecar ({}) carries delivery error detail and must be mode 0o600; got {:o}",
            status_path.display(),
            mode_bits(&status_path)
        );
    });
}

/// A quarantined line holds the outbox's raw bytes. Why: #2259.
#[test]
fn hook_quarantine_file_is_owner_only_mode() {
    with_home(|home| {
        let outbox_dir = home.join(".darkmux").join("hooks").join("outbox");
        let receiver = darkmux_flow::hooks::test_receiver::HookReceiver::start();
        let rules = vec![darkmux_types::config::HookRule {
            r#match: Some(darkmux_types::config::HookMatch {
                action: Some("*".to_string()),
                ..Default::default()
            }),
            http: Some(receiver.url("/events")),
            ..Default::default()
        }];
        let report: std::sync::Arc<dyn darkmux_flow::FlowSink> = std::sync::Arc::new(NullSink);
        let sink = darkmux_flow::hooks::HookSink::new(&rules, outbox_dir.clone(), report).expect("HookSink::new");

        // A real delivered line first, so the outbox file exists to corrupt below.
        sink.write(&sample_record(darkmux_flow::FlowAction::DispatchStart)).expect("write");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while receiver.request_count() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(receiver.request_count(), 1, "setup: the valid record must deliver before we corrupt the file");

        let outbox_path = wait_for_file_with_suffix(&outbox_dir, ".outbox.jsonl", std::time::Duration::from_secs(3));

        // Opened without a mode: the protection under test is `quarantine_line`'s own.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&outbox_path).expect("open outbox for corruption");
            f.write_all(b"not valid json\n").expect("append invalid line");
        }

        let quarantine_path =
            wait_for_file_with_suffix(&outbox_dir, ".quarantine", std::time::Duration::from_secs(5));
        assert_eq!(
            mode_bits(&quarantine_path),
            0o600,
            "hook quarantine file ({}) preserves raw (possibly sensitive) outbox bytes and must be mode 0o600; got {:o}",
            quarantine_path.display(),
            mode_bits(&quarantine_path)
        );
    });
}

/// Why: #2451.
#[test]
fn finding_store_is_owner_only_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    assert_umask_leaves_a_bare_create_readable(tmp.path());
    let root = tmp.path().join("findings");
    let record = darkmux_crew::findings::FindingRecord {
        key: "exec-1/1".to_string(),
        execution: "exec-1".to_string(),
        seq: 1,
        ts: darkmux_flow::ts_utc_now(),
        tool_name: "report_finding".to_string(),
        proposer: darkmux_crew::findings::Proposer {
            handle: "coder".to_string(),
            model: "test-model".to_string(),
            machine_id: None,
        },
        mission_id: None,
        phase_id: None,
        step_id: None,
        context: None,
        emitted: serde_json::json!({"evidence": "let secret = std::env::var(\"API_KEY\");"}),
        source: None,
        schema_version: darkmux_crew::findings::FINDING_SCHEMA_VERSION.to_string(),
        extras: serde_json::Map::new(),
    };

    let outcome = darkmux_crew::findings::materialize(&root, &record).expect("materialize");
    assert_eq!(
        outcome,
        darkmux_crew::findings::Materialized::Created,
        "setup guard: the finding must actually have been written for the mode assertion below to mean anything"
    );

    let path = darkmux_crew::findings::record_path_at(&root, "exec-1", 1);
    assert!(path.exists(), "finding.json not at {}", path.display());
    assert_eq!(
        mode_bits(&path),
        0o600,
        "a finding's `evidence` is a source line copied verbatim out of the operator's repository and must be \
         mode 0o600; got {:o}",
        mode_bits(&path)
    );
}

/// Why: #2451.
#[test]
fn mod_store_is_owner_only_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    assert_umask_leaves_a_bare_create_readable(tmp.path());
    let root = tmp.path().join("mods");
    let record = darkmux_crew::mods::ModRecord {
        key: "mod-1".to_string(),
        ts: darkmux_flow::ts_utc_now(),
        by: "coder/test-model".to_string(),
        r#for: vec!["sess-1/1".to_string()],
        kit: Some("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n".to_string()),
        kit_looks_json: false,
        kit_kind: Some("unified-diff".to_string()),
        attachments: Vec::new(),
        context: darkmux_crew::mods::ModContext::default(),
        warnings: Vec::new(),
        mission_id: None,
        phase_id: None,
        step_id: None,
        source: None,
        source_root: None,
        gate: None,
        gate_skipped_reason: None,
        change_key: None,
        proposer: None,
        site: None,
        schema_version: darkmux_crew::mods::MOD_SCHEMA_VERSION.to_string(),
        extras: serde_json::Map::new(),
    };

    let outcome = darkmux_crew::mods::materialize(&root, &record).expect("materialize");
    assert_eq!(
        outcome,
        darkmux_crew::mods::Materialized::Created,
        "setup guard: the mod must actually have been written for the mode assertion below to mean anything"
    );

    let path = darkmux_crew::mods::record_path_at(&root, "mod-1");
    assert!(path.exists(), "mod.json not at {}", path.display());
    assert_eq!(
        mode_bits(&path),
        0o600,
        "a mod's `kit` is a patch against the operator's code and must be mode 0o600; got {:o}",
        mode_bits(&path)
    );
}

/// `LocalFileSink` resolves its directory per write, so the env override reaches it. Why: #2451.
#[test]
#[serial_test::serial]
fn flow_jsonl_is_owner_only_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    assert_umask_leaves_a_bare_create_readable(tmp.path());
    let dir = tmp.path().join("flows");
    let prev = std::env::var_os("DARKMUX_FLOWS_DIR");
    // SAFETY: `#[serial_test::serial]` above: no other test in this binary runs while the env is mutated, and two
    // concurrent `setenv` calls would race.
    unsafe {
        std::env::set_var("DARKMUX_FLOWS_DIR", &dir);
    }

    let record = darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level: darkmux_flow::Level::Info,
        category: darkmux_flow::Category::Work,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Dispatch,
        action: darkmux_flow::FlowAction::DispatchStart,
        handle: "coder".to_string(),
        phase_id: None,
        session_id: None,
        execution_id: Some(darkmux_types::execution_id::ExecutionId::mint()),
        source: None,
        model: None,
        reasoning: None,
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: None,
    };
    let sink = darkmux_flow::LocalFileSink::new();
    let result = darkmux_flow::record_via(&sink, &record);

    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
            None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
        }
    }
    result.expect("record_via");

    let path = dir.join(format!("{}.jsonl", darkmux_flow::day_utc_now()));
    assert!(path.exists(), "flow day-file not at {}", path.display());
    assert_eq!(
        mode_bits(&path),
        0o600,
        "every flow record darkmux writes lands in this file and it must be mode 0o600; got {:o}",
        mode_bits(&path)
    );
}

/// Inline, not a sibling test: under a 0077 umask a bare create is already `0o600`. Why: #2458.
fn assert_umask_leaves_a_bare_create_readable(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).expect("control dir");
    let probe = dir.join(".umask-control");
    std::fs::write(&probe, b"control").expect("control write");
    let bare = mode_bits(&probe);
    std::fs::remove_file(&probe).ok();
    assert_ne!(
        bare, 0o600,
        "anti-vacuity control: a bare create in {} already landed at 0o600, so this runner's \
         umask is restrictive enough that the 0o600 assertion below would pass with the \
         production `.mode(0o600)` reverted. Re-run under a permissive umask (e.g. 0o022) — \
         the assertion is not distinguishing here.",
        dir.display()
    );
}

/// `rename` keeps each file's mode, so an attachment must be staged as `0o600`. Why: #3953.
#[test]
fn mod_attachment_from_emission_is_owner_only_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    assert_umask_leaves_a_bare_create_readable(tmp.path());
    let root = tmp.path().join("mods");
    let findings_root = tmp.path().join("findings");

    let rec = darkmux_crew::mods::create_from_emission(
        &root,
        &findings_root,
        "coder/test-model",
        &[],
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n",
        &[darkmux_crew::mods::InlineAttachment {
            name: "evidence.diff".to_string(),
            bytes: b"--- a/secret.rs\n+++ b/secret.rs\n".to_vec(),
        }],
        darkmux_crew::findings::Scope { mission_id: None, phase_id: None, step_id: None },
        None,
        None,
        Vec::new(),
    )
    .expect("create_from_emission");

    let attachment =
        darkmux_crew::mods::attachments_dir_at(&root, &rec.key).join("evidence.diff");
    assert!(attachment.exists(), "attachment not at {}", attachment.display());
    assert_eq!(
        mode_bits(&attachment),
        0o600,
        "a mod attachment is the same operator content the kit is and must be mode 0o600; got {:o}",
        mode_bits(&attachment)
    );
}

/// `fs::copy` carries the source file's mode onto the copy. Why: #3953.
#[test]
fn mod_attachment_copied_from_host_is_owner_only_mode() {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Two controls: the umask here, and below a source file that is not already owner-only.
    assert_umask_leaves_a_bare_create_readable(tmp.path());
    let root = tmp.path().join("mods");
    let findings_root = tmp.path().join("findings");
    let src = tmp.path().join("src-patch.diff");
    std::fs::write(&src, b"--- a/secret.rs\n+++ b/secret.rs\n").expect("staging the source file");
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644))
        .expect("chmod the source file");
    assert_eq!(mode_bits(&src), 0o644, "setup: the source file must be world-readable");

    let rec = darkmux_crew::mods::create(
        &root,
        &findings_root,
        "operator",
        &[],
        Some("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"),
        std::slice::from_ref(&src),
        None,
        false,
    )
    .expect("create");

    let attachment =
        darkmux_crew::mods::attachments_dir_at(&root, &rec.key).join("src-patch.diff");
    assert!(attachment.exists(), "attachment not at {}", attachment.display());
    assert_eq!(
        mode_bits(&attachment),
        0o600,
        "`fs::copy` carries the source file's mode onto the copy — a 0o644 file in the \
         operator's repo must not land 0o644 inside the mod store; got {:o}",
        mode_bits(&attachment)
    );
}
