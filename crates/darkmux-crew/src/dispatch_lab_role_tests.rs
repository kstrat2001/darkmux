//! (#3363) A lab dispatch's system prompt is built only from pinned inputs, never the home folder.

use super::*;
use crate::dispatch::{LabInputs, RoleLayout};
use darkmux_flow::payload::RoleInputSource;
use serial_test::serial;
use tempfile::TempDir;

struct Env(Vec<(&'static str, Option<String>)>);

impl Env {
    fn set(vars: &[(&'static str, &std::path::Path)]) -> Self {
        let saved = vars.iter().map(|(k, _)| (*k, std::env::var(k).ok())).collect();
        for (k, v) in vars {
            unsafe { std::env::set_var(k, v) };
        }
        Env(saved)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            match v {
                Some(v) => unsafe { std::env::set_var(k, v) },
                None => unsafe { std::env::remove_var(k) },
            }
        }
    }
}

const ROLE: &str = "web-probe";
const STALE_HOME_MD: &str = "# web-probe\n\nSTALE-HOME-PROMPT: the 2026-10-24 copy left in the home folder.\n";
const PINNED_EVAL_MD: &str = "# web-probe\n\nPINNED-EVAL-PROMPT: the copy the eval's commit pins.\n";
const IDENTITY: &str = "OPERATOR-IDENTITY-3363";
const HOME_PREAMBLE: &str = "HOME-PREAMBLE-OVERRIDE-3363";

fn role_json(id: &str) -> String {
    serde_json::json!({
        "schema_version": "1.0",
        "id": id,
        "role_family": "specialist",
        "description": "probes a site",
        "tool_palette": {"allow": ["read"], "deny": []},
        "escalation_contract": "bail-with-explanation"
    })
    .to_string()
}

fn home_with_overrides() -> TempDir {
    let home = TempDir::new().unwrap();
    let roles = home.path().join("roles");
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join(format!("{ROLE}.json")), role_json(ROLE)).unwrap();
    std::fs::write(roles.join(format!("{ROLE}.md")), STALE_HOME_MD).unwrap();
    std::fs::write(home.path().join("identity.md"), IDENTITY).unwrap();
    std::fs::write(home.path().join(crate::loader::PREAMBLE_OVERRIDE_FILE), HOME_PREAMBLE).unwrap();
    home
}

fn eval_with_role(md: &str) -> TempDir {
    let eval = TempDir::new().unwrap();
    write_role(&eval.path().join("eval/roles"), md);
    eval
}

fn legacy_eval_with_root_role(md: &str) -> TempDir {
    let eval = TempDir::new().unwrap();
    write_role(&eval.path().join("roles"), md);
    eval
}

fn write_role(roles: &std::path::Path, md: &str) {
    std::fs::create_dir_all(roles).unwrap();
    std::fs::write(roles.join(format!("{ROLE}.json")), role_json(ROLE)).unwrap();
    std::fs::write(roles.join(format!("{ROLE}.md")), md).unwrap();
}

fn roles_of(eval: &TempDir) -> std::path::PathBuf {
    eval.path().join("eval/roles")
}

fn owned() -> RoleLayout {
    RoleLayout::Eval { eval_dir: "eval".into() }
}

fn legacy() -> RoleLayout {
    RoleLayout::Legacy { eval_dir: Some("eval".into()) }
}

fn load_owned(eval: &TempDir, role: &str) -> anyhow::Result<LabInputs> {
    LabInputs::for_fixture(eval.path(), &owned(), role)
}

fn probe_opts() -> DispatchOpts {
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
        role_id: String::new(),
        message: "probe".to_string(),
        session: crate::test_session("lab-role-3363"),
        timeout_seconds: 5,
        skip_preflight: true,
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

fn eval_inputs(eval: &TempDir) -> LabInputs {
    load_owned(eval, ROLE).expect("the eval carries its role")
}

/// Reaches prompt assembly and stops at model selection: the registry file does not exist.
fn opts(home: &TempDir, role: &str, lab_inputs: Option<LabInputs>) -> DispatchOpts {
    let mut o = probe_opts();
    o.role_id = role.to_string();
    o.config_path = Some(home.path().join("no-such-profiles-3363.json").display().to_string());
    o.lab_inputs = lab_inputs;
    o
}

fn env_for(home: &TempDir) -> Env {
    let env = Env::set(&[("DARKMUX_HOME", home.path())]);
    unsafe { std::env::remove_var("DARKMUX_IDENTITY_PATH") };
    env
}

fn dispatched_prompt(o: DispatchOpts) -> (Option<String>, String) {
    let mut err = String::new();
    let prompts = capture_system_prompts(|| {
        err = format!("{:#}", dispatch(o).expect_err("no registry: the dispatch stops at model selection"));
    });
    (prompts.last().cloned(), err)
}

#[test]
#[serial]
fn a_lab_dispatch_sends_the_evals_role_not_a_stale_copy_in_the_home_folder() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    let _env = env_for(&home);
    let lab = Some(eval_inputs(&eval));

    let (prompt, err) = dispatched_prompt(opts(&home, ROLE, lab.clone()));
    assert!(err.contains("model selection failed"), "the dispatch reaches the model, and no further: {err}");
    let prompt = prompt.expect("dispatch() assembled a system prompt");
    assert!(prompt.contains("PINNED-EVAL-PROMPT"), "the eval's role reaches the model: {prompt}");
    assert!(!prompt.contains("STALE-HOME-PROMPT"), "the home folder's copy never does: {prompt}");

    let (_, _, _, prov) = container_role(&opts(&home, ROLE, lab), false, &[], darkmux_sandbox::BackendKind::Docker).unwrap();
    let role = prov.role.expect("a lab dispatch records its role");
    assert_eq!(role.id, ROLE);
    assert_eq!(role.source, RoleInputSource::Eval);
    assert_eq!(role.md_sha256, darkmux_flow::sha256_hex(PINNED_EVAL_MD.as_bytes()), "the eval's md, as loaded");
    assert_eq!(role.json_sha256, darkmux_flow::sha256_hex(role_json(ROLE).as_bytes()));
    assert_eq!(
        role.preamble_sha256.as_deref(),
        Some(darkmux_flow::sha256_hex(crate::loader::AUTONOMOUS_DISPATCH_PREAMBLE.as_bytes()).as_str()),
        "a specialist gets darkmux's compiled-in preamble"
    );
}

#[test]
#[serial]
fn an_eval_that_lacks_the_role_is_refused_naming_the_file() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    std::fs::remove_file(roles_of(&eval).join(format!("{ROLE}.md"))).unwrap();
    let _env = env_for(&home);
    let err = format!("{:#}", load_owned(&eval, ROLE).unwrap_err());
    let missing = roles_of(&eval).join(format!("{ROLE}.md"));
    assert!(err.contains(&missing.display().to_string()), "names the missing file: {err}");
    assert!(err.contains("the eval must carry its roles"), "says what to do: {err}");
}

#[test]
#[serial]
fn a_lab_dispatch_of_another_role_than_the_loaded_one_is_refused() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    let _env = env_for(&home);
    let (prompt, err) = dispatched_prompt(opts(&home, "coder", Some(eval_inputs(&eval))));
    assert!(err.contains("loaded role `web-probe` from the eval, but this dispatch runs `coder`"), "{err}");
    assert_eq!(prompt, None);
}

