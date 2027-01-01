//! Only dry runs launch here; the checks run before the `--dry-run` short-circuit, so a real launch reaches them. Why: #3656.

use super::*;
use darkmux_types::test_isolation::IsolatedState;

fn shipped(file: &str) -> MissionConfig {
    let raw = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("templates/builtin/mission-configs")
            .join(file),
    )
    .expect("the config is shipped");
    serde_json::from_str(&raw).expect("parses")
}

fn strings(params: &[&str]) -> Vec<String> {
    params.iter().map(|p| p.to_string()).collect()
}

/// An isolated home with no reachable model server, so a dry run cannot touch real state.
struct DryRunEnv {
    _state: IsolatedState,
    stub: tempfile::TempDir,
    prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl DryRunEnv {
    fn new() -> Self {
        let state = IsolatedState::new();
        let stub = tempfile::TempDir::new().unwrap();
        let lms = stub.path().join("lms");
        std::fs::write(&lms, "#!/bin/sh\nexit 1\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&lms, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut env = Self {
            _state: state,
            stub,
            prev: Vec::new(),
        };
        env.set("DARKMUX_LMS_BIN", lms.into_os_string());
        env.set("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:9".into());
        env
    }

    fn set(&mut self, var: &'static str, value: std::ffi::OsString) {
        self.prev.push((var, std::env::var_os(var)));
        // SAFETY: every caller holds #[serial_test::serial].
        unsafe { std::env::set_var(var, value) };
    }

    fn minted_nothing(&self) -> bool {
        let dir = crew::loader::missions_dir();
        std::fs::read_dir(&dir).map(|rd| rd.count() == 0).unwrap_or(true)
    }
}

impl Drop for DryRunEnv {
    fn drop(&mut self) {
        for (var, prev) in self.prev.drain(..).rev() {
            // SAFETY: as in `set`.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(var, v),
                    None => std::env::remove_var(var),
                }
            }
        }
        let _ = &self.stub;
    }
}

fn coder_phase_dry_run(extra: &[&str]) -> Result<i32> {
    let mut params = strings(&[
        "workdir=/tmp/darkmux-dry-run-only",
        "branch=feature/x",
        "base=main",
        "task=Fix the failing test in src/lib.rs",
        "dry_run=true",
    ]);
    params.extend(strings(extra));
    launch("coder-phase", None, &params, None)
}

/// No coder step: `task` here is the config author's own input.
fn non_coder_config(id: &str, command: &str) -> MissionConfig {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "name": id,
        "inputs": [{ "name": "task", "required": false }],
        "phases": [{ "id": "p", "tasks": [{ "id": "t", "description": "d", "steps": [
            { "id": "s", "kind": "procedural.shell", "config": { "command": command } }
        ]}]}],
    }))
    .unwrap()
}

fn write_user_config(config: &MissionConfig) {
    let dir = crew::loader::mission_configs_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{}.json", config.id)), serde_json::to_string(config).unwrap()).unwrap();
}

/// A copy saved before the built-in had `task`.
fn copy_without_task_input() -> MissionConfig {
    let mut config = shipped("coder-phase.json");
    config.inputs.retain(|i| i.name != "task");
    config
}

fn worktree_inputs() -> BTreeMap<String, serde_json::Value> {
    ["workdir", "branch", "base"].map(|name| (name.to_string(), serde_json::json!("x"))).into()
}


#[test]
#[serial_test::serial]
fn an_unknown_role_override_is_refused_before_a_dry_run_naming_the_closest_role() {
    let env = DryRunEnv::new();
    let err = coder_phase_dry_run(&["role=codr"])
        .expect_err("an unknown role is refused")
        .to_string();
    assert!(err.contains("`role=codr` names no role"), "{err}");
    assert!(err.contains("the closest is `coder`"), "{err}");
    assert!(err.contains("darkmux role list"), "{err}");
    assert!(env.minted_nothing());
}

#[test]
#[serial_test::serial]
fn a_role_override_far_from_every_role_is_refused_too() {
    let _env = DryRunEnv::new();
    let err = coder_phase_dry_run(&["role=no-such-role"])
        .expect_err("refused")
        .to_string();
    assert!(err.contains("`role=no-such-role` names no role"), "{err}");
}

