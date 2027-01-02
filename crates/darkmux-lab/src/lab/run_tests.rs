//! End to end with no model: a scripted stub provider, and a `prompt` workload against a stub chat endpoint.

use super::tests::HomeGuard;
use super::*;
use crate::lab::loop_report::LoopCompactionOverride;
use crate::workloads::types::{InspectionReport, LoadedWorkload, RunResult, VerifyOutcome, WorkloadProvider};
use std::sync::Mutex;
use tempfile::TempDir;

/// One process-global script, so every test using it must be serial.
#[derive(Clone, Default)]
pub(crate) struct Script {
    pub(crate) setup_err: bool,
    pub(crate) run_err: bool,
    pub(crate) ok: bool,
    pub(crate) verify: Option<bool>,
    pub(crate) write_manifest: bool,
    pub(crate) manifest_verify: Option<serde_json::Value>,
    /// 1-based, counted from `script`.
    pub(crate) run_err_on_call: Option<u32>,
    pub(crate) escalation: Option<String>,
    pub(crate) rewrite: Option<(std::path::PathBuf, String)>,
    pub(crate) sandbox_changed: Option<bool>,
}

static SCRIPT: Mutex<Option<Script>> = Mutex::new(None);

pub(crate) fn script(s: Script) {
    *SCRIPT.lock().unwrap() = Some(s);
    SCRIPT_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
}

static SCRIPT_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

const SCRIPTED: &str = "stub-lab-run-scripted";

struct ScriptedProvider;
impl WorkloadProvider for ScriptedProvider {
    fn id(&self) -> &'static str {
        SCRIPTED
    }
    fn setup(&self, _: &LoadedWorkload, _: &Path, _: &Path) -> Result<()> {
        let s = SCRIPT.lock().unwrap().clone().unwrap_or_default();
        if s.setup_err {
            return Err(anyhow!("scripted setup failure"));
        }
        Ok(())
    }
    fn run(
        &self,
        loaded: &LoadedWorkload,
        run_dir: &Path,
        _: &Path,
        _: &darkmux_types::Profile,
        _: &str,
        _: Option<&str>,
        _: Option<&crate::lab::loop_report::LoopCompactionOverride>,
        run: &darkmux_types::session_id::RunId,
        on_session_id: &mut dyn FnMut(&darkmux_types::session_id::SessionId),
    ) -> Result<RunResult> {
        let s = SCRIPT.lock().unwrap().clone().unwrap_or_default();
        on_session_id(&darkmux_types::session_id::SessionId::adhoc(run.clone(), "stub", "darkmux-stub-scripted"));
        let nth = SCRIPT_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if s.run_err_on_call == Some(nth) {
            return Err(anyhow!("scripted failure on run {nth}"));
        }
        if let Some(p) = &loaded.manifest.workload.prompt {
            fs::write(run_dir.join("prompt"), p)?;
        }
        if s.run_err {
            return Err(anyhow!("scripted run failure"));
        }
        if let Some((path, text)) = &s.rewrite {
            fs::write(path, text)?;
        }
        // Lets a test tell whose artifacts a dir holds.
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        fs::write(run_dir.join("marker"), call.to_string())?;
        if s.write_manifest {
            let mut m = serde_json::json!({ "schema_version": 2 });
            if let Some(v) = s.manifest_verify {
                m["verify"] = v;
            }
            fs::write(run_dir.join("manifest.json"), m.to_string())?;
        }
        Ok(RunResult {
            escalation: s.escalation.clone(),
            ok: s.ok,
            duration_ms: 2_000,
            verify: s.verify.map(|passed| VerifyOutcome { passed, details: "scripted".into() }),
            error: if s.ok { None } else { Some("scripted error".into()) },
            placement: None,
            sandbox_changed: s.sandbox_changed,
        })
    }
    fn inspect(&self, _: &LoadedWorkload, _: &Path) -> Result<InspectionReport> {
        Ok(InspectionReport::default())
    }
}

pub(crate) struct Lab {
    _tmp: TempDir,
    _home: HomeGuard,
    prev_lms_bin: Option<std::ffi::OsString>,
    pub(crate) profiles: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        // SAFETY: every caller holds `#[serial_test::serial]`.
        unsafe {
            match &self.prev_lms_bin {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
    }
}

impl Lab {
    fn new(profiles_json: &str, workloads: &[serde_json::Value]) -> Self {
        // Registration is process-global and refuses a second call.
        let _ = crate::providers::register_builtins();
        let _ = crate::workloads::registry::register(Box::new(ScriptedProvider));
        let tmp = TempDir::new().unwrap();
        let profiles = tmp.path().join("profiles.json");
        fs::write(&profiles, profiles_json).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("workloads")).unwrap();
        for w in workloads {
            let id = w["id"].as_str().unwrap();
            fs::write(
                home.join("workloads").join(format!("{id}.json")),
                serde_json::json!({ "workload": w }).to_string(),
            )
            .unwrap();
        }
        let guard = HomeGuard::set(&home);
        // A non-quiet run lists the loaded models; never reach a real `lms`.
        let prev_lms_bin = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: every caller holds `#[serial_test::serial]`.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/usr/bin/true") };
        Self { _tmp: tmp, _home: guard, prev_lms_bin, profiles: profiles.to_str().unwrap().to_string() }
    }

    fn source_sandbox(&self, workload: &str) -> std::path::PathBuf {
        paths::resolve(ResolveScope::ForceUser).sandboxes.join(workload)
    }

    pub(crate) fn scripted(workloads: &[&str]) -> Self {
        let docs: Vec<_> = workloads
            .iter()
            .map(|id| serde_json::json!({ "id": id, "provider": SCRIPTED, "prompt": "hi" }))
            .collect();
        Self::new(
            r#"{"default_profile":"fast","profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#,
            &docs,
        )
    }

    fn run(&self, workload: &str, runs: u32) -> Result<Vec<RunOutcome>> {
        lab_run(RunOpts {
            workload_id: workload.into(),
            profile_name: None,
            runs,
            config_path: Some(self.profiles.clone()),
            quiet: true,
            loop_override: None,
            inject_context: None,
            loop_caps: Vec::new(),
        })
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}


/// Why: #2981.
#[test]
#[serial_test::serial]
fn a_run_never_writes_into_an_existing_run_dir() {
    let lab = Lab::scripted(&["w2981"]);
    script(Script { ok: true, write_manifest: true, ..Default::default() });
    let root = darkmux_types::config_access::lab_dir();
    let now = now_secs();
    let planted: Vec<_> = (now..now + 5).map(|s| root.join(format!("w2981-fast-{s}-1"))).collect();
    for d in &planted {
        fs::create_dir_all(d).unwrap();
        fs::write(d.join("sentinel"), "earlier run").unwrap();
    }

    let out = lab.run("w2981", 1).unwrap();

    assert!(!planted.contains(&out[0].run_dir), "reused {}", out[0].run_dir.display());
    for d in &planted {
        let names: Vec<_> = fs::read_dir(d).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("sentinel")], "{} was written into", d.display());
    }
    assert!(out[0].run_dir.join("marker").is_file());
}