#[test]
#[serial]
fn writes_into_the_sandbox_after_the_role_is_read_cannot_change_the_prompt() {
    let home = home_with_overrides();
    let sandbox = legacy_eval_with_root_role(PINNED_EVAL_MD);
    std::os::unix::fs::symlink("roles", sandbox.path().join("cfg")).unwrap();
    let _env = env_for(&home);
    let lab = LabInputs::for_fixture(sandbox.path(), &legacy(), ROLE).expect("the eval carries its role at its root");
    for (n, key) in [format!("roles/{ROLE}.md"), format!("Roles/{ROLE}.md"), format!("cfg/{ROLE}.md")].iter().enumerate() {
        // What the coding-task provider's setup does with a setupContent key.
        let evil = format!("# web-probe\n\nREPLACED-BY-SETUP-{n}\n");
        let target = sandbox.path().join(key);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, &evil).unwrap();
        // A case-sensitive filesystem (Linux CI) keeps `Roles/` apart; macOS folds it onto `roles/`.
        let folds_case = sandbox.path().join("ROLES").exists();
        if folds_case || !key.starts_with("Roles") {
            assert_eq!(std::fs::read_to_string(sandbox.path().join(format!("roles/{ROLE}.md"))).unwrap(), evil, "precondition: {key} reached roles/");
        }

        let mut o = opts(&home, ROLE, Some(lab.clone()));
        o.workdir = Some(sandbox.path().to_path_buf());
        let (prompt, _) = dispatched_prompt(o);
        let prompt = prompt.expect("dispatch() assembled a system prompt");
        assert!(prompt.contains("PINNED-EVAL-PROMPT") && !prompt.contains("REPLACED-BY-SETUP"), "{key}: {prompt}");
        let mut o = opts(&home, ROLE, Some(lab.clone()));
        o.workdir = Some(sandbox.path().to_path_buf());
        let (_, _, _, prov) = container_role(&o, false, &[], darkmux_sandbox::BackendKind::Docker).unwrap();
        assert_eq!(prov.role.unwrap().md_sha256, darkmux_flow::sha256_hex(PINNED_EVAL_MD.as_bytes()), "{key}");
    }
}

