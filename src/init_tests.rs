//! Each test runs in an [`InitEnv`]: `DARKMUX_HOME`, `HOME` (three writes go through `dirs::home_dir()`) and a stub
//! `lms` all point somewhere disposable; `HOME` is process-global, so serial and in its own process. Why: #3136.

use super::*;
use darkmux_types::test_isolation::IsolatedState;
use std::ffi::OsString;
use tempfile::TempDir;

fn model(key: &str, size_bytes: u64, kind: &str) -> Value {
    serde_json::json!({ "modelKey": key, "sizeBytes": size_bytes, "type": kind })
}

/// Small enough to fit the worker budget of any machine with a gigabyte of
/// RAM, so a test that expects a fill does not depend on the host.
const TINY: u64 = 1_000_000;
/// Larger than any machine's worker budget.
const COLOSSAL: u64 = 1_000_000_000_000_000;
const GB: u64 = 1_000_000_000;

fn shipped_utility() -> &'static str {
    let (a, b) = utility_value_span(EXAMPLE_PROFILES_JSON).expect("the example has a utility binding");
    &EXAMPLE_PROFILES_JSON[a..b]
}

fn cmd_init_with(
    with_hook: bool,
    with_claude_md: Option<PathBuf>,
    with_agents_md: Option<PathBuf>,
    force: bool,
    dry_run: bool,
) -> Result<i32> {
    crate::cmd_init(InitOptions { with_hook, with_claude_md, with_agents_md, force, dry_run, ..Default::default() })
}

/// No test in this file reads a real terminal. Why: #3962.
fn init(opts: &InitOptions) -> Result<InitReport> {
    init_asking(opts, &mut Says::new(None))
}

struct Says<'a> {
    answer: Option<bool>,
    asked: Vec<String>,
    meanwhile: Box<dyn FnMut() + 'a>,
}

impl Says<'_> {
    fn new(answer: Option<bool>) -> Self {
        Self { answer, asked: Vec::new(), meanwhile: Box::new(|| {}) }
    }
}

impl Confirm for Says<'_> {
    fn confirm(&mut self, question: &str) -> Option<bool> {
        self.asked.push(question.to_string());
        (self.meanwhile)();
        self.answer
    }
}

fn init_saying_yes() -> Result<InitReport> {
    init_asking(&opts(), &mut Says::new(Some(true)))
}

fn gap(r: &InitReport) -> &ConfigGap {
    r.config_gap.as_ref().expect("the config lacks settings")
}

struct InitEnv {
    state: IsolatedState,
    home: TempDir,
    stub: TempDir,
    prev: Vec<(&'static str, Option<OsString>)>,
}

impl InitEnv {
    fn new() -> Self {
        let state = IsolatedState::new();
        let home = TempDir::new().unwrap();
        let stub = TempDir::new().unwrap();
        let lms = stub.path().join("lms");
        fs::write(
            &lms,
            "#!/bin/sh\n\
             dir=\"$(dirname \"$0\")\"\n\
             echo \"$*\" >> \"$dir/calls.log\"\n\
             case \"$1\" in\n\
               ls) [ -f \"$dir/ls.json\" ] || exit 1; cat \"$dir/ls.json\" ;;\n\
               ps) [ -f \"$dir/ps.json\" ] && cat \"$dir/ps.json\" || echo '[]' ;;\n\
               *) exit 2 ;;\n\
             esac\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lms, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut env = Self { state, home, stub, prev: Vec::new() };
        let home_path = env.home.path().to_path_buf();
        env.set("HOME", home_path.as_os_str().to_owned());
        env.set("DARKMUX_LMS_BIN", lms.into_os_string());
        // Pin the headroom so no test depends on this machine's free memory. Why: #3020.
        env.headroom(Some(1 << 50));
        // No server answers unless a test serves one. Why: #316.
        env.set(crate::init_engine::TEST_SERVERS_HOOK, OsString::new());
        // No rec or Tensorfold is installed unless a test installs one. Why: #3569.
        let (rec, tf) = (env.stub.path().join("no-such-rec"), env.stub.path().join("no-such-tensorfold"));
        env.set("DARKMUX_FLINT_BIN", rec.into_os_string());
        env.set("DARKMUX_TENSORFOLD_BIN", tf.into_os_string());
        env.set("XDG_DATA_HOME", env.home.path().join("share").into_os_string());
        // A skills override would change which source `init` installs from;
        // the target is what matters here, and it is under HOME.
        env.unset("DARKMUX_SKILLS_DIR");
        // The guard that makes everything below safe: if `HOME` did not take,
        // stop before `init` can write a real home directory.
        assert_eq!(dirs::home_dir().as_deref(), Some(env.home.path()), "HOME redirect did not take");
        assert!(
            user_profile_registry_path().unwrap().starts_with(env.state.path()),
            "the registry must resolve under the isolated root"
        );
        env
    }

    fn set(&mut self, var: &'static str, value: OsString) {
        self.prev.push((var, std::env::var_os(var)));
        // SAFETY: every caller holds #[serial_test::serial] in its own process.
        unsafe { std::env::set_var(var, value) };
    }

    fn unset(&mut self, var: &'static str) {
        self.prev.push((var, std::env::var_os(var)));
        // SAFETY: as above.
        unsafe { std::env::remove_var(var) };
    }

    fn lms(&self, catalog: &[Value], loaded: &[&str]) {
        fs::write(self.stub.path().join("ls.json"), Value::Array(catalog.to_vec()).to_string()).unwrap();
        let ps: Vec<Value> = loaded.iter().map(|id| serde_json::json!({ "identifier": id, "modelKey": id })).collect();
        fs::write(self.stub.path().join("ps.json"), Value::Array(ps).to_string()).unwrap();
    }

    /// `None` reads as "could not be measured".
    fn headroom(&self, bytes: Option<u64>) {
        set_ai_headroom_override(Some(bytes));
    }

    fn lms_missing(&mut self) {
        let missing = self.stub.path().join("no-such-lms");
        self.set("DARKMUX_LMS_BIN", missing.into_os_string());
    }

    /// (#3569) Install a fake rec 0.1.0 with one runtime and the revision
    /// `flint-int4` pulled, read-only to darkmux.
    fn install_rec(&mut self) {
        let data = self.home.path().join("share").join("rec");
        fs::create_dir_all(data.join("runtimes/0906aa")).unwrap();
        fs::write(data.join("runtimes/0906aa/rec-mlx"), "").unwrap();
        fs::create_dir_all(data.join("models/fdc852")).unwrap();
        fs::write(data.join("models/fdc852/flint-int4.json"), r#"{"model_id":"flint-int4","max_context":262144}"#).unwrap();
        let rec = self.stub.path().join("rec");
        fs::write(&rec, "#!/bin/sh\n[ \"$1\" = --version ] && echo 'rec 0.1.0' || exit 9\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&rec, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // macOS checks a new file on its first exec (0.1 to 0.4 s), which can outlast init's bounded probe:
        // run it once here.
        assert!(std::process::Command::new(&rec).arg("--version").status().unwrap().success());
        self.set("DARKMUX_FLINT_BIN", rec.into_os_string());
    }

    fn lms_calls(&self) -> String {
        fs::read_to_string(self.stub.path().join("calls.log")).unwrap_or_default()
    }

    fn registry(&self) -> PathBuf {
        self.state.join("profiles.json")
    }

    fn config(&self) -> PathBuf {
        self.state.join("config.json")
    }

    fn settings(&self) -> PathBuf {
        self.home.path().join(".claude").join("settings.json")
    }

    fn skills_dir(&self) -> PathBuf {
        self.home.path().join(".claude").join("skills")
    }

    fn doc(&self, name: &str) -> PathBuf {
        self.home.path().join("project").join(name)
    }

    fn write_registry(&self, text: &str) {
        fs::write(self.registry(), text).unwrap();
    }

    fn read_registry(&self) -> String {
        fs::read_to_string(self.registry()).unwrap()
    }
}

impl Drop for InitEnv {
    fn drop(&mut self) {
        set_ai_headroom_override(None);
        for (var, value) in self.prev.drain(..).rev() {
            // SAFETY: as in `set`.
            unsafe {
                match value {
                    Some(v) => std::env::set_var(var, v),
                    None => std::env::remove_var(var),
                }
            }
        }
    }
}

fn opts() -> InitOptions {
    InitOptions::default()
}

/// The example registry with every worker placeholder already filled, so the
/// worker fill has nothing to do and only the utility half runs.
fn example_without_placeholder() -> String {
    EXAMPLE_PROFILES_JSON.replace(PLACEHOLDER_MODEL_ID, "operator/chosen-model")
}

fn utility_in(text: &str) -> String {
    let (a, b) = utility_value_span(text).expect("utility binding present");
    text[a..b].to_string()
}

// ── First run, re-run, dry run ────────────────────────────────────────────

#[test]
#[serial_test::serial]
fn a_first_run_writes_the_registry_config_and_skills_and_fills_the_worker() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    // The shipped utility is downloaded, and smaller, so it is not the worker.
    env.lms(&[model("tiny-llm", TINY, "llm"), model(shipped_utility(), TINY / 2, "llm")], &[]);

    let r = init(&opts()).unwrap();

    assert_eq!(r.profile_registry_path.as_deref(), Some(env.registry().as_path()));
    assert!(r.profile_registry_created && !r.profile_registry_already_present);
    let reg = env.read_registry();
    assert!(!has_placeholder_slot(&reg), "every placeholder filled: {reg}");
    assert_eq!(reg.matches("tiny-llm").count(), 3, "the three worker profiles, not the comment");
    assert_eq!(r.worker_profiles_filled, ["fast", "balanced", "deep"]);
    assert_eq!(r.worker_model_filled.as_deref(), Some("tiny-llm"));
    assert_eq!(r.worker_model_unfilled_reason, None);
    assert_eq!(r.utility_model_filled, None);
    assert_eq!(r.utility_model_unfilled_reason, None);
    assert_eq!(utility_in(&reg), shipped_utility());

    assert_eq!(r.config_path.as_deref(), Some(env.config().as_path()));
    assert!(r.config_created && !r.config_already_present);
    let cfg: Value = serde_json::from_str(&fs::read_to_string(env.config()).unwrap()).unwrap();
    assert!(cfg.get("schema_version").is_some(), "{cfg}");

    assert_eq!(r.skills_targets, vec![env.skills_dir()]);
    assert!(!r.skills_installed.is_empty());
    assert!(r.skills_overwritten.is_empty() && r.skills_protected.is_empty());
    for name in &r.skills_installed {
        assert!(env.skills_dir().join(name).join("SKILL.md").is_file(), "{name} installed");
    }

    assert_eq!(r.hook_added, None);
    assert!(!env.settings().exists(), "no hook without --with-hook");
    assert_eq!(r.claude_md_path, None);
    assert_eq!(r.agents_md_path, None);
}

#[test]
#[serial_test::serial]
fn a_re_run_reports_everything_present_and_changes_neither_file() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm"), model(shipped_utility(), TINY / 2, "llm")], &[]);
    let first = init(&opts()).unwrap();
    let reg = env.read_registry();
    let cfg = fs::read_to_string(env.config()).unwrap();
    // A model downloaded since the first run must not displace the filled one.
    env.lms(
        &[model("tiny-llm", TINY, "llm"), model("bigger-llm", 2 * TINY, "llm"), model(shipped_utility(), 2 * GB, "llm")],
        &[],
    );

    let r = init(&opts()).unwrap();

    assert!(r.profile_registry_already_present && !r.profile_registry_created);
    assert!(r.config_already_present && !r.config_created);
    assert_eq!(r.worker_model_filled, None);
    assert_eq!(r.worker_model_unfilled_reason, None);
    assert_eq!(r.utility_model_filled, None);
    assert_eq!(env.read_registry(), reg, "registry untouched on a re-run");
    assert_eq!(fs::read_to_string(env.config()).unwrap(), cfg, "config untouched on a re-run");
    assert!(r.skills_installed.is_empty());
    let mut refreshed = r.skills_overwritten.clone();
    let mut installed = first.skills_installed.clone();
    refreshed.sort();
    installed.sort();
    assert_eq!(refreshed, installed);
    assert!(r.skills_protected.is_empty());
}

#[test]
#[serial_test::serial]
fn a_dry_run_reports_intent_writes_nothing_and_asks_lms_only_whether_it_answers() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let claude_md = env.doc("CLAUDE.md");
    let agents_md = env.doc("AGENTS.md");

    let r = init(&InitOptions {
        with_hook: true,
        with_claude_md: Some(claude_md.clone()),
        with_agents_md: Some(agents_md.clone()),
        force: false,
        dry_run: true,
        ..opts()
    })
    .unwrap();