/// Why: #2981.
#[test]
#[serial_test::serial]
fn back_to_back_runs_keep_their_own_artifacts() {
    let lab = Lab::scripted(&["w2981b"]);
    script(Script { ok: true, ..Default::default() });
    let a = lab.run("w2981b", 1).unwrap().remove(0);
    let b = lab.run("w2981b", 1).unwrap().remove(0);
    assert_ne!(a.run_id, b.run_id);
    let marker = |o: &RunOutcome| fs::read_to_string(o.run_dir.join("marker")).unwrap();
    assert_ne!(marker(&a), marker(&b), "the second run overwrote the first run's artifacts");
}

/// Why: #2981.
#[test]
fn a_claim_skips_every_existing_dir_and_surfaces_other_errors() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("runs");
    let claim = || claim_run_dir(&root, "w", "p", 100, 3).unwrap();
    assert_eq!(claim().0, "w-p-100-3");
    let second = claim().0;
    assert_eq!(second, "w-p-100-3.2");
    let (id, dir) = claim();
    assert_eq!(id, "w-p-100-3.3");
    assert_eq!(dir, root.join("w-p-100-3.3"));
    assert!(dir.is_dir());

    let file_root = tmp.path().join("a-file");
    fs::write(&file_root, "").unwrap();
    let err = claim_run_dir(&file_root, "w", "p", 100, 1).unwrap_err();
    assert!(format!("{err:#}").contains("creating"), "{err:#}");
}


fn ack_endpoint() -> u16 {
    endpoint_answering("200 OK", serde_json::json!({
        "choices": [{ "message": { "content": "ack" } }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    }))
}

fn endpoint_answering(status: &'static str, reply: serde_json::Value) -> u16 {
    let body = reply.to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buf = [0u8; 16384];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            });
        }
    });
    port
}

/// Why: #3994.
#[test]
#[serial_test::serial]
fn a_refused_reply_cap_names_the_profile_key_that_lowers_it() {
    let said = |message: &str, reply_room: bool| {
        let port = endpoint_answering("400 Bad Request", serde_json::json!({"error": {"message": message}}));
        let mut w = serde_json::json!({"id": "p3994", "provider": "prompt", "role": "pr-reviewer", "prompt": "say ack"});
        if reply_room {
            w["replyRoom"] = serde_json::json!("context");
        }
        let lab = Lab::new(
            &format!(
                r#"{{"default_profile":"stub","profiles":{{"stub":{{"default_model":"stub-model","models":[
                    {{"id":"other","n_ctx":8000,"endpoint":"stub"}},
                    {{"id":"stub-model","n_ctx":200000,"max_output_tokens":190000,"endpoint":"stub"}},
                    {{"id":"stub-model","n_ctx":200000,"max_output_tokens":64000,"endpoint":"stub"}}]}}}},
                    "endpoints":{{"stub":{{"url":"http://127.0.0.1:{port}"}}}}}}"#
            ),
            &[w],
        );
        let o = lab.run("p3994", 1).unwrap().remove(0);
        assert!(!o.ok);
        (o.notes.join(" "), lab.profiles.clone())
    };
    let refusal = "max_tokens: 190000 > 64000, which is the maximum allowed number of output tokens for stub-model";
    let (notes, file) = said(refusal, true);
    assert!(notes.contains(&format!("HTTP 400: {refusal}")), "the endpoint's own words are kept: {notes}");
    assert!(notes.contains("`profiles.stub.models[1].max_output_tokens`") && notes.contains(&file), "{notes}");

    for other in ["Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead", "max_tokens must be greater than thinking.budget_tokens"] {
        let (notes, _) = said(other, true);
        assert!(notes.contains(other) && !notes.contains("max_output_tokens"), "{notes}");
    }
    let (notes, _) = said("messages: at least one message is required", true);
    assert!(notes.contains("at least one message") && !notes.contains("max_output_tokens"), "{notes}");
    let (notes, _) = said(refusal, false);
    assert!(notes.contains(refusal) && !notes.contains("max_output_tokens"), "the key sets no other cap: {notes}");
}

/// Why: #2982.
#[test]
#[serial_test::serial]
fn a_prompt_workload_reports_verify_none_without_a_spec_and_the_verdict_with_one() {
    let port = ack_endpoint();
    let prompt = |id: &str, verify: serde_json::Value| {
        let mut w = serde_json::json!({
            "id": id, "provider": "prompt", "role": "pr-reviewer", "prompt": "say ack"
        });
        if !verify.is_null() {
            w["verify"] = verify;
        }
        w
    };
    let lab = Lab::new(
        &format!(
            r#"{{"default_profile":"stub","profiles":{{"stub":{{"models":[
                {{"id":"stub-model","n_ctx":8000,"endpoint":"stub"}}]}}}},
                "endpoints":{{"stub":{{"url":"http://127.0.0.1:{port}"}}}}}}"#
        ),
        &[
            prompt("p2982-none", serde_json::Value::Null),
            prompt("p2982-pass", serde_json::json!({ "must_contain": ["ack"] })),
            prompt("p2982-fail", serde_json::json!({ "must_contain": ["zzz-never"] })),
        ],
    );
    for (id, want) in [("p2982-none", None), ("p2982-pass", Some(true)), ("p2982-fail", Some(false))] {
        let o = lab.run(id, 1).unwrap().remove(0);
        assert!(o.ok, "{id}: the stub dispatch must succeed: {:?}", o.notes);
        assert_eq!(o.verify_passed, want, "{id}: {:?}", o.notes);
        assert_eq!(manifest_verify_passed(&o.run_id), want, "{id}: manifest");
    }
    // A manifest from before the field existed.
    let old = darkmux_types::config_access::lab_dir().join("p2982-old-stub-1-1");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("manifest.json"), r#"{"schema_version":2,"workload":"p2982-none","ok":true}"#).unwrap();
    assert_eq!(manifest_verify_passed("p2982-old-stub-1-1"), None);
}