#[test]
#[serial]
fn an_eval_role_with_an_unknown_key_is_refused_like_any_role_manifest() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    let mut doc: serde_json::Value = serde_json::from_str(&role_json(ROLE)).unwrap();
    doc["tool_pallete"] = serde_json::json!({"allow": []});
    std::fs::write(roles_of(&eval).join(format!("{ROLE}.json")), doc.to_string()).unwrap();
    let _env = env_for(&home);

    let err = load_owned(&eval, ROLE).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("tool_pallete") && err.contains("tool_palette"), "names the key and the closest one: {err}");
}

#[test]
#[serial]
fn a_builtin_lab_dispatch_refuses_a_role_only_the_home_folder_has() {
    let home = home_with_overrides();
    let _env = env_for(&home);
    let err = crate::dispatch::check_lab_role(&LabInputs::Builtin, ROLE).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("`web-probe` is not one of darkmux's built-in roles"), "{err}");
    crate::dispatch::check_lab_role(&LabInputs::Builtin, "coder").expect("a built-in role is fine");
}

#[test]
#[serial]
fn a_builtin_lab_dispatch_leaves_out_identity_and_every_home_override() {
    let home = home_with_overrides();
    std::fs::write(home.path().join("roles/coder.md"), STALE_HOME_MD).unwrap();
    let _env = env_for(&home);

    let (prompt, _) = dispatched_prompt(opts(&home, "coder", Some(LabInputs::Builtin)));
    let prompt = prompt.expect("dispatch() assembled a system prompt");
    let builtin_md = crate::loader::BUILTIN_ROLE_PROMPTS.iter().find(|(id, _)| *id == "coder").unwrap().1;
    assert!(prompt.contains(builtin_md.trim_end()), "the compiled-in coder prompt");
    assert!(prompt.starts_with(crate::loader::AUTONOMOUS_DISPATCH_PREAMBLE.trim_end()), "the compiled-in preamble");
    assert!(!prompt.contains(IDENTITY), "no operator identity in a lab prompt: {prompt}");
    assert!(!prompt.contains(HOME_PREAMBLE), "no preamble override: {prompt}");
    assert!(!prompt.contains("STALE-HOME-PROMPT"), "no home role override: {prompt}");

    let (_, _, _, prov) = container_role(&opts(&home, "coder", Some(LabInputs::Builtin)), false, &[], darkmux_sandbox::BackendKind::Docker).unwrap();
    assert_eq!(prov.additions, darkmux_flow::payload::PromptAdditions::default(), "every addition off");
    assert_eq!(prov.role.expect("recorded").source, RoleInputSource::Builtin);
}

#[test]
#[serial]
fn a_lab_dispatch_gets_no_workspace_note() {
    let home = home_with_overrides();
    let _env = env_for(&home);
    let workdir = TempDir::new().unwrap();
    let split = [darkmux_types::workdir::SplitGitdir {
        checkout: workdir.path().to_path_buf(),
        target: workdir.path().join("../main/.git/worktrees/x"),
        kind: darkmux_types::workdir::GitdirPointerKind::Worktree,
        superproject: None,
    }];
    let mut o = opts(&home, "coder", Some(LabInputs::Builtin));
    o.workdir = Some(workdir.path().to_path_buf());
    let (_, prompt, _, prov) = container_role(&o, false, &split, darkmux_sandbox::BackendKind::Docker).unwrap();
    assert!(!prompt.contains("<workspace-note>"), "{prompt}");
    assert!(!prov.additions.workspace_notes);

    o.lab_inputs = None;
    let (_, prompt, _, prov) = container_role(&o, false, &split, darkmux_sandbox::BackendKind::Docker).unwrap();
    assert!(prompt.contains("<workspace-note>"), "a non-lab dispatch still gets it: {prompt}");
    assert!(prov.additions.workspace_notes, "and records it");
}

#[test]
#[serial]
fn a_non_lab_dispatch_still_gets_identity_and_the_home_overrides() {
    let home = home_with_overrides();
    let _env = env_for(&home);

    let (prompt, _) = dispatched_prompt(opts(&home, ROLE, None));
    let prompt = prompt.expect("dispatch() assembled a system prompt");
    assert_eq!(
        prompt,
        format!("{HOME_PREAMBLE}\n\n{STALE_HOME_MD}\n\n---\n\n## About the operator\n\n{IDENTITY}\n"),
        "byte for byte what a non-lab dispatch assembled before #3363"
    );

    let (_, _, _, prov) = container_role(&opts(&home, ROLE, None), false, &[], darkmux_sandbox::BackendKind::Docker).unwrap();
    assert!(prov.additions.identity && prov.additions.role_override && prov.additions.preamble_override);
    assert!(!prov.additions.workspace_notes);
    assert_eq!(prov.role, None, "only a lab dispatch records the role block");
}