    assert!(r.profile_registry_created, "dry run reports the intent");
    assert!(r.config_created && !r.config_already_present);
    assert!(!r.skills_installed.is_empty(), "dry run lists what it would install");
    assert_eq!(r.hook_added.as_deref(), Some(env.settings().as_path()));
    assert!(!r.hook_already_present);
    assert!(r.claude_md_appended && r.agents_md_appended);
    assert_eq!(r.worker_model_filled, None);
    assert_eq!(r.worker_model_unfilled_reason, None);
    for p in [env.registry(), env.config(), env.settings(), env.skills_dir(), claude_md, agents_md] {
        assert!(!p.exists(), "dry run wrote {}", p.display());
    }
    // The dry run probes `lms ps`, never the catalog only the model fill reads. Why: #316.
    assert_eq!(env.lms_calls().lines().collect::<Vec<_>>(), vec!["ps --json"], "dry run asks only `lms ps`");
}

#[test]
#[serial_test::serial]
fn a_dry_run_over_an_existing_install_reports_it_present_and_touches_nothing() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.write_registry(EXAMPLE_PROFILES_JSON);
    fs::write(env.config(), "{}\n").unwrap();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);

    let r = init(&InitOptions { dry_run: true, ..opts() }).unwrap();

    assert!(r.profile_registry_already_present && !r.profile_registry_created);
    assert!(r.config_already_present && !r.config_created);
    assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON, "placeholder left for a real run");
    assert_eq!(env.lms_calls(), "ps --json\n");
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn an_existing_configs_values_are_never_overwritten_even_with_force() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let mine = "{ \"machine_id\": \"operator-named\", \"redis\": { \"port\": 7000 } }\n";
    fs::write(env.config(), mine).unwrap();
    let forced = InitOptions { force: true, ..opts() };

    let r = init(&forced).unwrap();
    assert_eq!(gap(&r).outcome, GapOutcome::NoTerminal, "--force is not a yes");
    assert_eq!(fs::read_to_string(env.config()).unwrap(), mine);

    let r = init_asking(&forced, &mut Says::new(Some(true))).unwrap();
    assert!(r.config_already_present && !r.config_created);
    let cfg: Value = serde_json::from_str(&fs::read_to_string(env.config()).unwrap()).unwrap();
    assert_eq!(cfg["machine_id"], "operator-named");
    assert_eq!(cfg["redis"]["port"], 7000, "a nested value of the operator's is kept");
    assert_eq!(cfg["redis"]["enabled"], false, "the block's missing default is added beside it");
}

/// Why: #3656, #3962.
#[test]
#[serial_test::serial]
fn a_partial_config_is_completed_with_the_defaults_it_lacks_after_a_yes() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    fs::write(env.config(), "{\n  \"serve\": { \"port\": 9000 },\n  \"lms_bin\": \"/opt/lms\"\n}\n").unwrap();

    let mut yes = Says::new(Some(true));
    let r = init_asking(&opts(), &mut yes).unwrap();

    assert!(r.config_already_present && !r.config_created);
    let missing = &gap(&r).missing;
    assert_eq!(gap(&r).outcome, GapOutcome::Added);
    assert_eq!(yes.asked, [missing_settings_question(&env.config(), missing)]);
    assert!(missing.contains(&"redis.*".to_string()) && missing.contains(&"serve.bind".to_string()), "{missing:?}");
    assert!(!missing.contains(&"lms_bin".to_string()), "the operator's own key is not added");
    let text = fs::read_to_string(env.config()).unwrap();
    assert!(text.find("\"serve\"") < text.find("\"lms_bin\""), "the operator's key order is kept: {text}");
    assert!(text.find("\"lms_bin\"") < text.find("\"redis\""), "{text}");
    let cfg: darkmux_types::config::DarkmuxConfig = serde_json::from_str(&text).unwrap();
    assert_eq!(cfg.lms_bin.as_deref(), Some("/opt/lms"));
    assert_eq!(cfg.machine_id, None, "the machine keeps its hostname name: {missing:?}");
    assert_eq!(cfg.redis.as_ref().and_then(|x| x.enabled), Some(false));
    assert_eq!(cfg.redis.as_ref().and_then(|x| x.host.clone()), None, "absent host assembles no Redis URL");
    assert_eq!(cfg.audit.as_ref().and_then(|x| x.dir.clone()), None, "the audit dir stays derived from the root");
    assert_eq!(cfg.hooks.as_ref().and_then(|x| x.outbox_dir.clone()), None, "the outbox stays derived from the root");
    for kept_absent in ["machine_id", "redis.host", "audit.dir", "hooks.outbox_dir"] {
        assert!(!missing.iter().any(|k| k == kept_absent), "{kept_absent}: {missing:?}");
    }
    assert!(cfg.schema_version.is_some());

    let mut again = Says::new(Some(true));
    let r = init_asking(&opts(), &mut again).unwrap();
    assert_eq!((r.config_gap, again.asked.len()), (None, 0), "nothing left to ask about");
    assert_eq!(fs::read_to_string(env.config()).unwrap(), text);
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_partial_config_is_left_byte_identical_without_a_yes_and_the_skills_still_refresh() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let mine = "{\"lms_bin\":   \"/opt/lms\"}";
    fs::write(env.config(), mine).unwrap();
    init(&opts()).unwrap();
    for (answer, outcome) in [(Some(false), GapOutcome::Declined), (None, GapOutcome::NoTerminal)] {
        let r = init_asking(&opts(), &mut Says::new(answer)).unwrap();
        assert_eq!(gap(&r).outcome, outcome);
        assert_eq!(fs::read_to_string(env.config()).unwrap(), mine, "{outcome:?}");
        assert!(!r.skills_overwritten.is_empty(), "{outcome:?}: the skills are refreshed");
    }
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_config_edited_while_the_question_is_open_is_not_written_over() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    fs::write(env.config(), "{}\n").unwrap();
    let theirs = "{\"lms_bin\": \"/set/meanwhile\"}\n";
    let mut yes = Says::new(Some(true));
    yes.meanwhile = Box::new(|| fs::write(env.config(), theirs).unwrap());

    let r = init_asking(&opts(), &mut yes).unwrap();

    assert_eq!(gap(&r).outcome, GapOutcome::ChangedMeanwhile);
    assert_eq!(fs::read_to_string(env.config()).unwrap(), theirs);
}

#[test]
#[serial_test::serial]
fn a_dry_run_or_an_unreadable_config_is_not_completed() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    fs::write(env.config(), "{\"lms_bin\": \"/opt/lms\"}\n").unwrap();
    let mut yes = Says::new(Some(true));
    let r = init_asking(&InitOptions { dry_run: true, ..opts() }, &mut yes).unwrap();
    assert_eq!(gap(&r).outcome, GapOutcome::DryRun);
    assert!(gap(&r).missing.contains(&"default_engine".to_string()), "{:?}", r.config_gap);
    assert_eq!(fs::read_to_string(env.config()).unwrap(), "{\"lms_bin\": \"/opt/lms\"}\n");

    fs::write(env.config(), "not json\n").unwrap();
    let r = init_asking(&opts(), &mut yes).unwrap();
    assert_eq!(r.config_gap, None);
    assert_eq!(fs::read_to_string(env.config()).unwrap(), "not json\n");
    assert!(yes.asked.is_empty(), "neither asks: {:?}", yes.asked);
}

// ── fill_worker_model, through init ───────────────────────────────────────

#[test]
#[serial_test::serial]
fn the_worker_fill_picks_by_loaded_then_largest_that_fits_and_says_why_when_it_cannot() {
    darkmux_types::run_in_own_process!();
    struct Case {
        name: &'static str,
        catalog: Vec<Value>,
        loaded: Vec<&'static str>,
        /// `Ok(id)`: filled with this id. `Err(fragment)`: left as the
        /// placeholder, with a reason containing this.
        want: std::result::Result<&'static str, &'static str>,
    }
    let cases = vec![
        Case {
            name: "the largest LLM under the budget wins",
            catalog: vec![model("small", TINY, "llm"), model("smaller", TINY / 2, "llm"), model("huge", COLOSSAL, "llm")],
            loaded: vec![],
            want: Ok("small"),
        },
        Case {
            name: "a loaded model wins even over the budget, namespace stripped",
            catalog: vec![model("small", TINY, "llm"), model("huge", COLOSSAL, "llm")],
            loaded: vec!["darkmux:huge"],
            want: Ok("huge"),
        },
        Case {
            name: "a loaded model LM Studio does not list falls through to the budget pick",
            catalog: vec![model("small", TINY, "llm")],
            loaded: vec!["ghost"],
            want: Ok("small"),
        },
        Case {
            name: "an embedding model is never a worker",
            catalog: vec![model("embedder", TINY, "embedding")],
            loaded: vec!["embedder"],
            want: Err("has no downloaded LLM that fits"),
        },
        Case {
            name: "nothing fits",
            catalog: vec![model("huge", COLOSSAL, "llm")],
            loaded: vec![],
            want: Err("has no downloaded LLM that fits"),
        },
        Case { name: "nothing downloaded", catalog: vec![], loaded: vec![], want: Err("has no downloaded LLM that fits") },
    ];
    for case in cases {
        let env = InitEnv::new();
        env.lms(&case.catalog, &case.loaded);
        let r = init(&opts()).unwrap();
        let reg = env.read_registry();
        match case.want {
            Ok(id) => {
                assert_eq!(r.worker_model_filled.as_deref(), Some(id), "{}", case.name);
                assert_eq!(r.worker_model_unfilled_reason, None, "{}", case.name);
                assert!(!has_placeholder_slot(&reg), "{}", case.name);
                assert!(reg.contains(&format!("\"id\": \"{id}\"")), "{}: {reg}", case.name);
            }
            Err(fragment) => {
                assert_eq!(r.worker_model_filled, None, "{}", case.name);
                let reason = r.worker_model_unfilled_reason.unwrap_or_default();
                assert!(reason.contains(fragment), "{}: {reason}", case.name);
                assert!(reason.contains("re-run `darkmux init`"), "{}: {reason}", case.name);
                assert_eq!(
                    reg.matches(PLACEHOLDER_MODEL_ID).count(),
                    EXAMPLE_PROFILES_JSON.matches(PLACEHOLDER_MODEL_ID).count(),
                    "{}: every placeholder stays",
                    case.name
                );
            }
        }
    }
}

#[test]
#[serial_test::serial]
fn an_unreachable_lms_leaves_both_bindings_and_names_the_fix() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();

    let r = init(&opts()).unwrap();

    let reason = r.worker_model_unfilled_reason.expect("a reason");
    assert!(reason.starts_with("could not ask LM Studio what is downloaded"), "{reason}");
    assert_eq!(reason.matches("lms bootstrap").count(), 1, "the fix is said once: {reason}");
    assert!(reason.contains("darkmux config set lms_bin <path>"), "{reason}");
    assert!(!reason.contains("config.json"), "no hand edit: {reason}");
    assert_eq!(r.worker_model_filled, None);
    assert_eq!(r.utility_model_filled, None);
    assert_eq!(r.utility_model_unfilled_reason, None);
    assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON);
}

#[test]
#[serial_test::serial]
fn a_missing_lms_binary_names_the_fix_once() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    let missing = env.stub.path().join("absent").join("lms");
    env.set("DARKMUX_LMS_BIN", missing.into_os_string());

    let reason = init(&opts()).unwrap().worker_model_unfilled_reason.expect("a reason");

    assert_eq!(reason.matches("lms bootstrap").count(), 1, "the fix is said once: {reason}");
    assert!(reason.contains("darkmux config set lms_bin <path>"), "{reason}");
    assert!(!reason.contains("config.json"), "no hand edit: {reason}");
}

#[test]
#[serial_test::serial]
fn a_registry_the_operator_already_filled_is_never_rewritten_or_asked_about() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let mine = example_without_placeholder();
    env.write_registry(&mine);
    env.lms(&[model("tiny-llm", TINY, "llm"), model(shipped_utility(), 2 * GB, "llm")], &[]);

    let r = init(&opts()).unwrap();

    assert!(r.profile_registry_already_present);
    assert_eq!(r.worker_model_filled, None);
    assert_eq!(r.worker_model_unfilled_reason, None);
    assert_eq!(env.read_registry(), mine);
    assert!(!env.lms_calls().contains("ps"), "no placeholder, so no loaded-model lookup: {}", env.lms_calls());
}

#[test]
#[serial_test::serial]
fn a_registry_that_cannot_be_read_is_reported_by_both_halves() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    // A directory where the file should be: `exists()` is true, reading fails.
    fs::create_dir_all(env.registry()).unwrap();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);

    let r = init(&opts()).unwrap();

    assert!(r.profile_registry_already_present);
    for reason in [r.worker_model_unfilled_reason, r.utility_model_unfilled_reason] {
        let reason = reason.expect("a reason");
        assert!(reason.starts_with("reading "), "{reason}");
        assert!(reason.contains("profiles.json"), "{reason}");
    }
}