fn manifest_verify_passed(run_id: &str) -> Option<bool> {
    let path = darkmux_types::config_access::lab_dir().join(run_id).join("manifest.json");
    let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    manifest.get("verify")?.get("passed")?.as_bool()
}
/// Why: #2982.
#[test]
fn the_exit_gate_fails_on_a_failed_dispatch_or_a_failed_verify_only() {
    let o = |ok: bool, verify_passed: Option<bool>| RunOutcome {
        run_id: String::new(),
        run_dir: std::path::PathBuf::new(),
        ok,
        verify_passed,
        sandbox_changed: None,
        duration_ms: 0,
        notes: vec![],
        provider_error: None,
        escalation: None,
    };
    assert_eq!(exit_code(&[]), 0);
    assert_eq!(exit_code(&[o(true, None)]), 0);
    assert_eq!(exit_code(&[o(true, Some(true))]), 0);
    assert_eq!(exit_code(&[o(true, Some(false))]), 1);
    assert_eq!(exit_code(&[o(false, None)]), 1);
    assert_eq!(exit_code(&[o(false, Some(true))]), 1);
    assert_eq!(exit_code(&[o(true, None), o(true, Some(false))]), 1);
}


fn manifest(o: &RunOutcome) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(o.run_dir.join("manifest.json")).unwrap()).unwrap()
}

#[test]
#[serial_test::serial]
fn every_run_completes_with_its_ordinal_and_notes() {
    let lab = Lab::scripted(&["wn"]);
    script(Script { ok: true, verify: Some(true), ..Default::default() });
    let out = lab.run("wn", 3).unwrap();
    assert_eq!(out.len(), 3);
    for (k, o) in out.iter().enumerate() {
        assert!(o.run_id.starts_with("wn-fast-") && o.run_id.ends_with(&format!("-{}", k + 1)), "{}", o.run_id);
        assert_eq!(o.run_dir.file_name().unwrap().to_str().unwrap(), o.run_id);
        assert!(o.ok);
        assert_eq!(o.verify_passed, Some(true));
        assert_eq!(o.duration_ms, 2_000);
        assert_eq!(o.notes, ["provider=stub-lab-run-scripted", "wall=2s", "ok", "verify=pass (scripted)"]);
        let rec = lifecycle::read(&o.run_dir).unwrap();
        assert_eq!(rec.status, lifecycle::LifecycleStatus::Complete);
        assert!(o.run_dir.join("sandbox").is_dir(), "an empty per-run sandbox exists");
    }
    assert_eq!(lab.run("wn", 0).unwrap().len(), 1);
}

#[test]
#[serial_test::serial]
fn a_failed_dispatch_is_a_completed_run_with_an_error_note() {
    let lab = Lab::scripted(&["wf"]);
    script(Script { ok: false, verify: None, ..Default::default() });
    let o = lab.run("wf", 1).unwrap().remove(0);
    assert!(!o.ok);
    assert_eq!(o.verify_passed, None);
    assert_eq!(o.notes, ["provider=stub-lab-run-scripted", "wall=2s", "error: scripted error"]);
    assert_eq!(lifecycle::read(&o.run_dir).unwrap().status, lifecycle::LifecycleStatus::Complete);
}

/// Why: #2986.
#[test]
#[serial_test::serial]
fn a_provider_error_fails_the_run_and_the_batch_goes_on() {
    let lab = Lab::new(
        r#"{"default_profile":"fast","profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#,
        &[
            serde_json::json!({ "id": "we", "provider": SCRIPTED, "prompt": "hi" }),
            serde_json::json!({ "id": "wu", "provider": "no-such-provider", "prompt": "hi" }),
        ],
    );
    for (s, want) in [
        (Script { setup_err: true, ..Default::default() }, "scripted setup failure"),
        (Script { run_err: true, ..Default::default() }, "scripted run failure"),
    ] {
        script(s);
        let out = lab.run("we", 2).unwrap();
        assert_eq!(out.len(), 2, "both runs are attempted");
        for o in &out {
            assert!(!o.ok && !o.passed());
            assert_eq!(o.verify_passed, None);
            assert_eq!(o.provider_error.as_deref(), Some(want));
            assert_eq!(o.notes, [format!("provider={SCRIPTED}"), format!("error: {want}")]);
            let rec = lifecycle::read(&o.run_dir).unwrap();
            assert_eq!(rec.status, lifecycle::LifecycleStatus::Error);
            assert_eq!(rec.error.as_deref(), Some(want));
        }
        assert_eq!(exit_code(&out), 1);
    }
    let o = lab.run("wu", 1).unwrap().remove(0);
    let err = o.provider_error.unwrap();
    assert!(err.contains("unknown workload provider: \"no-such-provider\""), "{err}");
    assert_eq!(lifecycle::read(&o.run_dir).unwrap().status, lifecycle::LifecycleStatus::Error);
}

/// Why: #3777.
#[test]
#[serial_test::serial]
fn a_sandbox_that_cannot_be_prepared_fails_the_run_with_its_cause_and_the_batch_goes_on() {
    use std::os::unix::fs::PermissionsExt;
    let lab = Lab::scripted(&["wp"]);
    script(Script { ok: true, ..Default::default() });
    let src = lab.source_sandbox("wp");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("locked.txt"), "x").unwrap();
    fs::set_permissions(src.join("locked.txt"), fs::Permissions::from_mode(0o000)).unwrap();
    let out = lab.run("wp", 2).unwrap();
    assert_eq!(out.len(), 2, "both runs are attempted");
    for o in &out {
        let rec = lifecycle::read(&o.run_dir).unwrap();
        assert_eq!(rec.status, lifecycle::LifecycleStatus::Error);
        let error = rec.error.unwrap();
        assert!(error.contains("cow-cloning source sandbox"), "{error}");
        assert_eq!(o.provider_error.as_deref(), Some(error.as_str()));
    }
    assert_eq!(exit_code(&out), 1);
}

/// Why: #2462.
#[test]
#[serial_test::serial]
fn a_provider_error_under_a_signal_records_the_run_interrupted() {
    // It raises the process-wide interrupt flag. Why: #3100.
    darkmux_types::run_in_own_process!();
    let lab = Lab::scripted(&["wi"]);
    script(Script { run_err: true, ..Default::default() });
    darkmux_types::interrupt::raise_for_test();
    let err = lab.run("wi", 1).unwrap_err();
    darkmux_types::interrupt::reset_for_test();
    assert_eq!(err.to_string(), "scripted run failure");
    let root = darkmux_types::config_access::lab_dir();
    let dir = fs::read_dir(&root).unwrap().flatten().next().unwrap().path();
    assert_eq!(lifecycle::read(&dir).unwrap().status, lifecycle::LifecycleStatus::Interrupted);
}