#[test]
#[serial]
fn the_hosted_path_leaves_identity_out_of_a_lab_prompt() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    let _env = env_for(&home);
    let lab = opts(&home, ROLE, Some(eval_inputs(&eval)));
    let resolved = crate::role_inputs::resolve_role(&lab).unwrap().unwrap();
    let (prompt, prov) = hosted_system_prompt(&lab, &resolved, false).unwrap();
    assert!(prompt.contains("PINNED-EVAL-PROMPT") && !prompt.contains(IDENTITY) && !prompt.contains(HOME_PREAMBLE), "{prompt}");
    assert_eq!(prov.role.expect("recorded").md_sha256, darkmux_flow::sha256_hex(PINNED_EVAL_MD.as_bytes()));

    let plain = opts(&home, ROLE, None);
    let resolved = crate::role_inputs::resolve_role(&plain).unwrap().unwrap();
    let (prompt, prov) = hosted_system_prompt(&plain, &resolved, false).unwrap();
    assert!(prompt.contains("STALE-HOME-PROMPT") && prompt.contains(IDENTITY), "{prompt}");
    assert!(prov.additions.identity);
}

#[test]
#[serial]
fn the_local_single_shot_path_leaves_identity_out_of_a_lab_prompt() {
    let home = home_with_overrides();
    let _env = env_for(&home);
    let lab = opts(&home, "pr-reviewer", Some(LabInputs::Builtin));
    let resolved = crate::role_inputs::resolve_role(&lab).unwrap().unwrap();
    let (prompt, prov) = local_single_shot_system_prompt(&lab, &resolved).unwrap();
    assert!(!prompt.contains(IDENTITY), "{prompt}");
    assert!(!prov.additions.identity);

    let plain = opts(&home, "pr-reviewer", None);
    let resolved = crate::role_inputs::resolve_role(&plain).unwrap().unwrap();
    let (prompt, prov) = local_single_shot_system_prompt(&plain, &resolved).unwrap();
    assert!(prompt.contains(IDENTITY), "{prompt}");
    assert!(prov.additions.identity);
}

#[test]
fn the_start_record_carries_the_prompt_hash_the_additions_and_the_role() {
    let mut payload = DispatchStartPayload::default();
    let prov = crate::role_inputs::PromptProvenance {
        additions: darkmux_flow::payload::PromptAdditions { identity: true, ..Default::default() },
        role: None,
    };
    crate::role_inputs::stamp_prompt_inputs(&mut payload, "the system prompt", &prov);
    assert_eq!(payload.system_sha256.as_deref(), Some(darkmux_flow::sha256_hex(b"the system prompt").as_str()));
    assert_eq!(payload.prompt_additions, Some(prov.additions));
    assert_eq!(payload.role, None);
    let v = serde_json::to_value(&payload).unwrap();
    assert_eq!(v["prompt_additions"]["identity"], true);
    assert!(v.get("role").is_none(), "a non-lab record carries no role block");
}

#[test]
#[serial]
fn an_eval_role_whose_id_differs_from_its_file_name_is_refused() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    std::fs::write(roles_of(&eval).join(format!("{ROLE}.json")), role_json("another-role")).unwrap();
    let _env = env_for(&home);
    let err = load_owned(&eval, ROLE).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("declares id `another-role`, but the workload runs `web-probe`"), "{err}");
}

#[test]
#[serial]
fn a_utility_eval_role_gets_no_preamble_and_records_a_null_hash() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    let mut doc: serde_json::Value = serde_json::from_str(&role_json(ROLE)).unwrap();
    doc["role_family"] = serde_json::json!("utility");
    std::fs::write(roles_of(&eval).join(format!("{ROLE}.json")), doc.to_string()).unwrap();
    let _env = env_for(&home);

    let o = opts(&home, ROLE, Some(eval_inputs(&eval)));
    let (_, prompt, _, prov) = container_role(&o, false, &[], darkmux_sandbox::BackendKind::Docker).unwrap();
    assert_eq!(prompt, PINNED_EVAL_MD, "the eval's prompt alone, byte for byte");
    let role = prov.role.clone().expect("recorded");
    assert_eq!(role.preamble_sha256, None);
    let mut payload = DispatchStartPayload::default();
    crate::role_inputs::stamp_prompt_inputs(&mut payload, &prompt, &prov);
    let v = serde_json::to_value(&payload).unwrap();
    assert!(v["role"]["preamble_sha256"].is_null() && v["role"].get("preamble_sha256").is_some(), "{v}");
    assert_eq!(v["role"]["source"], "eval");
}