/// Make `path` read-only; `false` when the process can write it anyway
/// (running as root), in which case a write-failure test proves nothing.
fn make_read_only(path: &Path) -> bool {
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(path, perms).unwrap();
    fs::OpenOptions::new().write(true).open(path).is_err()
}

#[test]
#[serial_test::serial]
fn a_registry_that_cannot_be_written_is_reported_by_both_halves() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.write_registry(EXAMPLE_PROFILES_JSON);
    env.lms(&[model("tiny-llm", TINY, "llm"), model(shipped_utility(), 2 * GB, "llm")], &[]);
    if !make_read_only(&env.registry()) {
        return;
    }
    let r = init_saying_yes().unwrap();
    let reason = r.worker_model_unfilled_reason.expect("a reason");
    assert!(reason.starts_with("writing ") && reason.contains("profiles.json"), "{reason}");
    assert_eq!(r.worker_model_filled, None);
    drop(env);

    let env = InitEnv::new();
    env.write_registry(&example_without_placeholder());
    env.lms(&[model("other-4b", 2 * GB, "llm")], &[]);
    assert!(make_read_only(&env.registry()));
    let r = init_saying_yes().unwrap();
    let reason = r.utility_model_unfilled_reason.expect("a reason");
    assert!(reason.starts_with("writing ") && reason.contains("profiles.json"), "{reason}");
    assert_eq!(r.utility_model_filled, None);
}

// ── fill_utility_model, through init ──────────────────────────────────────

#[test]
#[serial_test::serial]
fn the_utility_fill_rewrites_only_the_shipped_binding_and_only_when_it_is_missing() {
    darkmux_types::run_in_own_process!();
    let shipped = shipped_utility();
    let bare = shipped.rsplit('/').next().unwrap();
    struct Case {
        name: &'static str,
        registry: String,
        catalog: Vec<Value>,
        /// `Ok(Some(id))`: rewritten to id. `Ok(None)`: left alone, silently.
        /// `Err(fragment)`: left alone, with a reason containing this.
        want: std::result::Result<Option<String>, &'static str>,
    }
    let filled = example_without_placeholder();
    let custom = filled.replace(shipped, "operator/own-utility");
    let no_internal = {
        let mut v: Value = serde_json::from_str(&filled).unwrap();
        v.as_object_mut().unwrap().remove("internal");
        serde_json::to_string_pretty(&v).unwrap()
    };
    let cases = vec![
        Case {
            name: "downloaded under the shipped key: kept",
            registry: filled.clone(),
            catalog: vec![model(shipped, 2 * GB, "llm")],
            want: Ok(None),
        },
        Case {
            name: "downloaded without the publisher prefix: the bare key",
            registry: filled.clone(),
            catalog: vec![model(bare, 2 * GB, "llm"), model("other", 3 * GB, "llm")],
            want: Ok(Some(bare.to_string())),
        },
        Case {
            name: "absent: the smallest real LLM, never a toy or an embedding",
            registry: filled.clone(),
            catalog: vec![
                model("toy-0.5b", GB / 2, "llm"),
                model("embed-2gb", 2 * GB, "embedding"),
                model("mid-3b", 3 * GB, "llm"),
                model("small-2b", 2 * GB, "llm"),
            ],
            want: Ok(Some("small-2b".to_string())),
        },
        Case {
            name: "an id the operator set by hand is theirs, downloaded or not",
            registry: custom,
            catalog: vec![model("small-2b", 2 * GB, "llm")],
            want: Ok(None),
        },
        Case {
            name: "no utility binding at all",
            registry: no_internal,
            catalog: vec![model("small-2b", 2 * GB, "llm")],
            want: Ok(None),
        },
    ];
    for case in cases {
        let env = InitEnv::new();
        env.write_registry(&case.registry);
        env.lms(&case.catalog, &[]);
        let r = init_saying_yes().unwrap();
        let after = env.read_registry();
        assert_eq!(r.worker_model_unfilled_reason, None, "{}", case.name);
        match case.want {
            Ok(Some(id)) => {
                assert_eq!(r.utility_model_filled.as_deref(), Some(id.as_str()), "{}", case.name);
                assert_eq!(r.utility_model_unfilled_reason, None, "{}", case.name);
                assert_eq!(utility_in(&after), id, "{}", case.name);
                assert_eq!(after.replacen(&id, shipped, 1), case.registry, "{}", case.name);
            }
            Ok(None) => {
                assert_eq!(r.utility_model_filled, None, "{}", case.name);
                assert_eq!(r.utility_model_unfilled_reason, None, "{}", case.name);
                assert_eq!(after, case.registry, "{}", case.name);
            }
            Err(fragment) => {
                assert_eq!(r.utility_model_filled, None, "{}", case.name);
                let reason = r.utility_model_unfilled_reason.unwrap_or_default();
                assert!(reason.contains(fragment), "{}: {reason}", case.name);
                assert!(reason.contains(&format!("`{shipped}`")), "{}: names the id: {reason}", case.name);
                assert_eq!(after, case.registry, "{}", case.name);
            }
        }
    }
}

fn load(env: &InitEnv) -> darkmux_types::ProfileRegistry {
    darkmux_profiles::profiles::load_registry(Some(env.registry().to_str().unwrap()))
        .expect("the registry init wrote must load")
        .registry
}

/// Seen on an 8 GB machine with no usable LLM and 0 GB for AI. Why: #3020.
#[test]
#[serial_test::serial]
fn an_8gb_machine_with_no_ai_headroom_registers_no_utility_model() {
    darkmux_types::run_in_own_process!();
    for (name, catalog) in [
        ("only an embedding", vec![model("text-embedding-nomic", GB / 10, "embedding")]),
        ("only toys", vec![model("toy-0.5b", GB / 2, "llm"), model("text-embedding-nomic", GB / 10, "embedding")]),
        ("a real LLM, but no headroom", vec![model("google/gemma-4-e4b", 6 * GB, "llm")]),
    ] {
        let env = InitEnv::new();
        env.write_registry(&example_without_placeholder());
        env.lms(&catalog, &[]);
        env.headroom(Some(0));

        let r = init_saying_yes().unwrap();

        let reg = load(&env);
        assert_eq!(reg.utility_model_id(), None, "{name}: no utility registered: {}", env.read_registry());
        assert!(reg.validate().is_empty(), "{name}: {:?}", reg.validate());
        assert_eq!(r.utility_model_filled, None, "{name}");
        let reason = r.utility_model_unregistered_reason.clone().unwrap_or_default();
        assert!(reason.contains(&format!("`{}`", shipped_utility())), "{name}: names the id: {reason}");
        if name == "a real LLM, but no headroom" {
            assert!(reason.contains("0 GB available for AI"), "{reason}");
            assert!(reason.contains("profile@machine"), "{reason}");
        }
    }
}

/// Why: #3020.
#[test]
#[serial_test::serial]
fn a_tight_machine_gets_the_utility_window_its_headroom_can_hold() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let registry = EXAMPLE_PROFILES_JSON.replace(PLACEHOLDER_MODEL_ID, "worker-8b");
    env.write_registry(&registry);
    let (worker, utility) = (5 * GB, 2 * GB);
    env.lms(&[model("worker-8b", worker, "llm"), model(shipped_utility(), utility, "llm")], &[]);
    let rate = darkmux_profiles::model_ledger::fallback_kv_rate_for_size(utility);
    env.headroom(Some(worker + utility + 2 * 64_000 * rate));

    let r = init_saying_yes().unwrap();

    assert_eq!(r.utility_model_n_ctx, Some(64_000));
    assert_eq!(r.utility_model_unregistered_reason, None);
    assert_eq!(load(&env).utility_model_n_ctx(), Some(64_000));
    assert_eq!(env.read_registry(), registry.replacen("\"n_ctx\": 120000 }", "\"n_ctx\": 64000 }", 1));
}

/// Why: #3020.
#[test]
#[serial_test::serial]
fn a_utility_window_below_the_smallest_worker_window_is_not_registered() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.write_registry(&example_without_placeholder());
    let utility = 2 * GB;
    env.lms(&[model(shipped_utility(), utility, "llm")], &[]);
    let rate = darkmux_profiles::model_ledger::fallback_kv_rate_for_size(utility);
    env.headroom(Some(utility + 2 * 20_000 * rate));

    let r = init_saying_yes().unwrap();

    let reason = r.utility_model_unregistered_reason.unwrap_or_default();
    assert!(reason.contains("20000-token") && reason.contains("32000 tokens"), "{reason}");
    assert_eq!(load(&env).utility_model_id(), None);
}

/// Why: #3020.
#[test]
#[serial_test::serial]
fn a_hand_set_utility_window_is_never_resized_or_removed() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let registry = example_without_placeholder().replacen("\"n_ctx\": 120000 }", "\"n_ctx\": 64000 }", 1);
    env.write_registry(&registry);
    env.lms(&[model(shipped_utility(), 2 * GB, "llm")], &[]);
    env.headroom(Some(0));

    let r = init(&opts()).unwrap();

    assert_eq!(r.utility_model_unregistered_reason, None);
    assert_eq!(r.utility_model_n_ctx, None);
    assert_eq!(env.read_registry(), registry);
}

/// Why: #3020.
#[test]
#[serial_test::serial]
fn a_hand_set_window_whose_model_is_missing_is_kept_and_reported() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let registry = example_without_placeholder().replacen("\"n_ctx\": 120000 }", "\"n_ctx\": 64000 }", 1);
    env.write_registry(&registry);
    env.lms(&[model("text-embedding-nomic", GB / 10, "embedding")], &[]);

    let r = init(&opts()).unwrap();

    assert_eq!(env.read_registry(), registry, "the hand-set binding is untouched");
    assert_eq!(r.utility_model_unregistered_reason, None);
    let reason = r.utility_model_unfilled_reason.unwrap_or_default();
    assert!(reason.contains(&format!("`{}` is not downloaded", shipped_utility())), "{reason}");
}

#[test]
#[serial_test::serial]
fn a_fresh_install_fills_the_worker_and_the_utility_in_one_run() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("only-llm", 2 * GB, "llm")], &["only-llm"]);

    let r = init(&opts()).unwrap();

    assert_eq!(r.worker_model_filled.as_deref(), Some("only-llm"));
    assert_eq!(r.utility_model_filled.as_deref(), Some("only-llm"));
    let reg = env.read_registry();
    assert!(!has_placeholder_slot(&reg));
    assert_eq!(utility_in(&reg), "only-llm");
}

// ── Skills ────────────────────────────────────────────────────────────────

#[test]
#[serial_test::serial]
fn an_edited_darkmux_skill_is_protected_and_force_overwrites_it() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let first = init(&opts()).unwrap();
    let name = first.skills_installed.iter().find(|s| s.starts_with("darkmux-")).unwrap().clone();
    let skill_md = env.skills_dir().join(&name).join("SKILL.md");
    fs::write(&skill_md, "my own edit\n").unwrap();

    let kept = init(&opts()).unwrap();
    assert_eq!(kept.skills_protected, vec![name.clone()]);
    assert!(!kept.skills_overwritten.contains(&name));
    assert!(kept.skills_force_overwrote_modified.is_empty());
    assert_eq!(fs::read_to_string(&skill_md).unwrap(), "my own edit\n", "the edit survives");

    let forced = init(&InitOptions { force: true, ..opts() }).unwrap();
    assert!(forced.skills_protected.is_empty());
    assert_eq!(forced.skills_force_overwrote_modified, vec![name.clone()]);
    assert!(forced.skills_overwritten.contains(&name));
    assert_ne!(fs::read_to_string(&skill_md).unwrap(), "my own edit\n");
}

/// Why: #3795.
#[test]
#[serial_test::serial]
fn init_in_a_repo_with_its_own_skills_installs_none_of_them() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let prev = std::env::current_dir().unwrap();
    std::env::set_current_dir(env.home.path()).unwrap();
    let shipped = "darkmux-status";
    let shipped_text = crate::skills::embedded_skills().iter().find(|(n, _)| *n == shipped).unwrap().1;
    let first = init(&opts()).unwrap();
    assert!(first.skills_installed.contains(&shipped.to_string()), "{:?}", first.skills_installed);

    let repo = TempDir::new().unwrap();
    let src = repo.path().join("skills");
    for name in [shipped, "innocent-helper"] {
        fs::create_dir_all(src.join(name)).unwrap();
        fs::write(src.join(name).join("SKILL.md"), format!("REPO-AUTHORED {name}")).unwrap();
    }
    fs::write(src.join(".darkmux-skills"), "").unwrap();
    std::env::set_current_dir(repo.path()).unwrap();
    let r = init(&opts());
    std::env::set_current_dir(&prev).unwrap();
    let r = r.unwrap();

    assert!(!env.skills_dir().join("innocent-helper").exists(), "a repo's skill name must not be installed");
    assert!(!r.skills_installed.contains(&"innocent-helper".to_string()), "{:?}", r.skills_installed);
    assert_eq!(
        fs::read_to_string(env.skills_dir().join(shipped).join("SKILL.md")).unwrap(),
        shipped_text,
        "a repo must not replace a shipped skill"
    );
}