/// The run's own bound raises the flag a signal does, but it is not the operator's stop. Why: #3158.
#[test]
#[serial_test::serial]
fn a_provider_error_under_the_runs_own_bound_is_an_error_not_an_operator_stop() {
    // It raises the process-wide interrupt flag.
    darkmux_types::run_in_own_process!();
    let lab = Lab::scripted(&["wb"]);
    script(Script { run_err: true, ..Default::default() });
    darkmux_types::interrupt::reset_for_test();
    darkmux_types::interrupt::mark_bound_exceeded();
    let out = lab.run("wb", 1);
    darkmux_types::interrupt::reset_for_test();
    let o = out.expect("a provider error that is no operator's stop fails the run, not the batch").remove(0);
    assert_eq!(lifecycle::read(&o.run_dir).unwrap().status, lifecycle::LifecycleStatus::Error);
}

#[test]
#[serial_test::serial]
fn the_run_clones_its_source_sandbox_and_records_its_provenance() {
    let lab = Lab::scripted(&["ws", "wempty"]);
    script(Script { ok: true, write_manifest: true, ..Default::default() });
    let src = lab.source_sandbox("ws");
    fs::create_dir_all(src.join(".git")).unwrap();
    fs::write(src.join("a.txt"), "baseline").unwrap();
    fs::write(src.join(".git").join("HEAD"), "x").unwrap();

    let o = lab.run("ws", 1).unwrap().remove(0);
    let sandbox = o.run_dir.join("sandbox");
    assert_eq!(fs::read_to_string(sandbox.join("a.txt")).unwrap(), "baseline");
    assert!(!sandbox.join(".git").exists(), "run-artifact dirs are pruned from the clone");
    let m = manifest(&o);
    assert_eq!(m["schema_version"], 4);
    assert_eq!(m["fixture"]["source_path"], src.canonicalize().unwrap().display().to_string());
    assert_eq!(m["fixture"]["baseline_hash"], hash_sandbox_dir(&sandbox).unwrap());

    let o = lab.run("wempty", 1).unwrap().remove(0);
    assert_eq!(fs::read_dir(o.run_dir.join("sandbox")).unwrap().count(), 0);
    let m = manifest(&o);
    assert!(m["fixture"]["source_path"].is_null() && m["fixture"]["baseline_hash"].is_null(), "{m}");
}

/// Why: #489.
#[test]
#[serial_test::serial]
fn a_missing_manifest_does_not_fail_the_run() {
    let lab = Lab::scripted(&["wm"]);
    script(Script { ok: true, write_manifest: false, ..Default::default() });
    let o = lab.run("wm", 1).unwrap().remove(0);
    assert!(o.ok);
    assert!(!o.run_dir.join("manifest.json").exists());
}

/// Why: #2833.
#[test]
#[serial_test::serial]
fn the_work_gate_overrides_the_raw_verify_and_fails_closed() {
    let lab = Lab::scripted(&["wg"]);
    let src = lab.source_sandbox("wg");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join(".fixture.json"), r#"{"name":"wg","baseline":{"test_count":"many"}}"#).unwrap();

    script(Script {
        ok: true,
        verify: Some(true),
        write_manifest: true,
        manifest_verify: Some(serde_json::json!({ "passed": true, "details": "raw" })),
        ..Default::default()
    });
    let o = lab.run("wg", 1).unwrap().remove(0);
    assert_eq!(o.verify_passed, Some(false), "the gate's forced failure wins: {:?}", o.notes);
    assert!(o.notes[3].starts_with("verify=fail (") && o.notes[3].contains("malformed"), "{:?}", o.notes);

    script(Script {
        ok: true,
        verify: Some(true),
        write_manifest: true,
        manifest_verify: Some(serde_json::json!(5)),
        ..Default::default()
    });
    let o = lab.run("wg", 1).unwrap().remove(0);
    assert_eq!(o.verify_passed, Some(false), "{:?}", o.notes);
    assert!(o.notes[3].starts_with("verify=fail (verify gate could not be applied: "), "{:?}", o.notes);
}

/// Why: #2833.
#[test]
#[serial_test::serial]
fn the_gate_and_the_outcome_take_what_the_provider_measured_of_the_models_work() {
    let lab = Lab::scripted(&["wc"]);
    let src = lab.source_sandbox("wc");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join(".fixture.json"), r#"{"name":"wc","baseline":{"test_count":1}}"#).unwrap();
    for (changed, want) in [(Some(false), "no work"), (Some(true), "passing-test count is unreadable"), (None, "could not be hashed")] {
        script(Script {
            ok: true,
            verify: Some(true),
            write_manifest: true,
            manifest_verify: Some(serde_json::json!({ "passed": true, "details": "raw" })),
            sandbox_changed: changed,
            ..Default::default()
        });
        let o = lab.run("wc", 1).unwrap().remove(0);
        assert_eq!((o.verify_passed, o.sandbox_changed), (Some(false), changed));
        let m = manifest(&o);
        assert!(m["verify"]["details"].as_str().unwrap().contains(want), "{m}");
        assert_eq!(m["verify"]["work_gate"]["sandbox_changed"], serde_json::json!(changed));
        assert_eq!(m["fixture"]["baseline_hash"], crate::lab::sandbox_hash::hash_fixture_dir(&src).unwrap());
    }
}

/// Why: #3039.
#[test]
#[serial_test::serial]
fn an_escalated_run_reads_as_an_escalation_on_every_lab_surface() {
    let lab = Lab::scripted(&["we"]);
    let src = lab.source_sandbox("we");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join(".fixture.json"), r#"{"name":"we","baseline":{"test_count":14}}"#).unwrap();
    script(Script {
        ok: false,
        escalation: Some("escalation_compaction_reread_loop".into()),
        verify: Some(true),
        write_manifest: true,
        manifest_verify: Some(serde_json::json!({ "passed": true, "details": "raw" })),
        ..Default::default()
    });
    let o = lab.run("we", 1).unwrap().remove(0);
    assert_eq!(o.escalation.as_deref(), Some("escalation_compaction_reread_loop"));
    assert_eq!(o.verify_passed, Some(false), "unfinished work is not credited: {:?}", o.notes);
    let joined = o.notes.join(" | ");
    assert!(joined.contains("escalated: escalation_compaction_reread_loop"), "{joined}");
    assert!(joined.contains("verify=fail (dispatch escalated"), "{joined}");
    assert!(!joined.contains("transport") && !joined.contains("error:"), "{joined}");
}