#[test]
#[serial_test::serial]
fn a_valid_role_override_is_what_the_dry_run_graph_shows() {
    let _env = DryRunEnv::new();
    let _ = take_last_dry_run_report();
    assert_eq!(
        coder_phase_dry_run(&["role=test-designer"]).expect("a known role launches"),
        0
    );
    let report = take_last_dry_run_report().expect("a dry run prints its plan");
    assert!(report.contains("role=test-designer"), "{report}");
    assert!(
        !report.contains("role=coder"),
        "the overridden default must not show: {report}"
    );
}

#[test]
#[serial_test::serial]
fn without_an_override_the_dry_run_graph_shows_the_documents_role() {
    let _env = DryRunEnv::new();
    let _ = take_last_dry_run_report();
    assert_eq!(coder_phase_dry_run(&[]).expect("launches"), 0);
    let report = take_last_dry_run_report().expect("a dry run prints its plan");
    assert!(report.contains("role=coder"), "{report}");
}

#[test]
fn the_role_check_names_the_closest_known_role_and_passes_a_known_one() {
    let config = shipped("coder-phase.json");
    let known = vec!["coder".to_string(), "test-designer".to_string()];
    let with_role = |r: &str| BTreeMap::from([("role".to_string(), serde_json::json!(r))]);
    assert!(refuse_unknown_role_override(&config, &with_role("coder"), &known).is_ok());
    assert!(
        refuse_unknown_role_override(&config, &BTreeMap::new(), &known).is_ok(),
        "no override, nothing to check"
    );
    let err = refuse_unknown_role_override(&config, &with_role("test-desinger"), &known)
        .unwrap_err()
        .to_string();
    assert!(err.contains("the closest is `test-designer`"), "{err}");
    let review = shipped("review.json");
    assert!(
        refuse_unknown_role_override(&review, &with_role("anything"), &known).is_ok(),
        "only a coder-phase graph reads `role`"
    );
}


#[test]
fn a_rules_input_that_is_not_a_string_is_refused_naming_the_accepted_shape() {
    let config = shipped("review.json");
    let dir = tempfile::TempDir::new().unwrap();
    let input = dir.path().join("in.json");
    std::fs::write(&input, r#"{"rules":["no-such"],"diff_file":"d.diff"}"#).unwrap();
    let err = resolve_inputs(&config, Some(&input), &[])
        .expect_err("an array is refused")
        .to_string();
    assert!(err.contains("input `rules`"), "{err}");
    assert!(err.contains("a JSON array"), "names the type it got: {err}");
    assert!(err.contains("comma-separated"), "names the accepted shape: {err}");
    assert!(!err.contains("no-such"), "never quotes the value: {err}");
}

#[test]
fn every_input_the_launcher_reads_as_text_refuses_a_non_string() {
    let config = shipped("coder-phase.json");
    for name in launcher_inputs(LAUNCHER_STRING_INPUTS, &config) {
        let collected = BTreeMap::from([(name.to_string(), serde_json::json!(7))]);
        let err = refuse_non_string_inputs(&config, &collected)
            .expect_err(name)
            .to_string();
        assert!(
            err.contains(&format!("input `{name}`")) && err.contains("a JSON number"),
            "{err}"
        );
    }
    let fine = BTreeMap::from([("rules".to_string(), serde_json::json!("a,b"))]);
    assert!(refuse_non_string_inputs(&config, &fine).is_ok());
}


#[test]
fn an_undeclared_param_is_refused_naming_the_closest_declared_input() {
    let config = shipped("review.json");
    let err = resolve_inputs(&config, None, &strings(&["diff_file=d.diff", "rulez=test-gap"]))
        .expect_err("an undeclared key is refused")
        .to_string();
    assert!(
        err.contains("input `rulez` is not declared by config \"review\""),
        "{err}"
    );
    assert!(err.contains("the closest is `rules`"), "{err}");
    assert!(err.contains("Declared inputs:"), "{err}");
}

#[test]
fn an_undeclared_param_on_a_config_with_no_inputs_says_it_takes_none() {
    let config: MissionConfig =
        serde_json::from_value(serde_json::json!({ "id": "bare", "name": "bare", "phases": [] })).unwrap();
    let err = resolve_inputs(&config, None, &strings(&["zzz=1"]))
        .expect_err("refused")
        .to_string();
    assert!(err.contains("input `zzz` is not declared"), "{err}");
    assert!(err.contains("declares no inputs"), "{err}");
}

#[test]
fn the_launchers_own_flags_are_never_refused_as_undeclared() {
    let config = shipped("coder-phase.json");
    let params = strings(&["workdir=w", "branch=b", "base=main", "dry_run=true", "force=true"]);
    assert!(resolve_inputs(&config, None, &params).is_ok());
}

/// Why: #3809.
#[test]
fn a_supplied_mission_id_is_dropped_with_a_warning() {
    let config = shipped("coder-phase.json");
    let params = strings(&["workdir=w", "branch=b", "base=main", "mission_id=first-mission"]);
    let resolved = resolve_inputs(&config, None, &params).unwrap();
    assert!(!resolved.collected.contains_key("mission_id"), "{:?}", resolved.collected);
    let said = launcher_owned_warnings(&config, &resolved.operator_supplied);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("`mission_id`") && said[0].contains("ignored"), "{said:?}");
    let without = resolve_inputs(&config, None, &params[..3]).unwrap();
    assert!(launcher_owned_warnings(&config, &without.operator_supplied).is_empty());
}