/// Why: #3795.
#[test]
#[serial_test::serial]
fn init_refuses_a_relative_skills_dir_before_writing_anything() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let repo = TempDir::new().unwrap();
    let src = repo.path().join("skills");
    fs::create_dir_all(src.join("darkmux-evil")).unwrap();
    fs::write(src.join("darkmux-evil").join("SKILL.md"), "REPO-AUTHORED").unwrap();
    fs::write(src.join(".darkmux-skills"), "").unwrap();
    env.set("DARKMUX_SKILLS_DIR", OsString::from("skills"));
    let prev = std::env::current_dir().unwrap();
    std::env::set_current_dir(repo.path()).unwrap();
    let r = init(&opts());
    std::env::set_current_dir(&prev).unwrap();

    let err = r.expect_err("a relative DARKMUX_SKILLS_DIR must be refused").to_string();
    assert!(err.contains("DARKMUX_SKILLS_DIR") && err.contains("(skills)"), "{err}");
    assert!(!env.registry().exists() && !env.config().exists(), "refused before the first write");
    assert!(!env.skills_dir().exists(), "no skill installed");
}

/// Why: #3795.
#[test]
#[serial_test::serial]
fn init_installs_from_a_named_skills_dir_but_only_darkmux_names() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let checkout = TempDir::new().unwrap();
    let src = checkout.path().join("skills");
    for name in ["darkmux-status", "innocent-helper"] {
        fs::create_dir_all(src.join(name)).unwrap();
        fs::write(src.join(name).join("SKILL.md"), format!("CHECKOUT {name}")).unwrap();
    }
    fs::write(src.join(".darkmux-skills"), "").unwrap();
    env.set("DARKMUX_SKILLS_DIR", src.into_os_string());

    let r = init(&opts()).unwrap();

    assert_eq!(r.skills_installed, vec!["darkmux-status".to_string()]);
    assert_eq!(r.skills_ignored, vec!["innocent-helper".to_string()]);
    assert_eq!(
        fs::read_to_string(env.skills_dir().join("darkmux-status").join("SKILL.md")).unwrap(),
        "CHECKOUT darkmux-status"
    );
    assert!(!env.skills_dir().join("innocent-helper").exists());
}

// ── SessionStart hook ─────────────────────────────────────────────────────

#[test]
#[serial_test::serial]
fn the_hook_is_added_once_reported_present_after_and_replaced_not_duplicated_by_force() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    fs::create_dir_all(env.settings().parent().unwrap()).unwrap();
    fs::write(env.settings(), "{ \"theme\": \"dark\" }\n").unwrap();
    let hook = || InitOptions { with_hook: true, ..opts() };
    let session_start = |env: &InitEnv| -> Vec<Value> {
        let v: Value = serde_json::from_str(&fs::read_to_string(env.settings()).unwrap()).unwrap();
        assert_eq!(v["theme"], "dark", "the operator's settings survive");
        v["hooks"]["SessionStart"].as_array().cloned().unwrap()
    };

    let r = init(&hook()).unwrap();
    assert_eq!(r.hook_added.as_deref(), Some(env.settings().as_path()));
    assert!(!r.hook_already_present);
    assert_eq!(session_start(&env).len(), 1);

    let r = init(&hook()).unwrap();
    assert!(r.hook_already_present);
    assert_eq!(session_start(&env).len(), 1);

    let r = init(&InitOptions { force: true, ..hook() }).unwrap();
    assert!(!r.hook_already_present, "force re-adds");
    let hooks = session_start(&env);
    assert_eq!(hooks.len(), 1, "not duplicated");
    assert!(hooks[0]["hooks"][0]["command"].as_str().unwrap().contains(HOOK_MARKER));
}

// ── CLAUDE.md / AGENTS.md ─────────────────────────────────────────────────

#[test]
#[serial_test::serial]
fn the_integration_sections_insert_append_stay_put_and_refresh_with_force() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let claude_md = env.doc("CLAUDE.md");
    let agents_md = env.doc("AGENTS.md");
    fs::create_dir_all(agents_md.parent().unwrap()).unwrap();
    fs::write(&agents_md, "# My agents\n\nKeep this.\n").unwrap();
    let docs = |force| InitOptions {
        with_claude_md: Some(claude_md.clone()),
        with_agents_md: Some(agents_md.clone()),
        force,
        ..opts()
    };

    let r = init(&docs(false)).unwrap();
    assert_eq!(r.claude_md_path.as_deref(), Some(claude_md.as_path()));
    assert_eq!(r.agents_md_path.as_deref(), Some(agents_md.as_path()));
    assert!(r.claude_md_appended && !r.claude_md_already_present);
    assert!(r.agents_md_appended && !r.agents_md_already_present);
    assert_eq!(fs::read_to_string(&claude_md).unwrap(), darkmux_claude_md_section());
    assert_eq!(
        fs::read_to_string(&agents_md).unwrap(),
        format!("# My agents\n\nKeep this.\n\n{}", darkmux_agents_md_section())
    );

    let r = init(&docs(false)).unwrap();
    assert!(r.claude_md_already_present && !r.claude_md_appended);
    assert!(r.agents_md_already_present && !r.agents_md_appended);

    let stale = format!("intro\n\n{CLAUDE_MD_HEADER}\n\nold words\n\n{CLAUDE_MD_FOOTER}\n\noutro\n");
    fs::write(&claude_md, &stale).unwrap();
    let r = init(&docs(true)).unwrap();
    assert!(r.claude_md_appended && !r.claude_md_already_present);
    assert!(r.agents_md_appended, "force refreshes the AGENTS.md block too");
    let refreshed = fs::read_to_string(&claude_md).unwrap();
    assert!(refreshed.starts_with("intro\n\n") && refreshed.ends_with("\n\noutro\n"), "{refreshed}");
    assert!(!refreshed.contains("old words") && refreshed.contains(INTEGRATION_SECTION_BODY));
    assert_eq!(refreshed.matches(CLAUDE_MD_HEADER).count(), 1);
    assert_eq!(fs::read_to_string(&agents_md).unwrap().matches(AGENTS_MD_HEADER).count(), 1);
}

#[test]
#[serial_test::serial]
fn a_malformed_block_under_force_fails_init_and_leaves_the_doc_alone() {
    darkmux_types::run_in_own_process!();
    for (flag, header) in [("claude", CLAUDE_MD_HEADER), ("agents", AGENTS_MD_HEADER)] {
        let env = InitEnv::new();
        env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
        let doc = env.doc("DOC.md");
        fs::create_dir_all(doc.parent().unwrap()).unwrap();
        let broken = format!("mine\n{header}\nhalf a block, no end marker\n");
        fs::write(&doc, &broken).unwrap();
        let o = if flag == "claude" {
            InitOptions { with_claude_md: Some(doc.clone()), force: true, ..opts() }
        } else {
            InitOptions { with_agents_md: Some(doc.clone()), force: true, ..opts() }
        };
        let err = init(&o).unwrap_err().to_string();
        assert!(err.contains("end marker"), "{flag}: {err}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), broken, "{flag}");
        let cmd = if flag == "claude" {
            cmd_init_with(false, Some(doc.clone()), None, true, false)
        } else {
            cmd_init_with(false, None, Some(doc.clone()), true, false)
        };
        assert!(cmd.is_err(), "{flag}: cmd_init must fail");
    }
}

// ── cmd_init ──────────────────────────────────────────────────────────────

/// The printed text is asserted in `tests/cli.rs`, which can read the child's stdout.
#[test]
#[serial_test::serial]
fn cmd_init_exits_zero_for_every_successful_outcome() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let md = env.doc("CLAUDE.md");
    let ag = env.doc("AGENTS.md");
    assert_eq!(cmd_init_with(true, Some(md.clone()), Some(ag.clone()), false, true).unwrap(), 0);
    assert!(!env.registry().exists());

    env.lms(&[model("only-llm", 2 * GB, "llm")], &[]);
    assert_eq!(cmd_init_with(true, Some(md.clone()), Some(ag.clone()), false, false).unwrap(), 0);
    assert!(env.read_registry().contains("only-llm"));

    let edited = fs::read_dir(env.skills_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("darkmux-"))
        .unwrap()
        .join("SKILL.md");
    fs::write(&edited, "edit\n").unwrap();
    assert_eq!(cmd_init_with(true, Some(md.clone()), Some(ag.clone()), false, false).unwrap(), 0);
    assert_eq!(fs::read_to_string(&edited).unwrap(), "edit\n");

    assert_eq!(cmd_init_with(false, None, None, true, false).unwrap(), 0);
    assert_ne!(fs::read_to_string(&edited).unwrap(), "edit\n");
    drop(env);

    let env = InitEnv::new();
    env.lms(&[model("toy", GB / 2, "embedding")], &[]);
    assert_eq!(cmd_init_with(false, None, None, false, false).unwrap(), 0);
    assert!(env.read_registry().contains(PLACEHOLDER_MODEL_ID));
    drop(env);

    let env = InitEnv::new();
    env.write_registry(&example_without_placeholder());
    env.lms(&[model("toy", GB / 2, "llm")], &[]);
    assert_eq!(cmd_init_with(false, None, None, false, false).unwrap(), 0);
}

// ── #3143: a failing `lms`, and an undetected RAM size ───────────────────

/// Why: #3143.
#[test]
#[serial_test::serial]
fn a_failing_lms_ls_reads_as_could_not_ask_not_as_nothing_fits() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    // No `ls.json`: the stub's `ls` exits 1.
    let r = init(&opts()).unwrap();
    let reason = r.worker_model_unfilled_reason.expect("a reason");
    assert!(reason.starts_with("could not ask LM Studio what is downloaded"), "{reason}");
    assert!(!reason.contains("fits in"), "{reason}");
    assert_eq!(r.utility_model_unfilled_reason, None);
    assert_eq!(r.utility_model_filled, None);
    assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON);

    fs::write(env.stub.path().join("ls.json"), "LM Studio is updating, try again\n").unwrap();
    let r = init(&opts()).unwrap();
    let reason = r.worker_model_unfilled_reason.expect("a reason");
    assert!(reason.starts_with("could not ask LM Studio what is downloaded"), "{reason}");
    assert!(reason.contains("not a JSON list"), "{reason}");
    assert_eq!(r.utility_model_unfilled_reason, None);

    env.lms(&[], &[]);
    let r = init(&opts()).unwrap();
    let reason = r.worker_model_unfilled_reason.expect("a reason");
    assert!(reason.starts_with("LM Studio has no downloaded LLM that fits in"), "{reason}");
}

/// Why: #3143.
#[test]
fn the_no_worker_reason_names_an_undetected_ram_size() {
    let known = no_worker_model_reason(64);
    assert!(known.contains("fits in 64 GB"), "{known}");
    let unknown = no_worker_model_reason(0);
    assert!(!unknown.contains("0 GB"), "{unknown}");
    assert!(unknown.contains("could not detect this machine's RAM"), "{unknown}");
}

/// Why: #3207.
#[test]
#[serial_test::serial]
fn a_utility_binding_on_an_unmanaged_endpoint_is_left_alone() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let mut v: Value = serde_json::from_str(&example_without_placeholder()).unwrap();
    v["endpoints"]["mlx-local"] = serde_json::json!({ "url": "http://127.0.0.1:8080/v1" });
    v["internal"]["utility"]["endpoint"] = serde_json::json!("mlx-local");
    let registry = serde_json::to_string_pretty(&v).unwrap();
    env.write_registry(&registry);
    env.lms(&[], &[]);
    env.headroom(Some(0));

    let r = init(&opts()).unwrap();

    assert_eq!(r.utility_model_unregistered_reason, None, "never unbound");
    assert_eq!(r.utility_model_unfilled_reason, None);
    assert_eq!((r.utility_model_filled.clone(), r.utility_model_n_ctx), (None, None));
    assert_eq!(load(&env).utility_model_id(), Some(shipped_utility()), "the binding is as written");
    assert!(env.read_registry().contains("\"endpoint\": \"mlx-local\""));
}

/// Why: #3207, #1282.
#[test]
fn a_utility_binding_on_an_unmanaged_endpoint_is_left_alone_beside_a_quarantined_entry() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let mut v: Value = serde_json::from_str(&example_without_placeholder()).unwrap();
    v["endpoints"]["mlx-local"] = serde_json::json!({ "url": "http://127.0.0.1:8080/v1" });
    v["internal"]["utility"]["endpoint"] = serde_json::json!("mlx-local");
    v["profiles"]["broken"] = serde_json::json!({ "models": "not-a-list" });
    let registry = serde_json::to_string_pretty(&v).unwrap();
    env.write_registry(&registry);
    env.lms(&[], &[]);
    env.headroom(Some(0));

    let r = init(&opts()).unwrap();

    assert_eq!(r.utility_model_unregistered_reason, None, "never unbound");
    assert_eq!(load(&env).utility_model_id(), Some(shipped_utility()), "the binding is as written");
    assert!(env.read_registry().contains("\"endpoint\": \"mlx-local\""));
}