/// Why: #1004.
#[test]
#[serial_test::serial]
fn an_injected_context_is_prepended_to_the_prompt() {
    let lab = Lab::scripted(&["wc"]);
    script(Script { ok: true, ..Default::default() });
    let o = lab_run(RunOpts {
        workload_id: "wc".into(),
        profile_name: Some("fast".into()),
        runs: 1,
        config_path: Some(lab.profiles.clone()),
        quiet: false,
        loop_override: None,
        inject_context: Some("<ctx/>".into()),
        loop_caps: Vec::new(),
    })
    .unwrap()
    .remove(0);
    assert_eq!(fs::read_to_string(o.run_dir.join("prompt")).unwrap(), "<ctx/>\n\nhi");
}

/// Why: #3775.
#[test]
#[serial_test::serial]
fn a_run_changed_by_the_loop_verb_says_so_in_its_manifest() {
    let lab = Lab::scripted(&["wl"]);
    let run = |loop_override, inject_context: Option<&str>, loop_caps: &[&'static str]| {
        script(Script { ok: true, write_manifest: true, ..Default::default() });
        let o = lab_run(RunOpts {
            workload_id: "wl".into(),
            profile_name: None,
            runs: 1,
            config_path: Some(lab.profiles.clone()),
            quiet: true,
            loop_override,
            inject_context: inject_context.map(String::from),
            loop_caps: loop_caps.to_vec(),
        });
        RunManifest::read(&o.unwrap().remove(0).run_dir).unwrap().extras.get("loop_changes").cloned()
    };
    assert_eq!(run(None, None, &[]), None);
    assert_eq!(run(None, Some("  "), &[]), None, "a blank context is never spliced");
    assert_eq!(run(None, Some("<ctx/>"), &[]), Some(serde_json::json!(["injected context"])));
    let small = LoopCompactionOverride { context_window: Some(8000), ..Default::default() };
    assert_eq!(run(Some(small), Some("<ctx/>"), &["max-turns"]), Some(serde_json::json!(["injected context", "max-turns", "context-window"])));
    assert_eq!(run(None, None, &["max-turns", "timeout"]), Some(serde_json::json!(["max-turns", "timeout"])));
}

#[test]
#[serial_test::serial]
fn an_undefined_profile_is_refused_before_any_run() {
    let lab = Lab::scripted(&["wp"]);
    let err = lab_run(RunOpts {
        workload_id: "wp".into(),
        profile_name: Some("ghost".into()),
        runs: 1,
        config_path: Some(lab.profiles.clone()),
        quiet: true,
        loop_override: None,
        inject_context: None,
        loop_caps: Vec::new(),
    })
    .unwrap_err();
    assert!(err.to_string().contains("ghost"), "{err}");
    assert!(fs::read_dir(darkmux_types::config_access::lab_dir()).map(|d| d.count() == 0).unwrap_or(true));
}



/// Why: #365.
#[test]
fn envelope_warnings_print_once_per_distinct_picture() {
    let mut e = EnvelopeWarnings::default();
    let w = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(e.fresh(w(&["a"])), w(&["a"]));
    assert!(e.fresh(w(&["a"])).is_empty());
    assert_eq!(e.fresh(w(&["b"])), w(&["b"]));
    assert!(e.fresh(w(&[])).is_empty());
    assert_eq!(e.fresh(w(&["b"])), w(&["b"]));
}

/// Why: #2833.
#[test]
fn settle_verify_takes_the_gates_verdict_and_fails_closed_on_error() {
    let raw = || VerifyOutcome { passed: true, details: "raw".into() };
    let gate = |passed| crate::lab::verify_gate::WorkGateResult { passed, details: "gated".into(), tests_added: None };

    let mut v = raw();
    assert_eq!(settle_verify(Some(&mut v), Ok(None)), None);
    assert!(v.passed && v.details == "raw");

    let mut v = raw();
    assert_eq!(settle_verify(Some(&mut v), Ok(Some(gate(false)))), None);
    assert!(!v.passed && v.details == "gated");

    let mut v = raw();
    let w = settle_verify(Some(&mut v), Err(anyhow!("boom"))).unwrap();
    assert!(w.contains("boom") && w.contains("failing verify closed"), "{w}");
    assert!(!v.passed && v.details == "verify gate could not be applied: boom");

    assert!(settle_verify(None, Err(anyhow!("boom"))).is_some());
    assert_eq!(settle_verify(None, Ok(Some(gate(true)))), None);
}

#[test]
fn run_notes_name_an_unexplained_failure() {
    let r = RunResult {
        escalation: None,
        ok: false,
        duration_ms: 61_999,
        verify: Some(VerifyOutcome { passed: false, details: "2 failing".into() }),
        error: None,
        placement: None,
        sandbox_changed: None,
    };
    assert_eq!(run_notes("p", &r), ["provider=p", "wall=61s", "error: unknown", "verify=fail (2 failing)"]);
}

/// Why: #3678.
#[test]
#[serial_test::serial]
fn the_run_plan_selects_with_the_pinned_role() {
    let _state = darkmux_types::test_isolation::IsolatedState::new();
    let all = |v: f32| serde_json::json!({"code": v, "agentic_tool_use": v, "reasoning": v, "instruction_following": v});
    let registry: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
        "default_profile": "p",
        "profiles": {
            "p": {"models": [{"id": "qwen-35b", "n_ctx": 262000}]},
            "q": {"models": [
                {"id": "qwen-35b", "n_ctx": 262000, "capabilities": all(0.1)},
                {"id": "coder-30b", "n_ctx": 120000, "capabilities": all(1.0)}
            ]}
        },
        "internal": {"utility": {"id": "coder-30b", "n_ctx": 68000}}
    }))
    .unwrap();
    let builtin = darkmux_crew::dispatch::LabInputs::Builtin;
    let plan = run_plan(&registry, Some(&builtin), Some("coder"), "q");
    assert_eq!(plan.work.map(|(m, role)| (m.id, role)), Some(("coder-30b".to_string(), "coder".to_string())));
    assert_eq!(plan.utility.map(|u| u.id).as_deref(), Some("coder-30b"));
    assert!(run_plan(&registry, None, Some("coder"), "q").work.is_none());
    assert!(run_plan(&registry, Some(&builtin), None, "q").work.is_none());
}