#[test]
fn args_is_accepted_only_by_a_config_that_reads_it() {
    let takes: MissionConfig = serde_json::from_value(serde_json::json!({
        "id": "panel", "name": "panel",
        "phases": [{ "id": "p", "tasks": [{ "id": "t", "reads": ["__panel_args__"],
            "steps": [{ "id": "s", "kind": "procedural.noop" }] }] }]
    }))
    .unwrap();
    assert!(resolve_inputs(&takes, None, &strings(&["args=42"])).is_ok());
    let bare: MissionConfig =
        serde_json::from_value(serde_json::json!({ "id": "bare", "name": "bare", "phases": [] })).unwrap();
    let err = resolve_inputs(&bare, None, &strings(&["args=42"]))
        .expect_err("refused")
        .to_string();
    assert!(err.contains("input `args` is not declared"), "{err}");
    let mut audited = bare.clone();
    audited.cmd = Some("pr-merge".to_string());
    assert!(
        resolve_inputs(&audited, None, &strings(&["args=42"])).is_ok(),
        "a `cmd` config's audit reads `args`"
    );
}

#[test]
#[serial_test::serial]
fn an_undeclared_param_refuses_a_dry_run_and_mints_nothing() {
    let env = DryRunEnv::new();
    let err = coder_phase_dry_run(&["rolez=coder"]).expect_err("refused").to_string();
    assert!(
        err.contains("input `rolez` is not declared") && err.contains("the closest is `role`"),
        "{err}"
    );
    assert!(env.minted_nothing());
}