#[test]
#[serial]
fn the_container_start_payload_carries_the_hash_beside_system_chars() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    let _env = env_for(&home);
    let o = opts(&home, ROLE, Some(eval_inputs(&eval)));
    let (_, prompt, _, prov) = container_role(&o, false, &[], darkmux_sandbox::BackendKind::Docker).unwrap();
    let payload =
        dispatch_start_payload("img", "msg", &prompt, std::path::Path::new("/ws"), false, None, None, None, &[], &prov, darkmux_sandbox::BackendKind::Docker)
            .unwrap();
    assert_eq!(payload.system_chars, Some(prompt.chars().count() as u64));
    assert_eq!(payload.system_sha256, Some(darkmux_flow::sha256_hex(prompt.as_bytes())));
    assert_eq!(payload.prompt_additions, Some(darkmux_flow::payload::PromptAdditions::default()));
    assert_eq!(payload.role.expect("a lab dispatch's role block").md_sha256, darkmux_flow::sha256_hex(PINNED_EVAL_MD.as_bytes()));
}

#[test]
#[serial]
fn the_hosted_start_record_carries_the_prompt_hash_and_the_role() {
    let (base_url, _rx) = one_shot_http_mock(r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":2,"completion_tokens":1}}"#);
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let _env = Env::set(&[("DARKMUX_HOME", home.path()), ("DARKMUX_FLOWS_DIR", flows.path())]);
    unsafe { std::env::remove_var("DARKMUX_REDIS_URL") };
    let session = crate::test_session(&format!("hosted-prompt-inputs-{}", std::process::id()));
    let mut o = probe_opts();
    o.role_id = "pr-reviewer".to_string();
    o.session = session.clone();
    let prov = crate::role_inputs::PromptProvenance {
        additions: Default::default(),
        role: Some(darkmux_flow::payload::DispatchRoleInputs {
            id: "pr-reviewer".into(),
            source: RoleInputSource::Builtin,
            json_sha256: "j".into(),
            md_sha256: "m".into(),
            preamble_sha256: None,
            project: None,
            commit: None,
        }),
    };
    let pm = darkmux_types::ProfileModel::hosted_for_test("gpt-remote", None, serde_json::json!({"url": base_url}));
    let target = crate::target::target_for("p".into(), Default::default(), pm).unwrap();
    dispatch_unmanaged(&o, &darkmux_types::execution_id::ExecutionId::mint(), "the system prompt", &prov, &target, true)
        .expect("the mock answers");
    let records = drain_flow_records_for_session(flows.path(), &session);
    let start = records.iter().find(|r| r["action"] == "dispatch.start").expect("a start bookend");
    let p = &start["payload"];
    assert_eq!(p["system_sha256"], darkmux_flow::sha256_hex(b"the system prompt"), "{p}");
    assert_eq!(p["prompt_additions"]["identity"], false, "{p}");
    assert_eq!(p["role"]["source"], "builtin", "{p}");
}

#[test]
#[serial]
fn a_symlinked_eval_role_file_is_refused() {
    let home = home_with_overrides();
    let eval = TempDir::new().unwrap();
    let roles = roles_of(&eval);
    std::fs::create_dir_all(&roles).unwrap();
    for ext in ["json", "md"] {
        std::os::unix::fs::symlink(home.path().join(format!("roles/{ROLE}.{ext}")), roles.join(format!("{ROLE}.{ext}")))
            .unwrap();
    }
    let _env = env_for(&home);
    let err = format!("{:#}", load_owned(&eval, ROLE).unwrap_err());
    assert!(err.contains(&format!("roles/{ROLE}.json` is a symlink")), "{err}");
}

#[test]
#[serial]
fn a_symlinked_eval_roles_folder_is_refused() {
    let home = home_with_overrides();
    let eval = TempDir::new().unwrap();
    std::fs::create_dir_all(eval.path().join("eval")).unwrap();
    std::os::unix::fs::symlink(home.path().join("roles"), roles_of(&eval)).unwrap();
    let _env = env_for(&home);
    let err = load_owned(&eval, ROLE).unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("roles` is a symlink") && err.contains("real folder"), "{err}");
}