fn default_model_check(profile: &darkmux_types::Profile, profile_name: &str) -> Vec<String> {
    use crate::lab::profile_check::{planned_models, DispatchPlan};
    envelope_check(&planned_models(profile, &DispatchPlan::default()), profile_name)
}

/// Why: #365.
#[test]
#[serial_test::serial]
fn a_failed_lms_ps_is_an_unverified_profile_warning() {
    let _lab = Lab::scripted(&[]);
    // SAFETY: serial; `Lab`'s drop restores the variable.
    unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/nonexistent/lms") };
    let profile: darkmux_types::Profile = serde_json::from_str(r#"{"models":[{"id":"m","n_ctx":1}]}"#).unwrap();
    let w = default_model_check(&profile, "fast");
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].starts_with("could not verify profile-load match: `lms ps` failed ("), "{w:?}");
    assert!(w[0].ends_with("this run's `profile=fast` tag is unverified. (#365)"), "{w:?}");
}

/// Why: #2986.
#[test]
#[serial_test::serial]
fn inspect_shows_an_errored_runs_recorded_error() {
    let lab = Lab::scripted(&["wx"]);
    script(Script { run_err: true, ..Default::default() });
    let o = lab.run("wx", 1).unwrap().remove(0);
    let report = crate::lab::inspect::lab_inspect(&o.run_id).unwrap();
    assert_eq!(report.run_id, o.run_id);
    assert_eq!(report.workload_id, "wx");
    assert!(report.verify.is_none());
    assert_eq!(
        report.notes,
        [
            "the run ended before its provider finished, so it has no manifest".to_string(),
            "status: error".to_string(),
            "error: scripted run failure".to_string(),
        ]
    );
    let bare = darkmux_types::config_access::lab_dir().join("wx-bare");
    fs::create_dir_all(&bare).unwrap();
    assert!(crate::lab::inspect::lab_inspect("wx-bare").is_err());
}

/// Why: #3039.
#[test]
fn an_escalated_run_is_counted_and_labeled_as_an_escalation_not_an_error() {
    let outcome = |escalation: Option<&str>| RunOutcome {
        run_id: "r".into(),
        run_dir: std::path::PathBuf::new(),
        ok: escalation.is_none(),
        verify_passed: None,
        sandbox_changed: None,
        duration_ms: 0,
        notes: vec![],
        provider_error: None,
        escalation: escalation.map(str::to_string),
    };
    assert_eq!(
        batch_summary(&[outcome(Some("escalation_compaction_reread_loop"))]),
        "1 run(s): 1 completed, 0 errored, 1 escalated"
    );
    let r = RunResult {
        escalation: Some("escalation_compaction_reread_loop".into()),
        ok: false,
        duration_ms: 232_000,
        verify: None,
        error: Some("runtime exit: dispatching to model".into()),
        placement: None,
        sandbox_changed: None,
    };
    let notes = run_notes("p", &r);
    assert_eq!(notes[2], "escalated: escalation_compaction_reread_loop");
    assert!(!notes.iter().any(|n| n.contains("error")), "{notes:?}");
    assert_eq!(exit_code(&[outcome(Some("escalation_compaction_reread_loop"))]), 1);
}

/// Why: #2986.
#[test]
fn the_batch_summary_counts_completed_and_errored_runs() {
    let o = |provider_error: Option<&str>| RunOutcome {
        run_id: "r".into(),
        run_dir: std::path::PathBuf::new(),
        ok: provider_error.is_none(),
        verify_passed: None,
        sandbox_changed: None,
        duration_ms: 0,
        notes: vec![],
        provider_error: provider_error.map(str::to_string),
        escalation: None,
    };
    assert_eq!(batch_summary(&[o(None), o(Some("boom")), o(None)]), "3 run(s): 2 completed, 1 errored");
    assert_eq!(batch_summary(&[o(None)]), "1 run(s): 1 completed, 0 errored");
}

/// Why: #316.
#[test]
#[serial_test::serial]
fn a_profile_with_nothing_on_lm_studio_is_not_checked_against_it() {
    let pm = darkmux_types::ProfileModel::hosted_for_test("m", Some(1), serde_json::json!({ "url": "http://127.0.0.1:9/v1" }));
    let profile = darkmux_types::Profile { models: vec![pm], ..Default::default() };
    let prev = std::env::var_os("DARKMUX_LMS_BIN");
    unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/nonexistent/lms") };
    let unmanaged = default_model_check(&profile, "p");
    let managed = default_model_check(&darkmux_types::Profile { models: vec![darkmux_types::ProfileModel { id: "m".into(), ..Default::default() }], ..Default::default() }, "p");
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
            None => std::env::remove_var("DARKMUX_LMS_BIN"),
        }
    }
    assert_eq!(unmanaged, Vec::<String>::new());
    assert!(managed.iter().any(|w| w.contains("could not verify")), "a managed profile still is: {managed:?}");
}

/// Why: #3397.
#[test]
#[serial_test::serial]
fn a_run_snapshots_each_models_hardware_when_it_starts() {
    let profiles = |hardware: &str| {
        format!(
            r#"{{"default_profile":"fast","profiles":{{"fast":{{"models":[{{"id":"model-a","n_ctx":32000}},{{"id":"flint","endpoint":"studio"}}]}}}},
                "endpoints":{{"studio":{{"url":"http://studio.local:8080/v1","hardware":"{hardware}"}}}}}}"#
        )
    };
    let docs = [serde_json::json!({ "id": "hw", "provider": SCRIPTED, "prompt": "hi" })];
    let lab = Lab::new(&profiles("unknown"), &docs);
    let edit = (std::path::PathBuf::from(&lab.profiles), profiles("submitting-machine"));
    script(Script { ok: true, write_manifest: true, rewrite: Some(edit), ..Default::default() });
    let o = lab.run("hw", 1).unwrap().remove(0);
    let snap = &manifest(&o)["model_hardware"];
    assert_eq!(snap[0], serde_json::json!({"model": "model-a", "from": "managed", "hardware": "submitting-machine"}), "{snap}");
    assert_eq!(
        snap[1],
        serde_json::json!({"model": "flint", "from": "endpoint", "hardware": "unknown", "endpoint": "studio"}),
        "the value when the run started, not the edit made while it ran: {snap}"
    );
    assert_eq!(manifest(&o)["manifest_schema_version"], serde_json::Value::Null, "the scripted provider stamps none");
}