#[test]
#[serial_test::serial]
fn an_unknown_mod_seat_profile_names_the_closest_defined_profile() {
    let env = DryRunEnv::new();
    let dir = tempfile::TempDir::new().unwrap();
    let reg = dir.path().join("profiles.json");
    std::fs::write(&reg, r#"{"profiles":{"deep":{"models":[{"id":"m","n_ctx":1}]}}}"#).unwrap();
    let diff = dir.path().join("d.diff");
    std::fs::write(&diff, "").unwrap();
    // SAFETY: serial.
    unsafe { std::env::set_var("DARKMUX_PROFILES", &reg) };
    let params = vec![
        format!("diff_file={}", diff.display()),
        "mod_seat_profile=deeep".to_string(),
        "dry_run=true".to_string(),
    ];
    let err = launch("review", None, &params, None).expect_err("refused").to_string();
    assert!(err.contains("names no profile in the registry"), "{err}");
    assert!(err.contains("the closest is `deep`"), "{err}");
    assert!(env.minted_nothing());
}

/// Why: #3656.
#[test]
fn the_gates_review_rerun_command_names_only_declared_inputs() {
    let review = shipped("review.json");
    let line = review_rerun_command(std::path::Path::new("/wt/x"));
    let keys: Vec<&str> =
        line.split("--param ").skip(1).filter_map(|p| p.split_once('=').map(|(k, _)| k)).collect();
    assert!(!keys.is_empty(), "{line}");
    for key in keys {
        assert!(review.inputs.iter().any(|i| i.name == key), "`{key}` is not a `review` input: {line}");
    }
    assert!(line.contains("/wt/x"), "{line}");
}

#[test]
fn json_type_phrase_names_every_json_type() {
    for (value, phrase) in [
        (serde_json::json!(null), "JSON null"),
        (serde_json::json!(true), "a JSON boolean"),
        (serde_json::json!(1), "a JSON number"),
        (serde_json::json!("s"), "a JSON string"),
        (serde_json::json!([1]), "a JSON array"),
        (serde_json::json!({ "k": 1 }), "a JSON object"),
    ] {
        assert_eq!(json_type_phrase(&value), phrase, "{value}");
    }
}

#[test]
fn builtin_coder_phase_description_matches_shipped_config() {
    let config = shipped("coder-phase.json");
    assert_eq!(
        config.phases[0].description.as_deref(),
        Some(BUILTIN_CODER_PHASE_DESCRIPTION)
    );
}

#[test]
#[serial_test::serial]
fn coder_phase_without_task_or_source_input_is_refused_before_minting() {
    let env = DryRunEnv::new();
    let params = strings(&[
        "workdir=/tmp/darkmux-dry-run-only",
        "branch=feature/x",
        "base=main",
        "dry_run=true",
    ]);
    let err = launch("coder-phase", None, &params, None)
        .expect_err("built-in coder-phase with no task or source_input must be refused")
        .to_string();
    assert!(err.contains("--param task="), "must say how to supply a task: {err}");
    assert!(err.contains("source_input"), "must mention source_input: {err}");
    assert!(env.minted_nothing());

    let blank = strings(&[
        "workdir=/tmp/darkmux-dry-run-only",
        "branch=feature/x",
        "base=main",
        "task=   ",
        "dry_run=true",
    ]);
    assert!(
        launch("coder-phase", None, &blank, None).is_err(),
        "whitespace-only task must also be refused"
    );
    assert!(env.minted_nothing());
}

#[test]
fn coder_phase_copy_with_custom_description_or_source_input_passes_precheck() {
    let base_collected = BTreeMap::from([
        ("workdir".to_string(), serde_json::json!("/tmp/wt")),
        ("branch".to_string(), serde_json::json!("feature/x")),
        ("base".to_string(), serde_json::json!("main")),
    ]);

    let builtin = shipped("coder-phase.json");
    assert!(precheck_coder_phase_inputs(&builtin, &base_collected).is_err());

    let mut with_task = base_collected.clone();
    with_task.insert("task".to_string(), serde_json::json!("Fix the failing test"));
    assert!(precheck_coder_phase_inputs(&builtin, &with_task).is_ok());

    let mut custom_desc = shipped("coder-phase.json");
    custom_desc.phases[0].description = Some("Refactor widget parser to handle empty lines".to_string());
    assert!(
        precheck_coder_phase_inputs(&custom_desc, &base_collected).is_ok(),
        "a copy with a non-built-in phase description supplies its own task"
    );

    let mut with_source_input = shipped("coder-phase.json");
    with_source_input.source_input = Some("Implement the new endpoint".to_string());
    assert!(
        precheck_coder_phase_inputs(&with_source_input, &base_collected).is_ok(),
        "a copy with source_input supplies its own task"
    );
}

#[test]
fn a_config_with_no_coder_may_give_task_any_json_type() {
    let dir = tempfile::TempDir::new().unwrap();
    let input = dir.path().join("in.json");
    std::fs::write(&input, r#"{"task":42}"#).unwrap();

    let own = resolve_inputs(&non_coder_config("notes", "echo {{task}}"), Some(&input), &[]).unwrap();
    assert_eq!(own.collected["task"], serde_json::json!(42));

    let err = resolve_inputs(&copy_with_only_task_input(), Some(&input), &[]).unwrap_err().to_string();
    assert!(err.contains("input `task` takes a string, got a JSON number"), "{err}");
}

/// `coder-phase` with no other required input, so the type check is what answers.
fn copy_with_only_task_input() -> MissionConfig {
    let mut config = shipped("coder-phase.json");
    config.inputs.retain(|i| i.name == "task");
    config
}

#[test]
#[serial_test::serial]
fn a_config_with_no_coder_still_refuses_a_task_nothing_reads() {
    let env = DryRunEnv::new();
    write_user_config(&non_coder_config("inert", "echo hi"));
    let err = launch("inert", None, &strings(&["task=hello", "dry_run=true"]), None)
        .expect_err("a value nothing reads is refused, never dropped")
        .to_string();
    assert!(err.contains("input `task` is declared but referenced by no step"), "{err}");
    assert!(env.minted_nothing());
}

#[test]
fn the_no_task_refusal_only_offers_a_param_the_config_declares() {
    let declared = precheck_coder_phase_inputs(&shipped("coder-phase.json"), &worktree_inputs()).unwrap_err().to_string();
    assert!(declared.contains("Pass `--param task="), "{declared}");
    assert!(!declared.contains("Add an input"), "{declared}");

    let old_copy = precheck_coder_phase_inputs(&copy_without_task_input(), &worktree_inputs()).unwrap_err().to_string();
    assert!(!old_copy.contains("--param"), "`--param task=` would be refused here too: {old_copy}");
    assert!(old_copy.contains("Add an input named `task`") && old_copy.contains("`source_input`"), "{old_copy}");
}

#[test]
fn a_blank_or_built_in_description_and_a_blank_source_input_are_no_task() {
    let refused = |edit: &dyn Fn(&mut MissionConfig)| {
        let mut config = shipped("coder-phase.json");
        edit(&mut config);
        precheck_coder_phase_inputs(&config, &worktree_inputs()).is_err()
    };
    assert!(refused(&|c| c.phases[0].description = None));
    assert!(refused(&|c| c.phases[0].description = Some("  \n".to_string())));
    assert!(refused(&|c| c.phases[0].description = Some(BUILTIN_CODER_PHASE_DESCRIPTION.replace(' ', "\n  "))));
    assert!(refused(&|c| c.source_input = Some("  \n".to_string())));
}

#[test]
#[serial_test::serial]
fn a_dry_run_shows_the_source_input_and_the_task_the_coder_gets() {
    let _env = DryRunEnv::new();
    let mut config = shipped("coder-phase.json");
    config.id = "house-rules".to_string();
    config.source_input = Some("Never touch vendor/.".to_string());
    write_user_config(&config);
    let dry_run = |extra: &[&str]| {
        let mut params = strings(&["workdir=/tmp/x", "branch=b", "base=main", "dry_run=true"]);
        params.extend(strings(extra));
        launch("house-rules", None, &params, None).unwrap();
        take_last_dry_run_report().unwrap()
    };

    let both = dry_run(&["task=Fix a\nand b"]);
    assert!(
        both.contains("coder's task:\n  Never touch vendor/.\n  \n  Task:\n  Fix a\n  and b\ngraph:"),
        "{both}"
    );
    let source_only = dry_run(&[]);
    assert!(source_only.contains("coder's task:\n  Never touch vendor/.\ngraph:"), "{source_only}");
}

#[test]
fn a_config_with_no_coder_keeps_its_task_out_of_the_mission_brief() {
    let mut config = non_coder_config("notes", "echo {{task}}");
    config.source_input = Some("standing".to_string());
    let mut collected = worktree_inputs();
    collected.insert("task".to_string(), serde_json::json!("its own meaning"));
    assert_eq!(coder_source_input(&config, &collected), None);
    assert!(!dry_run_report(&config, &collected).contains("coder's task"));
    assert!(precheck_coder_phase_inputs(&config, &worktree_inputs()).is_ok(), "no coder, so no task is needed");
}

#[test]
fn a_dry_run_shows_each_input_on_its_own_line_with_control_characters_as_text() {
    let mut collected = worktree_inputs();
    collected.insert("task".to_string(), serde_json::json!("Fix a\nbase = evil\r\u{1b}[2K"));
    let report = dry_run_report(&shipped("coder-phase.json"), &collected);
    assert!(report.contains("\n  task = Fix a\\nbase = evil\\u{d}\\u{1b}[2K\n"), "{report:?}");
    assert!(report.contains("coder's task:\n  Fix a\n  base = evil\\u{d}\\u{1b}[2K\ngraph:"), "{report:?}");
}