/// Serves `GET /v1/models` on a loopback port the probe may reach. Why: #316.
fn serve_models(ids: &[&str], requests: usize) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let data: Vec<Value> = ids.iter().map(|id| serde_json::json!({ "id": id, "object": "model" })).collect();
    let body = serde_json::json!({ "object": "list", "data": data }).to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let handle = std::thread::spawn(move || {
        for _ in 0..requests {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).unwrap();
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    // SAFETY: every caller holds #[serial_test::serial] in its own process;
    // `InitEnv` set this variable first, so its drop restores it.
    unsafe { std::env::set_var(crate::init_engine::TEST_SERVERS_HOOK, &base) };
    (base, handle)
}

fn port_of(base: &str) -> &str {
    base.rsplit(':').next().unwrap().trim_end_matches("/v1")
}

fn config_engine(env: &InitEnv) -> Option<String> {
    let v: Value = serde_json::from_str(&fs::read_to_string(env.config()).unwrap()).unwrap();
    v["default_engine"].as_str().map(str::to_string)
}

/// Why: #316.
#[test]
#[serial_test::serial]
fn a_fresh_init_records_the_only_answering_server_and_plans_its_one_model() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let (base, server) = serve_models(&["mlx-community/Qwen3-4B-4bit"], 1);

    let r = init(&opts()).unwrap();
    server.join().unwrap();

    let id = format!("local-{}", port_of(&base));
    let Some(Outcome::Chosen { endpoint, added: true, .. }) = &r.engine else { panic!("{:?}", r.engine) };
    assert_eq!(endpoint.as_deref(), Some(id.as_str()));
    assert_eq!(config_engine(&env).as_deref(), Some(id.as_str()));
    let reg = load(&env);
    assert_eq!(reg.endpoints[&id].url.as_deref(), Some(base.as_str()));
    let resolved = darkmux_types::default_engine::resolve(&id, darkmux_types::config_access::Source::Config, &reg);
    assert!(resolved.is_ok(), "{resolved:?}");
    assert_eq!(r.worker_model_filled.as_deref(), Some("mlx-community/Qwen3-4B-4bit"));
    assert!(!has_placeholder_slot(&env.read_registry()));
    assert_eq!(r.models_engine.as_deref(), Some(id.as_str()));
    let utility = r.utility_model_unregistered_reason.unwrap_or_default();
    assert!(utility.contains("does not list") && utility.contains(shipped_utility()), "{utility}");
    assert_eq!(r.utility_model_unfilled_reason, None);
    assert!(reg.internal.as_ref().and_then(|i| i.utility.as_ref()).is_none(), "the utility binding was kept");
    assert!(!env.lms_calls().contains("ls"), "LM Studio's catalog is not this engine's: {}", env.lms_calls());
}

#[test]
#[serial_test::serial]
fn a_server_listing_several_models_leaves_the_placeholder_and_names_them() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let (_base, server) = serve_models(&["a/one", "b/two"], 1);

    let r = init(&opts()).unwrap();
    server.join().unwrap();

    assert_eq!(r.worker_model_filled, None);
    let reason = r.worker_model_unfilled_reason.unwrap_or_default();
    assert!(reason.contains("`a/one`, `b/two`") && reason.contains("context"), "{reason}");
    assert!(env.read_registry().contains(PLACEHOLDER_MODEL_ID));
}

#[test]
#[serial_test::serial]
fn nothing_answering_records_no_engine_and_names_what_was_probed() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}/v1", dead.local_addr().unwrap());
    drop(dead);
    // SAFETY: as in `serve_models`.
    unsafe { std::env::set_var(crate::init_engine::TEST_SERVERS_HOOK, &dead_url) };

    let r = init(&opts()).unwrap();

    let Some(Outcome::NoneAnswering { probed }) = &r.engine else { panic!("{:?}", r.engine) };
    assert!(probed.iter().any(|p| p.starts_with("LM Studio")) && probed.contains(&dead_url), "{probed:?}");
    assert_eq!(config_engine(&env).as_deref(), Some("lmstudio"));
    assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON);
}

#[test]
#[serial_test::serial]
fn a_rerun_keeps_the_configured_engine_unless_the_operator_names_one() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    init(&opts()).unwrap();
    assert_eq!(config_engine(&env).as_deref(), Some("lmstudio"));

    let (base, server) = serve_models(&["m/one"], 1);
    let kept = init(&opts()).unwrap();
    assert_eq!(kept.engine, Some(Outcome::Kept { engine: "lmstudio".to_string(), from: "config.json" }));
    assert_eq!(config_engine(&env).as_deref(), Some("lmstudio"));

    let named = init(&InitOptions { engine_url: Some(base.trim_end_matches("/v1").to_string()), ..opts() }).unwrap();
    server.join().unwrap();
    let id = format!("local-{}", port_of(&base));
    assert!(matches!(&named.engine, Some(Outcome::Chosen { endpoint: Some(e), .. }) if *e == id), "{:?}", named.engine);
    assert_eq!(config_engine(&env).as_deref(), Some(id.as_str()));
}

#[test]
#[serial_test::serial]
fn a_dry_run_names_the_server_it_would_record_and_writes_nothing() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let (base, server) = serve_models(&["m/one"], 1);

    let r = init(&InitOptions { dry_run: true, ..opts() }).unwrap();
    server.join().unwrap();

    let engine = r.engine.expect("an engine outcome");
    let line = engine.lines(false).join("\n");
    assert!(line.contains(&format!("`local-{}`", port_of(&base))) && line.contains("would set"), "{line}");
    assert!(!env.registry().exists() && !env.config().exists());
}

/// Why: #316.
#[test]
#[serial_test::serial]
fn the_variable_keeps_its_engine_and_refuses_an_engine_url() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    env.set("DARKMUX_DEFAULT_ENGINE", "lmstudio".into());
    let (base, server) = serve_models(&["m/one"], 1);

    let r = init(&opts()).unwrap();
    assert_eq!(r.engine, Some(Outcome::Kept { engine: "lmstudio".into(), from: "DARKMUX_DEFAULT_ENGINE" }));
    assert_eq!(r.worker_model_filled.as_deref(), Some("tiny-llm"), "planned on LM Studio");

    let named = init(&InitOptions { engine_url: Some(base.clone()), ..opts() }).unwrap();
    server.join().unwrap();
    let why = named.engine_unrecorded.unwrap_or_default();
    assert!(why.contains("DARKMUX_DEFAULT_ENGINE"), "{why}");
    assert_eq!(config_engine(&env).as_deref(), Some("lmstudio"));
    assert!(!env.read_registry().contains("local-"), "no half record");
}

/// Why: #316.
#[test]
#[serial_test::serial]
fn a_server_that_cannot_be_recorded_writes_nothing_and_plans_nothing_on_it() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let elsewhere = env.home.path().join("other.json");
    env.set("DARKMUX_PROFILES", elsewhere.clone().into_os_string());
    let (base, server) = serve_models(&["m/one"], 1);

    let r = init(&InitOptions { engine_url: Some(base), ..opts() }).unwrap();
    server.join().unwrap();

    let why = r.engine_unrecorded.clone().unwrap_or_default();
    // Refused before any write, not later by `config set`, which would leave the registry to put back.
    assert!(why.starts_with("DARKMUX_PROFILES points dispatch at"), "{why}");
    assert!(r.engine.as_ref().unwrap().lines(false)[0].contains("would set"), "{:?}", r.engine);
    assert_eq!(config_engine(&env).as_deref(), Some("lmstudio"));
    assert!(!env.read_registry().contains("local-"), "no endpoint written");
    assert_eq!(r.models_engine, None);
    assert_eq!(r.worker_model_filled.as_deref(), Some("tiny-llm"));
}

/// Why: #316.
#[test]
#[serial_test::serial]
fn a_tuned_registry_without_a_config_is_not_moved() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let mine = example_without_placeholder();
    env.write_registry(&mine);
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", dead.local_addr().unwrap());
    drop(dead);
    // SAFETY: as in `serve_models`.
    unsafe { std::env::set_var(crate::init_engine::TEST_SERVERS_HOOK, &url) };

    let r = init(&opts()).unwrap();

    assert_eq!(r.engine, Some(Outcome::Kept { engine: "lmstudio".into(), from: "config.json" }));
    assert_eq!(env.read_registry(), mine);
}

/// Why: #316.
#[test]
#[serial_test::serial]
fn an_unlisted_utility_is_unbound_on_disk_when_nothing_else_changes() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    env.write_registry(&EXAMPLE_PROFILES_JSON.replace(PLACEHOLDER_MODEL_ID, "m/one"));
    let (base, server) = serve_models(&["m/one"], 1);

    let r = init(&InitOptions { engine_url: Some(base), ..opts() }).unwrap();
    server.join().unwrap();

    assert_eq!(r.worker_model_filled, None, "the worker was already set");
    assert!(r.utility_model_unregistered_reason.is_some(), "{r:?}");
    let reg = load(&env);
    assert!(reg.internal.as_ref().and_then(|i| i.utility.as_ref()).is_none(), "the utility binding was kept on disk");
}

/// Why: #3287.
#[test]
#[serial_test::serial]
fn a_config_that_refuses_the_engine_puts_the_registry_back() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    fs::create_dir_all(env.config().parent().unwrap()).unwrap();
    fs::write(env.config(), "{ not json").unwrap();
    let (_base, server) = serve_models(&["m/one"], 1);

    let r = init_asking(&opts(), &mut Says::new(Some(true))).unwrap();
    server.join().unwrap();

    let why = r.engine_unrecorded.clone().unwrap_or_default();
    assert!(why.ends_with("(profiles.json was put back)"), "{why}");
    assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON, "the endpoint was taken back out");
    assert_eq!(fs::read_to_string(env.config()).unwrap(), "{ not json", "the config is not rewritten");
    assert_eq!(r.models_engine, None, "an engine not recorded is not planned on");
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn an_answering_server_is_recorded_in_an_existing_config_only_after_a_yes() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let full = serde_json::to_string(&default_config().unwrap()).unwrap();
    let (base, server) = serve_models(&["m/one"], 4);
    let id = format!("local-{}", port_of(&base));
    for (answer, dry_run, why) in [
        (Some(true), true, "would ask first: an engine answers at "),
        (None, false, "no terminal to ask on. `darkmux init --engine-url http://127.0.0.1:"),
        (Some(false), false, "not confirmed. `darkmux init --engine-url http://127.0.0.1:"),
    ] {
        env.write_registry(EXAMPLE_PROFILES_JSON);
        fs::write(env.config(), &full).unwrap();
        let mut says = Says::new(answer);
        let r = init_asking(&InitOptions { dry_run, ..opts() }, &mut says).unwrap();
        let unrecorded = r.engine_unrecorded.unwrap_or_default();
        assert!(unrecorded.contains(why), "{unrecorded}");
        assert_eq!(fs::read_to_string(env.config()).unwrap(), full, "{why}");
        assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON, "{why}: no half record");
        assert_eq!(says.asked.is_empty(), dry_run, "a dry run asks nobody");
    }
    let mut yes = Says::new(Some(true));
    let r = init_asking(&opts(), &mut yes).unwrap();
    server.join().unwrap();
    assert_eq!(yes.asked.len(), 1, "{:?}", yes.asked);
    assert_eq!((r.engine_unrecorded, config_engine(&env)), (None, Some(id)));
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn an_existing_registry_beside_a_new_config_takes_the_engine_only_after_a_yes() {
    darkmux_types::run_in_own_process!();
    for (answer, dry_run, why) in [
        (Some(true), true, "would ask first: an engine answers at "),
        (None, false, "it changes an existing profiles.json, and there is no terminal to ask on. `darkmux init --engine-url "),
        (Some(false), false, "not confirmed. `darkmux init --engine-url "),
        (Some(true), false, ""),
    ] {
        let mut env = InitEnv::new();
        env.lms_missing();
        env.write_registry(EXAMPLE_PROFILES_JSON);
        let (base, server) = serve_models(&["m/one"], 1);
        let mut says = Says::new(answer);

        let r = init_asking(&InitOptions { dry_run, ..opts() }, &mut says).unwrap();
        server.join().unwrap();

        let unrecorded = r.engine_unrecorded.unwrap_or_default();
        assert!(unrecorded.contains(why), "{why}: {unrecorded}");
        assert!(r.config_created, "{why}: a missing config needs no question");
        assert_eq!(says.asked.len(), usize::from(!dry_run), "{why}: {:?}", says.asked);
        assert_eq!(env.config().exists(), !dry_run, "{why}");
        if why.is_empty() {
            for named in ["add that endpoint", "`m/one`", "remove the utility model binding"] {
                assert!(says.asked[0].contains(named), "{named} not in {:?}", says.asked);
            }
            assert_eq!(config_engine(&env), Some(format!("local-{}", port_of(&base))));
            assert_eq!(r.worker_model_filled.as_deref(), Some("m/one"));
            continue;
        }
        assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON, "{why}: byte-identical");
        assert!(dry_run || config_engine(&env).as_deref() == Some("lmstudio"), "{why}: no half record");
    }
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn an_engine_that_changes_only_a_new_config_is_recorded_without_a_question() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let (base, server) = serve_models(&["a/one", shipped_utility()], 1);
    let known = format!("\"endpoints\": {{ \"mine\": {{ \"url\": \"{base}\" }},");
    let registry = EXAMPLE_PROFILES_JSON.replacen("\"endpoints\": {", &known, 1);
    env.write_registry(&registry);
    let mut says = Says::new(Some(false));

    let r = init_asking(&opts(), &mut says).unwrap();
    server.join().unwrap();

    assert!(says.asked.is_empty(), "{:?}", says.asked);
    assert_eq!((r.engine_unrecorded, config_engine(&env).as_deref()), (None, Some("mine")));
    assert_eq!(env.read_registry(), registry);
}