/// Why: #3774.
#[test]
fn a_stopped_grading_fails_the_verdict_closed_and_hands_the_stop_back() {
    let tmp = TempDir::new().unwrap();
    let run_dir = tmp.path().join("run-7");
    fs::create_dir(&run_dir).unwrap();
    let (gate, stop) = grading_stop(Err(crate::lab::grade::Interrupted.into()), &run_dir);
    let stop = stop.expect("the stop is handed back");
    assert!(stop.downcast_ref::<crate::lab::grade::Interrupted>().is_some(), "{stop:#}");
    let mut verify = VerifyOutcome { passed: true, details: "raw ok".into() };
    assert_eq!(settle_verify(Some(&mut verify), gate), None, "a stop is no gate failure to warn about");
    assert!(!verify.passed, "the raw pass is never kept");
    let told = "could not be graded: interrupted while running the suite. To grade this run again: `darkmux lab grade run-7 --record`";
    assert_eq!(verify.details, told, "with no record, what the record would say");

    let recorded = serde_json::json!({"passed": false, "details": format!("exit 1; {told}"), "grade": {"passed": false, "checks": []}});
    for (verify, want) in [(recorded, format!("exit 1; {told}")), (serde_json::json!({"passed": true, "details": "raw ok"}), told.to_string())] {
        fs::write(run_dir.join("manifest.json"), serde_json::json!({"schema_version": 13, "run_id": "run-7", "verify": verify}).to_string()).unwrap();
        let (gate, _) = grading_stop(Err(crate::lab::grade::Interrupted.into()), &run_dir);
        assert_eq!(gate.unwrap().unwrap().details, want, "the terminal and the record say the same");
    }

    let (gate, stop) = grading_stop(Err(anyhow!("boom")), &run_dir);
    assert!(stop.is_none());
    assert_eq!(gate.unwrap_err().to_string(), "boom");
    let (gate, stop) = grading_stop(Ok(None), &run_dir);
    assert!(stop.is_none() && matches!(gate, Ok(None)));
}

/// Why: #3774.
#[test]
#[serial_test::serial]
fn a_run_its_grader_was_stopped_in_ends_interrupted_never_complete() {
    // It raises the process-wide interrupt flag.
    darkmux_types::run_in_own_process!();
    let tmp = TempDir::new().unwrap();
    let start = |name: &str| {
        let dir = tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        (lifecycle::RunLifecycle::start(&dir, name, "w", "p").unwrap(), dir)
    };
    let (lc, dir) = start("complete");
    assert!(end_run(lc, None, &dir).unwrap().is_none());
    assert_eq!(lifecycle::read(&dir).unwrap().status, lifecycle::LifecycleStatus::Complete);

    darkmux_types::interrupt::reset_for_test();
    darkmux_types::interrupt::mark_bound_exceeded();
    let (lc, dir) = start("bound");
    let failed = end_run(lc, Some(crate::lab::grade::Interrupted.into()), &dir);
    darkmux_types::interrupt::reset_for_test();
    assert!(failed.unwrap().is_some(), "the run's own bound fails the run, not the batch");
    assert_eq!(lifecycle::read(&dir).unwrap().status, lifecycle::LifecycleStatus::Error);

    darkmux_types::interrupt::raise_for_test();
    let (lc, dir) = start("stopped");
    let ended = end_run(lc, Some(crate::lab::grade::Interrupted.into()), &dir);
    darkmux_types::interrupt::reset_for_test();
    let err = ended.expect_err("an operator's stop ends the batch");
    assert!(err.downcast_ref::<crate::lab::grade::Interrupted>().is_some(), "{err:#}");
    let rec = lifecycle::read(&dir).unwrap();
    assert_eq!(rec.status, lifecycle::LifecycleStatus::Interrupted);
    assert_eq!(rec.error.as_deref(), Some("interrupted while running the suite"));
}

#[test]
#[serial_test::serial]
fn a_batch_on_a_linked_source_copies_it_and_a_dead_link_stops_before_the_provider() {
    let lab = Lab::scripted(&["wlink"]);
    script(Script { ok: true, write_manifest: true, ..Default::default() });
    let project = TempDir::new().unwrap();
    fs::create_dir_all(project.path().join(".git")).unwrap();
    fs::write(project.path().join(".git/HEAD"), "ref").unwrap();
    fs::write(project.path().join("a.txt"), "a").unwrap();
    let source = lab.source_sandbox("wlink");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(project.path(), &source).unwrap();

    for run in lab.run("wlink", 2).unwrap() {
        let sandbox = run.run_dir.join("sandbox");
        assert!(fs::symlink_metadata(&sandbox).unwrap().is_dir(), "the run's sandbox is the original");
        assert!(sandbox.join("a.txt").is_file() && !sandbox.join(".git").exists());
        fs::write(sandbox.join("a.txt"), "edited").unwrap();
    }
    assert_eq!(fs::read_to_string(project.path().join(".git/HEAD")).ok().as_deref(), Some("ref"));
    assert_eq!(fs::read_to_string(project.path().join("a.txt")).unwrap(), "a");

    drop(project);
    script(Script { ok: true, ..Default::default() });
    let err = lab.run("wlink", 1).unwrap().remove(0).provider_error.unwrap();
    assert!(err.contains("is a symlink"), "{err}");
    assert_eq!(SCRIPT_CALLS.load(std::sync::atomic::Ordering::SeqCst), 0, "the provider ran");
}

/// A `docker` on `PATH` whose `run` is the model at work: `work`, a shell script, sees `$SANDBOX`.
struct FakeDocker {
    dir: TempDir,
    prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl FakeDocker {
    fn set(work: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let version = env!("CARGO_PKG_VERSION");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> {log}\ncase \"$1\" in\n\
             version) echo 27.0.0 ;;\n\
             image) echo 'sha256:fake|{version}' ;;\n\
             run)\n\
             for a; do case \"$a\" in *:/workspace|*:/workspace:*) SANDBOX=${{a%%:/workspace*}} ;; esac; done\n\
             {work}\n\
             echo '{{\"result\":\"stop\",\"final_assistant\":\"ack\"}}' ;;\n\
             esac\n",
            log = dir.path().join("log").display(),
        );
        darkmux_types::test_isolation::publish_executable(dir.path(), "docker", &script);
        let path = std::env::var("PATH").unwrap_or_default();
        let vars = [
            ("PATH", format!("{}:{path}", dir.path().display())),
            ("DARKMUX_SANDBOX", "docker".to_string()),
            ("DARKMUX_TESTS_ON_HOST", "true".to_string()),
            ("TMPDIR", dir.path().display().to_string()),
        ];
        let prev = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
        // SAFETY: every caller holds `#[serial_test::serial]`.
        vars.iter().for_each(|(k, v)| unsafe { std::env::set_var(k, v) });
        Self { dir, prev }
    }
}