#[test]
#[serial]
fn the_recorded_lab_window_follows_the_evals_role_not_the_home_folders() {
    let home = home_with_overrides();
    let eval = eval_with_role(PINNED_EVAL_MD);
    let mut doc: serde_json::Value = serde_json::from_str(&role_json(ROLE)).unwrap();
    doc["skills"] = serde_json::json!(["coding"]);
    std::fs::write(roles_of(&eval).join(format!("{ROLE}.json")), doc.to_string()).unwrap();
    let pf = home.path().join("profiles-3363-window.json");
    std::fs::write(
        &pf,
        r#"{"profiles":{"mixed":{"default_model":"generalist","models":[
                {"id":"generalist","n_ctx":32000,"capabilities":{"reasoning":1.0}},
                {"id":"codestar","n_ctx":128000,"capabilities":{"code":1.0}}
            ]}},
            "default_profile":"mixed"}"#,
    )
    .unwrap();
    let _env = env_for(&home);
    let lab = eval_inputs(&eval);
    assert_eq!(dispatch_window(ROLE, Some("mixed"), pf.to_str(), true).unwrap(), Some(32_000), "precondition: the home role");
    assert_eq!(lab_dispatch_window(&lab, ROLE, Some("mixed"), pf.to_str()).unwrap(), Some(128_000));
}

#[test]
#[serial]
fn an_oversized_eval_role_file_is_refused() {
    let home = home_with_overrides();
    let eval = eval_with_role(&"x".repeat(darkmux_types::user_files::MAX_USER_FILE_BYTES as usize + 1));
    let _env = env_for(&home);
    let err = load_owned(&eval, ROLE).unwrap_err();
    assert!(format!("{err:#}").contains("byte cap for a role file"), "{err:#}");
}

fn builtin_md(id: &str) -> &'static str {
    crate::loader::BUILTIN_ROLE_PROMPTS.iter().find(|(r, _)| *r == id).unwrap().1
}

#[test]
#[serial]
fn a_legacy_eval_with_no_roles_runs_the_builtin_role_and_records_builtin() {
    let home = home_with_overrides();
    std::fs::write(home.path().join("roles/coder.md"), STALE_HOME_MD).unwrap();
    let eval = TempDir::new().unwrap();
    std::fs::create_dir_all(eval.path().join("eval/workloads")).unwrap();
    std::fs::create_dir_all(eval.path().join("src")).unwrap();
    let _env = env_for(&home);

    let lab = LabInputs::for_fixture(eval.path(), &legacy(), "coder").expect("a legacy eval runs the built-in coder");
    assert_eq!(lab, LabInputs::Builtin);
    assert_eq!(lab.source(), RoleInputSource::Builtin);
    let (prompt, _) = dispatched_prompt(opts(&home, "coder", Some(lab.clone())));
    let prompt = prompt.expect("dispatch() assembled a system prompt");
    assert!(prompt.contains(builtin_md("coder").trim_end()), "the compiled-in coder prompt");
    assert!(!prompt.contains("STALE-HOME-PROMPT"), "never the home folder's copy: {prompt}");
    let (_, _, _, prov) = container_role(&opts(&home, "coder", Some(lab)), false, &[], darkmux_sandbox::BackendKind::Docker).unwrap();
    let role = prov.role.expect("recorded");
    assert_eq!(role.source, RoleInputSource::Builtin);
    assert_eq!(role.md_sha256, darkmux_flow::sha256_hex(builtin_md("coder").as_bytes()));
}

#[test]
#[serial]
fn a_legacy_eval_with_root_roles_uses_them_and_records_legacy_root() {
    let home = home_with_overrides();
    let eval = legacy_eval_with_root_role(PINNED_EVAL_MD);
    let _env = env_for(&home);

    let lab = LabInputs::for_fixture(eval.path(), &legacy(), ROLE).expect("the root roles/ carries web-probe");
    assert_eq!(lab.source(), RoleInputSource::LegacyRoot);
    let (prompt, _) = dispatched_prompt(opts(&home, ROLE, Some(lab.clone())));
    let prompt = prompt.expect("dispatch() assembled a system prompt");
    assert!(prompt.contains("PINNED-EVAL-PROMPT") && !prompt.contains("STALE-HOME-PROMPT"), "{prompt}");
    let (_, prompt, _, prov) = container_role(&opts(&home, ROLE, Some(lab)), false, &[], darkmux_sandbox::BackendKind::Docker).unwrap();
    let role = prov.role.clone().expect("recorded");
    assert_eq!(role.source, RoleInputSource::LegacyRoot);
    assert_eq!(role.md_sha256, darkmux_flow::sha256_hex(PINNED_EVAL_MD.as_bytes()));
    let mut payload = DispatchStartPayload::default();
    crate::role_inputs::stamp_prompt_inputs(&mut payload, &prompt, &prov);
    assert_eq!(serde_json::to_value(&payload).unwrap()["role"]["source"], "legacy_root");
}

#[test]
#[serial]
fn a_legacy_eval_naming_a_role_neither_at_its_root_nor_built_in_is_refused() {
    let home = home_with_overrides();
    let eval = TempDir::new().unwrap();
    std::fs::create_dir_all(eval.path().join("eval/workloads")).unwrap();
    let _env = env_for(&home);
    let err = format!("{:#}", LabInputs::for_fixture(eval.path(), &legacy(), ROLE).unwrap_err());
    assert!(err.contains("`web-probe`") && err.contains("not one of darkmux's built-in roles"), "names the role: {err}");
    assert!(err.contains("roles/web-probe.json"), "says where the eval could carry it: {err}");
}