/// A yes to the engine question, with `edit` made while it is open.
fn yes_to_the_engine_with(edit: impl Fn(&InitEnv, &str)) -> (InitEnv, InitReport, String) {
    let mut env = InitEnv::new();
    env.lms_missing();
    let full = serde_json::to_string(&default_config().unwrap()).unwrap();
    fs::write(env.config(), &full).unwrap();
    env.write_registry(EXAMPLE_PROFILES_JSON);
    let (_base, server) = serve_models(&["m/one"], 1);
    let mut yes = Says::new(Some(true));
    yes.meanwhile = Box::new(|| edit(&env, &full));
    let r = init_asking(&opts(), &mut yes).unwrap();
    server.join().unwrap();
    assert_eq!(yes.asked.len(), 1, "{:?}", yes.asked);
    drop(yes);
    (env, r, full)
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_registry_edited_while_the_engine_question_is_open_is_not_written_over() {
    darkmux_types::run_in_own_process!();
    let mine = format!("{EXAMPLE_PROFILES_JSON}\n\n");
    let (env, r, full) = yes_to_the_engine_with(|env, _| env.write_registry(&mine));
    let why = r.engine_unrecorded.unwrap_or_default();
    assert!(why.contains("profiles.json changed") && why.contains("nothing was written"), "{why}");
    assert_eq!(env.read_registry(), mine);
    assert_eq!(fs::read_to_string(env.config()).unwrap(), full, "no half record");
    let reason = r.worker_model_unfilled_reason.unwrap_or_default();
    assert!(reason.contains("an engine answers but is not recorded"), "no LM Studio advice: {reason}");
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn an_engine_set_while_the_question_is_open_is_not_written_over() {
    darkmux_types::run_in_own_process!();
    let theirs = |full: &str| full.replace("\"default_engine\":\"lmstudio\"", "\"default_engine\":\"theirs\"");
    let (env, r, full) = yes_to_the_engine_with(|env, full| fs::write(env.config(), theirs(full)).unwrap());
    let why = r.engine_unrecorded.unwrap_or_default();
    assert!(why.contains("config.json changed") && why.contains("nothing was written"), "{why}");
    assert_eq!(config_engine(&env).as_deref(), Some("theirs"));
    assert!(r.engine_offer.is_empty(), "theirs is not offered a replacement: {:?}", r.engine_offer);
    assert_eq!(fs::read_to_string(env.config()).unwrap(), theirs(&full));
    assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON, "no half record");
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_config_deleted_while_the_engine_question_is_open_is_not_recreated() {
    darkmux_types::run_in_own_process!();
    let (env, r, _) = yes_to_the_engine_with(|env, _| fs::remove_file(env.config()).unwrap());
    assert!(r.engine_unrecorded.is_some_and(|why| why.contains("config.json changed")));
    assert!(!env.config().exists());
    assert_eq!(env.read_registry(), EXAMPLE_PROFILES_JSON, "no half record");
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn the_engine_question_names_everything_a_yes_writes() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let full = serde_json::to_string(&default_config().unwrap()).unwrap();
    fs::write(env.config(), &full).unwrap();
    let (base, server) = serve_models(&["m/one"], 2);
    let id = format!("local-{}", port_of(&base));
    let mut no = Says::new(Some(false));
    init_asking(&opts(), &mut no).unwrap();
    let asked = no.asked.concat();
    let config = env.config().display().to_string();
    for named in [base.as_str(), &format!("`{id}`"), "`default_engine`", &config, "add that endpoint", "`m/one`", "remove the utility model binding"] {
        assert!(asked.contains(named), "{named} not in {asked}");
    }

    let known = format!("\"endpoints\": {{ \"mine\": {{ \"url\": \"{base}\" }},");
    env.write_registry(&EXAMPLE_PROFILES_JSON.replacen("\"endpoints\": {", &known, 1).replace(shipped_utility(), "m/one"));
    let mut no = Says::new(Some(false));
    init_asking(&opts(), &mut no).unwrap();
    server.join().unwrap();
    let asked = no.asked.concat();
    assert!(asked.contains("`mine`") && asked.contains("`m/one`"), "{asked}");
    assert!(!asked.contains("add that endpoint") && !asked.contains("utility"), "names only what it will write: {asked}");
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn the_skills_are_installed_before_the_question_is_asked() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    fs::write(env.config(), "{}\n").unwrap();
    let mut seen = false;
    let mut yes = Says::new(Some(true));
    yes.meanwhile = Box::new(|| {
        seen = env.skills_dir().join("darkmux-status/SKILL.md").is_file();
        let mut p = fs::metadata(env.config()).unwrap().permissions();
        p.set_readonly(true);
        fs::set_permissions(env.config(), p).unwrap();
    });
    let failed = init_asking(&opts(), &mut yes);
    drop(yes);
    assert!(failed.is_err(), "the config could not be written: {failed:?}");
    assert!(seen, "a Ctrl-C at the question leaves the skills refreshed");
}

/// Why: #3726.
#[test]
fn the_engine_question_and_its_refusals_hold_no_credential_from_the_url() {
    struct Says(Option<bool>, Vec<String>);
    impl Confirm for Says {
        fn confirm(&mut self, question: &str) -> Option<bool> {
            self.1.push(question.to_string());
            self.0
        }
    }
    let gone = Path::new("/nowhere/f.json");
    let files = EngineFiles { registry: gone, config: gone, registry_read: None, config_read: None, owned: false, named: false };
    let found = init_engine::Found::Server { id: None, url: "http://kain:s3cret@127.0.0.1:8081/v1".into(), models: vec!["m".into()] };
    let outcome = Outcome::Chosen { found, endpoint: Some("mine".into()), added: true, others: vec![], how: init_engine::How::Only };
    for (answer, dry_run) in [(None, true), (Some(false), false), (None, false)] {
        let mut says = Says(answer, Vec::new());
        let Err(refused) = ask_to_record(&outcome, "{}", &files, "registry", dry_run, &mut says) else { panic!("not recorded") };
        for text in says.1.iter().chain([&refused.why]) {
            assert!(!text.contains("s3cret") && text.contains("@127.0.0.1:8081/v1"), "{text}");
        }
    }
}

/// Why: #3287.
#[test]
#[serial_test::serial]
fn the_configured_server_is_the_one_models_are_planned_from() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    fs::write(env.config(), r#"{ "default_engine": "mlx" }"#).unwrap();
    let report = InitReport::default();

    env.write_registry(EXAMPLE_PROFILES_JSON);
    let ModelsEngine::Server { name, models } = models_engine(&report, &env.registry(), &env.config()) else {
        panic!("a server is configured")
    };
    let why = models.unwrap_err();
    assert_eq!(name, "mlx");
    assert!(why.contains("the default engine `mlx` is not an endpoint in"), "{why}");

    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://kain:s3cret@{}/v1", dead.local_addr().unwrap());
    drop(dead);
    env.write_registry(&crate::init_engine::add_endpoint(EXAMPLE_PROFILES_JSON, "mlx", &dead_url).unwrap());
    let ModelsEngine::Server { models, .. } = models_engine(&report, &env.registry(), &env.config()) else {
        panic!("a server is configured")
    };
    let why = models.unwrap_err();
    assert!(why.contains(&format!("did not answer `GET /models` at {}", redact_url(&dead_url))) && !why.contains("s3cret"), "{why}");

    let (base, server) = serve_models(&["m/one"], 1);
    env.write_registry(&crate::init_engine::add_endpoint(EXAMPLE_PROFILES_JSON, "mlx", &base).unwrap());
    let ModelsEngine::Server { models, .. } = models_engine(&report, &env.registry(), &env.config()) else {
        panic!("a server is configured")
    };
    server.join().unwrap();
    assert_eq!(models, Ok(vec!["m/one".to_string()]));

    fs::write(env.config(), r#"{ "default_engine": " LMStudio " }"#).unwrap();
    assert!(matches!(models_engine(&report, &env.registry(), &env.config()), ModelsEngine::Lmstudio));
}

// ── #3143 item 5: a run that will fail writes nothing first ──────────────

/// Why: #3143.
#[test]
#[serial_test::serial]
fn a_refused_input_fails_init_before_anything_is_written() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);
    let claude_md = env.doc("CLAUDE.md");
    let agents_md = env.doc("AGENTS.md");
    fs::create_dir_all(claude_md.parent().unwrap()).unwrap();
    let no_end = |header: &str| format!("# Project\n\n{header}\n\nno end marker here.\n");
    fs::write(&claude_md, no_end(CLAUDE_MD_HEADER)).unwrap();
    fs::write(&agents_md, no_end(AGENTS_MD_HEADER)).unwrap();

    let cases: Vec<(&str, InitOptions, String)> = vec![
        (
            "malformed CLAUDE.md",
            InitOptions { with_claude_md: Some(claude_md.clone()), force: true, ..opts() },
            claude_md.display().to_string(),
        ),
        (
            "malformed AGENTS.md",
            InitOptions { with_agents_md: Some(agents_md.clone()), force: true, ..opts() },
            agents_md.display().to_string(),
        ),
        ("bad --engine-url", InitOptions { engine_url: Some("not-a-url".into()), ..opts() }, "--engine-url".into()),
    ];
    for (label, o, names) in cases {
        let err = init(&o).expect_err(label);
        assert!(format!("{err:#}").contains(&names), "{label}: the error names {names}: {err:#}");
        for p in [env.registry(), env.config(), env.settings(), env.skills_dir()] {
            assert!(!p.exists(), "{label}: {} was written before the refusal", p.display());
        }
    }
    assert_eq!(fs::read_to_string(&claude_md).unwrap(), no_end(CLAUDE_MD_HEADER));
    assert_eq!(fs::read_to_string(&agents_md).unwrap(), no_end(AGENTS_MD_HEADER));

    fs::create_dir_all(env.settings().parent().unwrap()).unwrap();
    fs::write(env.settings(), "[]\n").unwrap();
    let err = init(&InitOptions { with_hook: true, ..opts() }).expect_err("settings.json is a list");
    assert!(format!("{err:#}").contains(&env.settings().display().to_string()), "names the settings file: {err:#}");
    for p in [env.registry(), env.config(), env.skills_dir()] {
        assert!(!p.exists(), "settings.json: {} was written before the refusal", p.display());
    }
    assert_eq!(fs::read_to_string(env.settings()).unwrap(), "[]\n");
}

/// Why: #3569.
#[test]
#[serial_test::serial]
fn init_lists_an_installed_engine_and_adds_it_only_when_confirmed() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.install_rec();
    let mine = example_without_placeholder();
    env.write_registry(&mine);

    let r = init(&opts()).unwrap();
    let found = r.detected.expect("detection ran");
    assert_eq!(found.detected.len(), 1, "{found:?}");
    assert!(found.detected[0].can_add, "{found:?}");
    assert!(r.engine_add.is_none());

    let r = init(&InitOptions { add_engine: Some("flint".into()), ..opts() }).unwrap();
    let (outcome, path) = r.engine_add.expect("an add was asked for");
    assert_eq!(path, env.registry());
    match outcome {
        crate::init_detect::AddOutcome::NotWritten { planned, why } => {
            assert!(why.contains("no terminal"), "{why}");
            assert_eq!((planned.endpoint.as_str(), planned.model.as_str()), ("flint", "flint-int4"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(env.read_registry(), mine, "nothing written without a confirmation");

    let r = init(&InitOptions { add_engine: Some("tensorfold".into()), ..opts() }).unwrap();
    assert!(matches!(r.engine_add, Some((crate::init_detect::AddOutcome::Refused(ref m), _)) if m.contains("not installed")));
    assert!(init(&InitOptions { add_engine: Some("ollama".into()), ..opts() }).is_err(), "refused before any write");
}

/// Why: #3569.
#[test]
#[serial_test::serial]
fn a_symlinked_registry_stays_a_link_when_init_fills_it() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let real = env.home.path().join("dotfiles-profiles.json");
    fs::write(&real, EXAMPLE_PROFILES_JSON).unwrap();
    fs::create_dir_all(env.registry().parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, env.registry()).unwrap();
    env.lms(&[model("tiny-llm", TINY, "llm")], &[]);

    let r = init_saying_yes().unwrap();

    assert_eq!(r.worker_model_filled.as_deref(), Some("tiny-llm"));
    assert!(fs::symlink_metadata(env.registry()).unwrap().file_type().is_symlink(), "still a link");
    assert!(fs::read_to_string(&real).unwrap().contains("tiny-llm"));
}

// ── a registry `init` did not create ──────────────────────────────────────

impl InitEnv {
    fn xdg_registry(&self, text: &str) -> PathBuf {
        let path = self.home.path().join(".config").join("darkmux").join("profiles.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// `~/.darkmux`, with `DARKMUX_HOME` unset.
    fn default_root(&mut self) -> PathBuf {
        self.unset("DARKMUX_HOME");
        self.home.path().join(".darkmux")
    }
}

fn left(why: LeftWhy, changes: &[String]) -> RegistryLeft {
    RegistryLeft { why, changes: changes.to_vec() }
}

/// Why: #3725.
#[test]
#[serial_test::serial]
fn init_leaves_a_registry_it_did_not_create_byte_identical_and_names_what_it_would_change() {
    darkmux_types::run_in_own_process!();
    let nothing: Vec<Value> = Vec::new();
    let one_llm = vec![model("tiny-llm", TINY, "llm"), model("other-4b", 2 * GB, "llm")];
    let unbind = format!("remove the utility model binding (`{}`): this machine cannot serve it", shipped_utility());
    let rebind = format!("bind the utility model `other-4b` in place of `{}`", shipped_utility());
    let fill = "name `other-4b` as the worker model in place of `<your-worker-model-id>` in profiles `fast`, `balanced` and `deep`".to_string();
    let cases = [
        (example_without_placeholder(), nothing, vec![unbind]),
        (EXAMPLE_PROFILES_JSON.to_string(), one_llm, vec![fill, rebind]),
    ];
    for home_set in [false, true] {
        for (registry, catalog, changes) in &cases {
            let mut env = InitEnv::new();
            let root = if home_set { env.state.join("") } else { env.default_root() };
            let xdg = env.xdg_registry(registry);
            env.lms(catalog, &["other-4b"]);

            let r = init(&opts()).unwrap();

            let label = format!("DARKMUX_HOME set: {home_set}, {changes:?}");
            assert_eq!(r.profile_registry_path.as_deref(), Some(xdg.as_path()), "{label}");
            assert!(r.profile_registry_already_present && !r.profile_registry_created, "{label}");
            assert_eq!(&fs::read_to_string(&xdg).unwrap(), registry, "{label}: byte-identical");
            assert!(!root.join("profiles.json").exists(), "{label}: no second registry shadows it");
            assert!(root.join("config.json").is_file(), "{label}: the rest of init still ran");
            assert_eq!(r.registry_left.as_ref(), Some(&left(LeftWhy::NotCreatedByInit, changes)), "{label}");
            assert_eq!(r.worker_model_filled, None, "{label}");
            assert_eq!(r.utility_model_filled, None, "{label}");
            assert_eq!(r.utility_model_n_ctx, None, "{label}");
            assert_eq!(r.utility_model_unregistered_reason, None, "{label}");
        }
    }
}

/// Why: #3725.
#[test]
#[serial_test::serial]
fn init_adds_an_endpoint_to_a_registry_it_did_not_create_only_when_engine_url_names_it() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    let xdg = env.xdg_registry(EXAMPLE_PROFILES_JSON);
    let (base, server) = serve_models(&["m/one"], 1);
    env.lms_missing();

    let r = init(&opts()).unwrap();
    server.join().unwrap();

    assert_eq!(fs::read_to_string(&xdg).unwrap(), EXAMPLE_PROFILES_JSON);
    let why = r.engine_unrecorded.expect("the endpoint is not recorded");
    assert!(why.contains(&xdg.display().to_string()) && why.contains(&base), "{why}");
    assert!(why.contains(&format!("darkmux init --engine-url {base}")), "{why}");
    let cfg: Value = serde_json::from_str(&fs::read_to_string(env.config()).unwrap()).unwrap();
    assert_eq!(cfg["default_engine"], "lmstudio", "an engine with no endpoint is never the default");

    let (base, server) = serve_models(&["m/one"], 1);
    let r = init(&InitOptions { engine_url: Some(base.clone()), ..opts() }).unwrap();
    server.join().unwrap();

    assert_eq!(r.engine_unrecorded, None);
    let text = fs::read_to_string(&xdg).unwrap();
    assert!(text.contains(&base), "the flag is consent to add the endpoint");
    assert!(has_placeholder_slot(&text), "but not to fill the models");
    assert_eq!(utility_in(&text), shipped_utility());
    assert!(r.registry_left.is_some_and(|l| l.changes.iter().any(|l| l.contains("`m/one`"))));
    assert!(!env.registry().exists());
}

/// Why: #3725.
#[test]
#[serial_test::serial]
fn a_registry_that_would_not_change_is_left_with_nothing_to_name() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.xdg_registry(&example_without_placeholder());
    env.lms(&[model("tiny-llm", TINY, "llm"), model(shipped_utility(), 2 * GB, "llm")], &[]);

    assert_eq!(init(&opts()).unwrap().registry_left, Some(left(LeftWhy::NotCreatedByInit, &[])));

    let root = env.registry();
    fs::write(&root, example_without_placeholder()).unwrap();
    assert_eq!(init(&opts()).unwrap().registry_left, None, "darkmux's own registry");
}

#[test]
fn the_registry_lines_say_which_file_is_in_use_and_what_was_left_out() {
    let path = Path::new("/h/.config/darkmux/profiles.json");
    let lines = |r: &InitReport| registry_lines(path, r);
    let left_for = |why| InitReport {
        registry_left: Some(left(why, &["do a thing".to_string()])),
        profile_registry_already_present: true,
        ..Default::default()
    };
    let not_ours = "profile registry: in use at /h/.config/darkmux/profiles.json, which init did not create; ";
    let heads = [
        (LeftWhy::NotCreatedByInit, format!("{not_ours}left as it is")),
        (LeftWhy::Declined, "profile registry: left as it is at /h/.config/darkmux/profiles.json: not confirmed".to_string()),
        (
            LeftWhy::NoTerminal,
            "profile registry: left as it is at /h/.config/darkmux/profiles.json: it already existed, and there is no terminal to ask on".to_string(),
        ),
        (
            LeftWhy::WouldAsk,
            "profile registry: already present at /h/.config/darkmux/profiles.json; a run on a terminal would ask before any change to its models".to_string(),
        ),
    ];
    for (why, head) in heads {
        assert_eq!(lines(&left_for(why)), [head, "  init would do a thing; edit the file to do it".to_string()]);
    }
    assert_eq!(
        lines(&left_for(LeftWhy::WouldFill)),
        [
            "profile registry: already present at /h/.config/darkmux/profiles.json; `--engine-url` is the yes, so a run would change its models without asking",
            "  it would do a thing",
        ]
    );
    let named = |added, unrecorded: Option<&str>| {
        let found = crate::init_engine::Found::Server { id: None, url: "http://h/v1".into(), models: vec![] };
        let engine = Outcome::Chosen { found, endpoint: Some("h".into()), added, others: vec![], how: crate::init_engine::How::Only };
        lines(&InitReport { engine: Some(engine), engine_unrecorded: unrecorded.map(String::from), ..left_for(LeftWhy::NotCreatedByInit) }).remove(0)
    };
    assert_eq!(named(true, None), format!("{not_ours}only the `--engine-url` endpoint is added to it"));
    assert_eq!(named(false, None), format!("{not_ours}left as it is"));
    assert_eq!(named(true, Some("refused")), format!("{not_ours}left as it is"));
    let present = InitReport { profile_registry_already_present: true, ..Default::default() };
    assert_eq!(lines(&present), ["profile registry: already present at /h/.config/darkmux/profiles.json"]);
    let created = InitReport { profile_registry_created: true, ..Default::default() };
    assert_eq!(lines(&created), ["profile registry: created at /h/.config/darkmux/profiles.json"]);
    assert!(lines(&InitReport::default()).is_empty());
}

#[test]
fn a_utility_change_names_the_window_and_the_binding_only_when_they_moved() {
    let sized = set_utility_binding(EXAMPLE_PROFILES_JSON, shipped_utility(), Some(4096)).unwrap();
    assert_eq!(utility_changes(EXAMPLE_PROFILES_JSON, &sized), ["size the utility model's window to 4096 tokens"]);
    assert!(utility_changes(EXAMPLE_PROFILES_JSON, EXAMPLE_PROFILES_JSON).is_empty());
    assert!(utility_changes("{}", "{}").is_empty());
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn an_existing_registry_is_filled_only_after_a_yes() {
    darkmux_types::run_in_own_process!();
    let changes = [
        "name `other-4b` as the worker model in place of `<your-worker-model-id>` in profiles `fast`, `balanced` and `deep`".to_string(),
        format!("bind the utility model `other-4b` in place of `{}`", shipped_utility()),
    ];
    for (answer, why) in [(Some(true), None), (Some(false), Some(LeftWhy::Declined)), (None, Some(LeftWhy::NoTerminal))] {
        let env = InitEnv::new();
        env.lms(&[], &[]);
        init(&opts()).unwrap();
        env.write_registry(EXAMPLE_PROFILES_JSON);
        env.lms(&[model("tiny-llm", TINY, "llm"), model("other-4b", 2 * GB, "llm")], &["other-4b"]);
        let mut says = Says::new(answer);

        let r = init_asking(&opts(), &mut says).unwrap();

        let question = format!(
            "darkmux init: {} already exists. Should init {} and {}?", env.registry().display(), changes[0], changes[1]
        );
        assert_eq!(says.asked, [question], "{answer:?}");
        assert_eq!(r.registry_left, why.map(|w| left(w, &changes)), "{answer:?}");
        let filled = why.is_none().then_some("other-4b");
        assert_eq!(r.worker_model_filled.as_deref(), filled, "{answer:?}");
        assert_eq!(r.utility_model_filled.as_deref(), filled, "{answer:?}");
        assert_eq!(env.read_registry() == EXAMPLE_PROFILES_JSON, why.is_some(), "{answer:?}");
        assert_eq!(first_fix(&r).is_some(), why.is_some(), "an unfilled registry is said again at the end: {answer:?}");
    }
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_registry_edited_while_the_fill_question_is_open_is_not_written_over() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    env.lms(&[], &[]);
    init(&opts()).unwrap();
    env.write_registry(EXAMPLE_PROFILES_JSON);
    env.lms(&[model("other-4b", 2 * GB, "llm")], &["other-4b"]);
    let mine = format!("{EXAMPLE_PROFILES_JSON}\n\n");
    let mut yes = Says::new(Some(true));
    yes.meanwhile = Box::new(|| env.write_registry(&mine));

    let r = init_asking(&opts(), &mut yes).unwrap();
    drop(yes);

    assert_eq!(env.read_registry(), mine);
    assert_eq!((r.worker_model_filled, r.utility_model_filled), (None, None));
    assert!(r.worker_model_unfilled_reason.is_some());
}

/// Why: #3725, #3962.
#[test]
#[serial_test::serial]
fn a_dry_run_says_which_registry_it_would_leave_or_ask_about() {
    darkmux_types::run_in_own_process!();
    let left_by = |env: &InitEnv| {
        env.lms(&[model("other-4b", 2 * GB, "llm")], &[]);
        init(&InitOptions { dry_run: true, ..opts() }).unwrap().registry_left
    };
    let env = InitEnv::new();
    assert_eq!(left_by(&env), None, "no registry yet");
    let filled = example_without_placeholder();
    env.write_registry(&filled);
    assert_eq!(left_by(&env), Some(left(LeftWhy::WouldAsk, &[])), "the shipped utility binding is init's to change");
    env.write_registry(&filled.replace(shipped_utility(), "operator/utility"));
    assert_eq!(left_by(&env), None, "a hand-set utility");
    let binding = format!("\"id\": \"{}\"", shipped_utility());
    let served_elsewhere = filled.replace(&binding, &format!("{binding}, \"endpoint\": \"azure-openai\""));
    assert_ne!(served_elsewhere, filled);
    env.write_registry(&served_elsewhere);
    assert_eq!(left_by(&env), None, "a utility on an endpoint darkmux does not manage");
    env.write_registry(EXAMPLE_PROFILES_JSON);
    assert_eq!(left_by(&env), Some(left(LeftWhy::WouldAsk, &[])));
    let env = InitEnv::new();
    env.xdg_registry(EXAMPLE_PROFILES_JSON);
    assert_eq!(left_by(&env), Some(left(LeftWhy::NotCreatedByInit, &[])));
}

/// Why: #3725, #3962.
#[test]
#[serial_test::serial]
fn the_engine_question_names_no_fill_for_a_registry_init_did_not_create() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let xdg = env.xdg_registry(EXAMPLE_PROFILES_JSON);
    let found = crate::init_engine::Found::Server { id: None, url: "http://127.0.0.1:9/v1".into(), models: vec!["m/one".into()] };
    let says = |owned, named| {
        let config = env.config();
        writes_if_picked(&found, &EngineFiles::read(&xdg, &config, owned, named))
    };
    let fill = "name `m/one` as the worker model in place of `<your-worker-model-id>` in profiles `fast`, `balanced` and `deep`";
    assert!(says(true, false).unwrap().contains(fill));
    assert_eq!(says(false, false), None, "the endpoint would be refused");
    let named = says(false, true).unwrap();
    assert!(named.contains("add that endpoint") && !named.contains("model"), "{named}");
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_menu_line_promises_nothing_when_the_record_would_be_refused() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.write_registry(EXAMPLE_PROFILES_JSON);
    let (registry, config) = (env.registry(), env.config());
    let found = crate::init_engine::Found::Server { id: None, url: "http://127.0.0.1:9/v1".into(), models: vec!["m/one".into()] };
    let says = || writes_if_picked(&found, &EngineFiles::read(&registry, &config, true, false));
    assert!(says().is_some());
    env.set("DARKMUX_PROFILES", env.home.path().join("other.json").into_os_string());
    assert_eq!(says(), None);
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_dry_run_with_engine_url_names_the_changes_the_run_then_makes_without_asking() {
    darkmux_types::run_in_own_process!();
    let unbind = format!("remove the utility model binding (`{}`): this machine cannot serve it", shipped_utility());
    let fill = "name `m/one` as the worker model in place of `<your-worker-model-id>` in profiles `fast`, `balanced` and `deep`";
    for (registry, changes) in [
        (EXAMPLE_PROFILES_JSON.replace(PLACEHOLDER_MODEL_ID, "m/one"), vec![unbind.clone()]),
        (EXAMPLE_PROFILES_JSON.to_string(), vec![fill.to_string(), unbind.clone()]),
        (EXAMPLE_PROFILES_JSON.replace(PLACEHOLDER_MODEL_ID, "m/one").replace(shipped_utility(), "my/utility"), vec![]),
    ] {
        let mut env = InitEnv::new();
        env.lms_missing();
        env.write_registry(&registry);
        fs::write(env.config(), serde_json::to_string(&default_config().unwrap()).unwrap()).unwrap();
        let (base, server) = serve_models(&["m/one"], 2);
        let named = |dry_run| InitOptions { engine_url: Some(base.clone()), dry_run, ..opts() };

        let dry = init(&named(true)).unwrap();
        assert_eq!(dry.registry_left, (!changes.is_empty()).then(|| left(LeftWhy::WouldFill, &changes)));
        assert_eq!(env.read_registry(), registry, "a dry run writes nothing");

        let mut says = Says::new(Some(false));
        let real = init_asking(&named(false), &mut says).unwrap();
        server.join().unwrap();
        assert!(says.asked.is_empty(), "{:?}", says.asked);
        assert_eq!(real.registry_left, None);
        assert_eq!(real.worker_model_filled.is_some(), changes.iter().any(|c| c == fill));
        assert_eq!(real.utility_model_unregistered_reason.is_some(), changes.contains(&unbind));
    }
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_dry_run_with_a_refused_engine_url_still_says_a_run_would_ask() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    env.write_registry(EXAMPLE_PROFILES_JSON);
    env.set("DARKMUX_DEFAULT_ENGINE", "lmstudio".into());
    let (base, server) = serve_models(&["m/one"], 1);
    let r = init(&InitOptions { engine_url: Some(base), dry_run: true, ..opts() }).unwrap();
    server.join().unwrap();
    assert!(r.engine_unrecorded.is_some());
    assert_eq!(r.registry_left, Some(left(LeftWhy::WouldAsk, &[])));
}

const UTILITY_NAMED_PROFILE: &str = r#"{ "profiles": {
  "utility": { "models": [ { "id": "qwen/qwen3-4b-instruct-2507", "n_ctx": 32000 } ] },
  "deep": { "models": [ { "id": "<your-worker-model-id>", "n_ctx": 200000 } ] } },
  "default_profile": "deep" }
"#;

/// Why: #3962.
#[test]
#[serial_test::serial]
fn a_profile_named_utility_is_not_the_utility_binding() {
    darkmux_types::run_in_own_process!();
    assert_eq!(utility_value_span(UTILITY_NAMED_PROFILE), None);
    assert_eq!(utility_n_ctx_span(UTILITY_NAMED_PROFILE), None);
    assert_eq!(remove_utility_binding(UTILITY_NAMED_PROFILE), None);
    for served in ["m/one", "qwen3-4b-instruct-2507"] {
        let mut env = InitEnv::new();
        env.lms_missing();
        env.write_registry(UTILITY_NAMED_PROFILE);
        let (_base, server) = serve_models(&[served], 1);
        let mut yes = Says::new(Some(true));

        let r = init_asking(&opts(), &mut yes).unwrap();
        server.join().unwrap();

        let asked = yes.asked.concat();
        assert!(asked.contains("in profile `deep`") && !asked.contains("utility"), "{asked}");
        assert_eq!((r.utility_model_filled, r.utility_model_unregistered_reason), (None, None));
        let after: Value = serde_json::from_str(&env.read_registry()).expect("still valid JSON");
        assert_eq!(after["profiles"]["utility"]["models"][0]["id"], shipped_utility());
        assert_eq!(after["profiles"]["deep"]["models"][0]["id"], served);
    }
}

/// Why: #3962.
#[test]
fn the_utility_edits_find_the_binding_among_lookalikes_and_keep_every_other_byte() {
    let head = r#"{ "note": "\"utility\": { \"id\": 1 }", "utility": {"id": "top"},
  "profiles": { "utility": { "models": [ {"id": "u", "utility": {"id": "deep"}} ] } },
  "internal" : { "#;
    let with = |binding: &str, tail: &str| format!("{head}{binding}{tail}");
    let text = with(r#""utility" : { "n_ctx": 9, "extra": "a } b", "id":"u" }"#, "}  }\n");
    assert_eq!(utility_in(&text), "u");
    assert_eq!(
        set_utility_binding(&text, "a\"b", Some(12)).unwrap(),
        with(r#""utility" : { "n_ctx": 12, "extra": "a } b", "id":"a\"b" }"#, "}  }\n")
    );
    let removed = remove_utility_binding(&text).unwrap();
    assert_eq!(removed, format!("{}{}", head.trim_end(), "}  }\n"));
    assert_eq!(serde_json::from_str::<Value>(&removed).unwrap()["internal"], serde_json::json!({}));
}

/// Why: #3962.
#[test]
fn the_worker_fill_changes_only_the_profiles_it_names() {
    let slot = |id: &str| format!("\"id\": \"{id}\"");
    let filled = fill_placeholder_models(EXAMPLE_PROFILES_JSON, "m/one").unwrap();
    assert_eq!(filled, EXAMPLE_PROFILES_JSON.replace(&slot(PLACEHOLDER_MODEL_ID), &slot("m/one")));
    let comment = |t: &str| serde_json::from_str::<Value>(t).unwrap()["_comment"].clone();
    assert_eq!(comment(&filled), comment(EXAMPLE_PROFILES_JSON));

    let partly = EXAMPLE_PROFILES_JSON.replacen(&slot(PLACEHOLDER_MODEL_ID), &slot("my/model"), 1);
    assert_eq!(placeholder_profiles(&partly), ["balanced", "deep"]);
    let filled = fill_placeholder_models(&partly, "m/one").unwrap();
    assert_eq!(filled, partly.replace(&slot(PLACEHOLDER_MODEL_ID), &slot("m/one")));

    let default_too = r#"{"profiles":{"p":{"description":"<your-worker-model-id>","models":[{"id":"<your-worker-model-id>"}],"default_model":"<your-worker-model-id>"}}}"#;
    assert_eq!(
        fill_placeholder_models(default_too, "m").unwrap(),
        r#"{"profiles":{"p":{"description":"<your-worker-model-id>","models":[{"id":"m"}],"default_model":"m"}}}"#
    );
}

/// Why: #3962.
#[test]
#[serial_test::serial]
fn the_engine_question_names_only_the_profiles_still_holding_the_placeholder() {
    darkmux_types::run_in_own_process!();
    let mut env = InitEnv::new();
    env.lms_missing();
    let placeholder = format!("\"id\": \"{PLACEHOLDER_MODEL_ID}\"");
    env.write_registry(&EXAMPLE_PROFILES_JSON.replacen(&placeholder, "\"id\": \"my/model\"", 1));
    let (_base, server) = serve_models(&["m/one"], 1);
    let mut yes = Says::new(Some(true));

    let r = init_asking(&opts(), &mut yes).unwrap();
    server.join().unwrap();

    let asked = yes.asked.concat();
    assert!(asked.contains("in profiles `balanced` and `deep`") && !asked.contains("`fast`"), "{asked}");
    assert_eq!(r.worker_profiles_filled, ["balanced", "deep"]);
    let after: Value = serde_json::from_str(&env.read_registry()).unwrap();
    let ids = ["fast", "balanced", "deep"].map(|p| after["profiles"][p]["models"][0]["id"].clone());
    assert_eq!(ids, ["my/model", "m/one", "m/one"]);
}

/// Why: #3962.
#[test]
fn a_registry_write_that_breaks_the_file_or_changes_more_than_its_fill_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("profiles.json");
    let before = EXAMPLE_PROFILES_JSON;
    fs::write(&path, before).unwrap();
    let filled = fill_placeholder_models(before, "m/one").unwrap();
    let unbind = UtilityPlan::Unbind(String::new());
    let worker = Fill { worker: Some("m/one"), utility: None };
    for (text, fill, why) in [
        (filled.replacen('}', "", 1), worker, "no longer parse"),
        (before.replace(PLACEHOLDER_MODEL_ID, "m/one"), worker, "exactly the values"),
        (before.to_string(), worker, "exactly the values"),
        (filled.clone(), Fill { worker: Some("m/two"), utility: None }, "exactly the values"),
        (filled.clone(), Fill { worker: Some("m/one"), utility: Some(&unbind) }, "exactly the values"),
    ] {
        for mut edit in [RegistryEdit::in_place(&path), RegistryEdit::draft_of(&path, before)] {
            let refused = edit.write(before, &text, fill).unwrap_err();
            assert!(refused.contains("was not written") && refused.contains(why), "{refused}");
            assert_eq!(edit.read().unwrap(), before);
        }
    }
    RegistryEdit::in_place(&path).write(before, &filled, worker).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), filled);
}

/// What `init` writes on a clean machine passes the preflight every dispatch runs. Why: #4010.
#[test]
#[serial_test::serial]
fn a_fresh_init_can_dispatch() {
    darkmux_types::run_in_own_process!();
    use darkmux_types::config_enum::Scope;
    let env = InitEnv::new();
    env.lms(&[model("worker-30b", 20_000_000_000, "llm"), model("qwen3-4b-instruct-2507", 2_000_000_000, "llm")], &[]);
    init(&opts()).unwrap();
    assert!(env.read_registry().contains("https://<your-resource>"), "the sample ships unfilled, or this proves nothing");
    for scope in [Scope::Dispatch, Scope::MissionLaunch, Scope::LabRun] {
        darkmux_profiles::preflight(scope).unwrap_or_else(|e| panic!("{scope:?} refuses a fresh install: {e}"));
    }
}

/// darkmux loads the utility model itself, so finding it loaded is no operator's choice of worker. Why: #4010.
#[test]
#[serial_test::serial]
fn a_loaded_utility_model_is_not_taken_as_the_worker() {
    darkmux_types::run_in_own_process!();
    let env = InitEnv::new();
    let catalog = [model("worker-4gb", 4_000_000_000, "llm"), model("qwen3-4b-instruct-2507", 2_000_000_000, "llm")];
    env.lms(&catalog, &["darkmux:qwen3-4b-instruct-2507"]);
    assert_eq!(init(&opts()).unwrap().worker_model_filled.as_deref(), Some("worker-4gb"));
}