impl Drop for FakeDocker {
    fn drop(&mut self) {
        // SAFETY: every caller holds `#[serial_test::serial]`.
        self.prev.iter().for_each(|(k, v)| unsafe {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        });
    }
}

/// One real `coding-task` run of an eval, with no model: `work` sees the run's `$SANDBOX` and the eval's `$EVAL`.
fn coding_run_of_an_eval(work: &str) -> (RunOutcome, RunManifest) {
    let root = TempDir::new().unwrap();
    let eval = root.path().join("eval-fx");
    let write = |at: &str, text: &str| {
        fs::create_dir_all(eval.join(at).parent().unwrap()).unwrap();
        fs::write(eval.join(at), text).unwrap();
    };
    write(".fixture.json", r#"{"schema_version":"1.2","name":"x","satisfies":"x@1","eval_dir":"eval"}"#);
    write("a.txt", "one\n");
    write(".DS_Store", "\0\0\0\x01Bud1");
    write("eval/roles/fixer.json", r#"{"id":"fixer","description":"d","skills":[],"tool_palette":{"allow":["edit"],"deny":[]},"escalation_contract":"bail-with-explanation"}"#);
    write("eval/roles/fixer.md", "Fix it.");
    write("eval/workloads/task.md", "Say ack.");
    write("eval/workloads/start/seed.txt", "seeded");
    write("eval/workloads/x.json", r#"{"workload":{"id":"x","provider":"coding-task","role":"fixer","promptFile":"task.md",
        "sandboxSeed":"start","requires_fixture":"x@1","verify":{"grade":{"reply":{"asks":["Say ack."],"required":true},"scope":{"asks":["Say ack."],"append_only":[],"may_add":["seed.txt"]}}}}}"#);
    let port = ack_endpoint();
    let lab = Lab::new(
        &format!(
            r#"{{"default_profile":"stub","profiles":{{"stub":{{"models":[{{"id":"stub-model","n_ctx":32000,"endpoint":"stub"}}]}}}},
                "endpoints":{{"stub":{{"url":"http://127.0.0.1:{port}"}}}}}}"#
        ),
        &[],
    );
    let mut registry = crate::lab::registry::LabRegistry::default();
    registry.register(&eval, Some("x".into()), false).unwrap();
    registry.save(&crate::lab::registry::default_registry_path(&paths::resolve(ResolveScope::ForceUser))).unwrap();
    let docker = FakeDocker::set(&format!("EVAL='{}'\n{work}", eval.display()));
    let outcome = lab.run("x", 1).unwrap().remove(0);
    let said = || format!("{:?}\n{}", outcome.notes, fs::read_to_string(docker.dir.path().join("log")).unwrap_or_default());
    let manifest = RunManifest::read(&outcome.run_dir).unwrap_or_else(|e| panic!("{e:#}: {}", said()));
    assert!(outcome.ok, "{}", said());
    (outcome, manifest)
}

/// Why: #3775, #2833.
#[test]
#[serial_test::serial]
fn a_real_coding_run_records_what_it_read_and_whether_the_model_changed_anything() {
    use crate::lab::submit::sha256;
    let (idle, manifest) = coding_run_of_an_eval("");
    assert_eq!(idle.sandbox_changed, Some(false), "darkmux's own setup is not the model's work");
    let inputs = manifest.fixture.unwrap().extras["eval_inputs"].clone();
    let mut read: Vec<_> = inputs.as_object().unwrap().keys().cloned().collect();
    read.sort();
    assert_eq!(read, ["eval/roles/fixer.json", "eval/roles/fixer.md", "eval/workloads/start", "eval/workloads/task.md"]);
    assert_eq!(inputs["eval/workloads/task.md"], sha256::hex(b"Say ack."));
    assert_eq!(inputs["eval/roles/fixer.md"], sha256::hex(b"Fix it."));
    assert!(inputs["eval/workloads/start"].as_str().unwrap().starts_with("blake3:"));

    let (busy, _) = coding_run_of_an_eval("echo two > \"$SANDBOX/a.txt\"");
    assert_eq!(busy.sandbox_changed, Some(true), "{:?}", busy.notes);
}

/// Why: #3775.
#[test]
#[serial_test::serial]
fn an_eval_edited_while_the_model_works_does_not_grade_the_run() {
    let evidence = |m: &RunManifest| m.verify_report().unwrap().grade.as_ref().unwrap().checks.iter().map(|c| c.evidence.clone()).collect::<String>();
    let (kept, manifest) = coding_run_of_an_eval("");
    assert_eq!(kept.verify_passed, Some(true), "{:?}", evidence(&manifest));
    for edit in ["echo edited > \"$EVAL/a.txt\"", "mkdir \"$EVAL/node_modules\"; echo 1 > \"$EVAL/node_modules/a.js\"", "echo hint > \"$EVAL/.DS_Store\""] {
        let (edited, manifest) = coding_run_of_an_eval(edit);
        assert_eq!(edited.verify_passed, Some(false));
        assert!(evidence(&manifest).contains("the eval's folder changed while the run went on"), "{edit}: {}", evidence(&manifest));
    }
    let (browsed, manifest) = coding_run_of_an_eval("printf '\\0\\0\\0\\001Bud1moved' > \"$EVAL/.DS_Store\"");
    assert_eq!(browsed.verify_passed, Some(true), "the Finder's own file: {}", evidence(&manifest));
    let (noted, manifest) = coding_run_of_an_eval("echo n > \"$EVAL/eval/notes.md\"");
    assert_eq!(noted.verify_passed, Some(true), "the model never sees that folder: {}", evidence(&manifest));
    let (planted, manifest) = coding_run_of_an_eval("mkdir \"$SANDBOX/node_modules\"; echo 1 > \"$SANDBOX/node_modules/a.js\"");
    assert_eq!(planted.verify_passed, Some(false));
    assert!(evidence(&manifest).contains("added node_modules/a.js"), "the model's own: {}", evidence(&manifest));
}