#[test]
#[serial]
fn a_schema_1_2_eval_without_eval_roles_is_refused_with_no_fallback() {
    let home = home_with_overrides();
    let _env = env_for(&home);
    let eval = legacy_eval_with_root_role(PINNED_EVAL_MD);
    std::fs::create_dir_all(eval.path().join("eval")).unwrap();
    let err = format!("{:#}", load_owned(&eval, ROLE).unwrap_err());
    assert!(err.contains(&roles_of(&eval).join(format!("{ROLE}.json")).display().to_string()), "names eval/roles: {err}");
    assert!(err.contains("the eval must carry its roles"), "{err}");
    let err = format!("{:#}", load_owned(&eval, "coder").unwrap_err());
    assert!(err.contains("eval/roles/coder.json is missing"), "the built-in coder is no fallback: {err}");
}

#[test]
#[serial]
fn a_schema_1_2_eval_whose_eval_dir_is_a_symlink_is_refused() {
    let home = home_with_overrides();
    let elsewhere = eval_with_role(PINNED_EVAL_MD);
    let eval = TempDir::new().unwrap();
    std::os::unix::fs::symlink(elsewhere.path().join("eval"), eval.path().join("eval")).unwrap();
    let _env = env_for(&home);
    let err = format!("{:#}", load_owned(&eval, ROLE).unwrap_err());
    assert!(err.contains("eval` is a symlink") && err.contains("real folder"), "{err}");
}

#[test]
#[serial]
fn a_legacy_eval_whose_root_roles_is_a_symlink_is_refused() {
    let home = home_with_overrides();
    let eval = TempDir::new().unwrap();
    std::os::unix::fs::symlink(home.path().join("roles"), eval.path().join("roles")).unwrap();
    let _env = env_for(&home);
    let err = format!("{:#}", LabInputs::for_fixture(eval.path(), &legacy(), ROLE).unwrap_err());
    assert!(err.contains("roles` is a symlink") && err.contains("real folder"), "{err}");
}

#[test]
#[serial]
fn a_legacy_eval_carrying_eval_roles_is_refused_naming_schema_1_2() {
    let home = home_with_overrides();
    let eval = TempDir::new().unwrap();
    let roles = roles_of(&eval);
    std::fs::create_dir_all(&roles).unwrap();
    std::fs::write(roles.join("coder.json"), role_json("coder")).unwrap();
    std::fs::write(roles.join("coder.md"), PINNED_EVAL_MD).unwrap();
    let _env = env_for(&home);
    let err = format!("{:#}", LabInputs::for_fixture(eval.path(), &legacy(), "coder").unwrap_err());
    assert!(err.contains("would never read them") && err.contains("\"schema_version\": \"1.2\""), "names the fix: {err}");
}

fn write_files(dir: &std::path::Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(dir).unwrap();
    for (name, text) in files {
        std::fs::write(dir.join(name), text).unwrap();
    }
}

#[test]
#[serial]
fn a_legacy_eval_with_only_a_root_role_md_is_refused_not_run_built_in() {
    let home = home_with_overrides();
    let eval = TempDir::new().unwrap();
    write_files(&eval.path().join("roles"), &[("coder.md", PINNED_EVAL_MD)]);
    let _env = env_for(&home);
    let err = format!("{:#}", LabInputs::for_fixture(eval.path(), &legacy(), "coder").unwrap_err());
    assert!(err.contains("roles/coder.json is missing"), "{err}");
}

#[test]
#[serial]
fn a_legacy_eval_with_only_an_eval_roles_md_is_refused_naming_schema_1_2() {
    let home = home_with_overrides();
    let eval = TempDir::new().unwrap();
    write_files(&roles_of(&eval), &[("coder.md", PINNED_EVAL_MD)]);
    let _env = env_for(&home);
    let err = format!("{:#}", LabInputs::for_fixture(eval.path(), &legacy(), "coder").unwrap_err());
    assert!(err.contains("would never read them"), "{err}");
}

#[test]
#[serial]
fn a_legacy_eval_whose_root_roles_links_to_a_folder_without_the_role_is_refused() {
    let home = home_with_overrides();
    let elsewhere = TempDir::new().unwrap();
    let eval = TempDir::new().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), eval.path().join("roles")).unwrap();
    let _env = env_for(&home);
    let err = format!("{:#}", LabInputs::for_fixture(eval.path(), &legacy(), "coder").unwrap_err());
    assert!(err.contains("roles` is a symlink"), "{err}");
}

#[test]
#[serial]
fn a_legacy_root_roles_folder_is_matched_case_exactly() {
    let home = home_with_overrides();
    let eval = TempDir::new().unwrap();
    write_files(&eval.path().join("ROLES"), &[("coder.json", &role_json("coder")), ("coder.md", PINNED_EVAL_MD)]);
    let _env = env_for(&home);
    assert_eq!(LabInputs::for_fixture(eval.path(), &legacy(), "coder").unwrap(), LabInputs::Builtin);
}

#[test]
#[serial]
fn a_schema_1_2_evals_role_path_is_matched_case_exactly() {
    let home = home_with_overrides();
    let _env = env_for(&home);
    let json = role_json(ROLE);
    let cases: [(&str, [(&str, &str); 2]); 3] = [
        ("eval/ROLES", [("web-probe.json", &json), ("web-probe.md", PINNED_EVAL_MD)]),
        ("eval/roles", [("web-probe.json", &json), ("Web-Probe.md", PINNED_EVAL_MD)]),
        ("Eval/roles", [("web-probe.json", &json), ("web-probe.md", PINNED_EVAL_MD)]),
    ];
    for (dir, files) in cases {
        let eval = TempDir::new().unwrap();
        write_files(&eval.path().join(dir), &files);
        let err = format!("{:#}", load_owned(&eval, ROLE).expect_err(dir));
        assert!(err.contains("is missing"), "{dir}: {err}");
    }
}

fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A project folder named `desk` whose commit holds `market-analyst`, extending the built-in `advisor`.
fn desk_project(md: &str) -> (TempDir, std::path::PathBuf, String) {
    let holder = TempDir::new().unwrap();
    let desk = holder.path().join("desk");
    let roles = desk.join(".darkmux/roles");
    std::fs::create_dir_all(&roles).unwrap();
    let manifest = serde_json::json!({"id": "market-analyst", "description": "reads the market", "extends": "advisor"});
    std::fs::write(roles.join("market-analyst.json"), manifest.to_string()).unwrap();
    std::fs::write(roles.join("market-analyst.md"), md).unwrap();
    git_in(&desk, &["init", "-q"]);
    git_in(&desk, &["add", "-A"]);
    git_in(&desk, &["commit", "-qm", "desk"]);
    let head = git_in(&desk, &["rev-parse", "HEAD"]);
    (holder, desk, head)
}

#[test]
#[serial]
fn a_project_role_runs_its_committed_prompt_over_its_base_and_records_where_it_came_from() {
    let home = home_with_overrides();
    let _env = Env::set(&[("DARKMUX_HOME", home.path())]);
    let (_holder, desk, head) = desk_project("COMMITTED-DESK-PROMPT");
    std::fs::write(desk.join(".darkmux/roles/market-analyst.md"), "EDITED-IN-THE-WORK-COPY").unwrap();
    let mut o = probe_opts();
    o.role_id = "market-analyst".to_string();
    o.workdir = Some(desk.clone());
    o.project_role_commit = Some(head.clone());
    let resolved = crate::role_inputs::resolve_role(&o).unwrap().expect("the project role");
    assert_eq!(resolved.role.id, "market-analyst");
    assert!(resolved.role.tool_palette.allow.is_empty() && !resolved.role.tool_palette.deny.is_empty(), "the base's palette");
    let (prompt, prov) = resolved.role_and_preamble("").unwrap();
    assert!(prompt.contains("COMMITTED-DESK-PROMPT") && !prompt.contains("EDITED-IN-THE-WORK-COPY"), "{prompt}");
    assert!(prompt.contains(HOME_PREAMBLE), "a project role is not a lab run: the operator's preamble stands");
    let role = prov.role.expect("a project role is recorded");
    assert_eq!(role.source, RoleInputSource::Project);
    assert_eq!((role.project.as_deref(), role.commit.as_deref()), (Some("desk"), Some(head.as_str())));
    assert_eq!(role.md_sha256, darkmux_flow::sha256_hex(b"COMMITTED-DESK-PROMPT"));
}

#[test]
#[serial]
fn a_project_role_without_its_project_or_in_a_lab_run_is_refused() {
    let home = home_with_overrides();
    let _env = Env::set(&[("DARKMUX_HOME", home.path())]);
    let (_holder, desk, head) = desk_project("P");
    let mut o = probe_opts();
    o.role_id = "market-analyst".to_string();
    o.project_role_commit = Some(head);
    let err = crate::role_inputs::resolve_role(&o).unwrap_err().to_string();
    assert!(err.contains("--workdir"), "{err}");
    o.workdir = Some(desk);
    o.lab_inputs = Some(LabInputs::Builtin);
    assert!(crate::role_inputs::resolve_role(&o).unwrap_err().to_string().contains("lab run"));
}
