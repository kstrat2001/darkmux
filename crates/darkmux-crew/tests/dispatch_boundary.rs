//! (#316, #3136) Boundary pins for `dispatch_internal::dispatch` and its telemetry sampler, through doubles only.
//! They pin behavior as it is, each oddity marked ODDITY; the oddities and what this cannot see are in #3237.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use darkmux_crew::dispatch::{dispatch, CompactionDispatchArgs, DispatchOpts, DispatchResult};
use darkmux_flow::FlowAction;
use darkmux_types::session_id::{RunId, SessionId};
use darkmux_types::test_isolation::IsolatedState;
use serde_json::{json, Value};
use serial_test::serial;


/// Each test in a process of its own, with `--nocapture`: `dispatch()` resolves some state once per process,
/// and these tests read the host's stderr from fd 2.
macro_rules! own_process {
    () => {{
        fn own_process_marker() {}
        if !darkmux_types::test_isolation::is_own_process() {
            let test = darkmux_types::test_isolation::test_name_from_marker(std::any::type_name_of_val(&own_process_marker));
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test.as_str(), "--exact", "--test-threads=1", "--nocapture"])
                .env(darkmux_types::test_isolation::OWN_PROCESS_VAR, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.lines().any(|l| l.starts_with("test result: ok. 1 passed; 0 failed;")),
                "`{test}` failed in its own process ({}):\n{stdout}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
    }};
}

const FAKE_DOCKER: &str = r#"#!/bin/sh
state="${FAKE_DOCKER_STATE_DIR:?the fake docker needs FAKE_DOCKER_STATE_DIR}"
mkdir -p "$state/docker-calls"
n=$(ls "$state/docker-calls" | wc -l | tr -d ' ')
f="$state/docker-calls/$(printf '%04d-%s' "$n" "$$")"
for a in "$@"; do printf '%s\0' "$a"; done > "$f"
case "$1" in
  version)
    if [ -f "$state/docker-version-fail" ]; then cat "$state/docker-version-fail" >&2; exit 1; fi
    echo 27.0.0; exit 0 ;;
  image)
    for last; do :; done
    if [ -f "$state/docker-labels" ]; then
      while IFS= read -r entry; do
        case "$entry" in "$last="*) echo "sha256:id-of-$last|${entry#"$last="}"; exit 0 ;; esac
      done < "$state/docker-labels"
    fi
    echo "Error response from daemon: No such image: $last" >&2; exit 1 ;;
  pull) echo 'pull denied' >&2; exit 1 ;;
  create) echo fakecid; exit 0 ;;
  cp) for last; do :; done; printf '#!/bin/sh\n' > "$last"; exit 0 ;;
  run)
    if [ -f "$state/run-refuses-stdin" ]; then exit 1; fi
    case " $* " in *" -i "*) cat > "$state/docker.stdin" ;; esac
    out=""
    for a; do case "$a" in *:/darkmux-out) out="${a%:/darkmux-out}" ;; esac; done
    if [ -n "$out" ] && [ -f "$state/trajectory.jsonl" ]; then
      mkdir -p "$out/.darkmux-runtime"
      cp "$state/trajectory.jsonl" "$out/.darkmux-runtime/trajectory.jsonl"
    fi
    if [ -f "$state/run-script" ]; then . "$state/run-script"; fi
    if [ -f "$state/run-stdout" ]; then cat "$state/run-stdout"; fi
    if [ -f "$state/run-stderr" ]; then cat "$state/run-stderr" >&2; fi
    if [ -f "$state/run-exit" ]; then exit "$(cat "$state/run-exit")"; fi
    exit 0 ;;
esac
exit 0
"#;

const FAKE_LMS: &str = r#"#!/bin/sh
state="${FAKE_DOCKER_STATE_DIR:?the fake lms needs FAKE_DOCKER_STATE_DIR}"
echo "$*" >> "$state/lms.log"
case "$1" in
  ps)
    if [ -f "$state/lms-ps.json" ]; then cat "$state/lms-ps.json"; else echo '[]'; fi
    exit 0 ;;
  load)
    if [ -f "$state/lms-load-fail" ]; then cat "$state/lms-load-fail" >&2; exit 1; fi
    if [ -f "$state/lms-ps-after-load.json" ]; then cp "$state/lms-ps-after-load.json" "$state/lms-ps.json"; fi
    exit 0 ;;
  unload)
    if [ -f "$state/lms-ps-after-unload.json" ]; then cp "$state/lms-ps-after-unload.json" "$state/lms-ps.json"; fi
    exit 0 ;;
  server)
    if [ "$2" = start ] && [ -f "$state/lms-server-after-start.json" ]; then cp "$state/lms-server-after-start.json" "$state/lms-server.json"; fi
    if [ "$2" = status ] && [ -f "$state/lms-server.json" ]; then cat "$state/lms-server.json"; fi
    exit 0 ;;
esac
if [ "$1" = ls ]; then echo '[]'; fi
exit 0
"#;

/// Written once per target dir and published atomically: a half-written fake is an exec failure.
fn fake_bin() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("crew-dispatch-boundary-fakes");
    fs::create_dir_all(&dir).unwrap();
    for (name, body) in [("docker", FAKE_DOCKER), ("lms", FAKE_LMS)] {
        darkmux_types::test_isolation::publish_executable(&dir, name, body);
    }
    dir
}

#[derive(Default)]
struct Env(Vec<(String, Option<OsString>)>);

impl Env {
    fn set(&mut self, key: &str, value: impl AsRef<std::ffi::OsStr>) {
        self.0.push((key.to_string(), std::env::var_os(key)));
        // SAFETY: every caller holds #[serial]; `dispatch()` joins the threads
        // it spawns on every ordinary exit before this guard is dropped.
        unsafe { std::env::set_var(key, value) };
    }
    fn remove(&mut self, key: &str) {
        self.0.push((key.to_string(), std::env::var_os(key)));
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for (k, v) in self.0.drain(..).rev() {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(&k, v),
                    None => std::env::remove_var(&k),
                }
            }
        }
    }
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Rig {
    // Declared first so it drops (restoring env) before the state root goes.
    _env: Env,
    state: IsolatedState,
    fakes: PathBuf,
    pub profiles: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        let state = IsolatedState::new();
        let fakes = state.join("fakes");
        let tmp = state.join("tmp");
        fs::create_dir_all(&fakes).unwrap();
        fs::create_dir_all(&tmp).unwrap();
        let profiles = state.join("profiles.json");
        fs::write(
            &profiles,
            json!({"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}},"default_profile":"fast"})
                .to_string(),
        )
        .unwrap();
        let mut env = Env::default();
        let path = std::env::var("PATH").unwrap_or_default();
        env.set("PATH", format!("{}:{path}", fake_bin().display()));
        env.set("DARKMUX_LMS_BIN", fake_bin().join("lms"));
        env.set("FAKE_DOCKER_STATE_DIR", &fakes);
        env.set("TMPDIR", &tmp);
        env.set("DARKMUX_PROFILES", &profiles);
        // The daemon probe dials a port nothing listens on, never a real
        // `darkmux serve` on this machine.
        env.set("DARKMUX_SERVE_BIND", "127.0.0.1");
        env.set("DARKMUX_SERVE_PORT", closed_port().to_string());
        for k in [
            "DARKMUX_TURN_DELAY_MS",
            "DARKMUX_HOST_SAMPLER_INTERVAL_MS",
            "DARKMUX_HOST_SOURCE_SCRIPT",
            "DARKMUX_INACTIVITY_TIMEOUT_SECONDS",
            "DARKMUX_MAX_TURNS",
            "DARKMUX_MAX_TOKENS",
            "DARKMUX_TEST_PANIC_AFTER_GUARD_SPAWN",
        ] {
            env.remove(k);
        }
        let rig = Rig { _env: env, state, fakes, profiles };
        rig.labels(&[("darkmux-runtime:latest", VERSION)]);
        rig.resident(&[("darkmux:model-a", "model-a", 32000)]);
        rig
    }

    fn env(&mut self) -> &mut Env {
        &mut self._env
    }

    fn labels(&self, labels: &[(&str, &str)]) {
        let lines: String = labels.iter().map(|(i, l)| format!("{i}={l}\n")).collect();
        fs::write(self.fakes.join("docker-labels"), lines).unwrap();
    }

    fn resident(&self, models: &[(&str, &str, u32)]) {
        fs::write(self.fakes.join("lms-ps.json"), lms_ps(models)).unwrap();
    }

    fn fake(&self, name: &str, body: impl AsRef<[u8]>) {
        fs::write(self.fakes.join(name), body).unwrap();
    }

    fn docker_calls(&self) -> Vec<Vec<String>> {
        let dir = self.fakes.join("docker-calls");
        let mut names: Vec<PathBuf> = fs::read_dir(&dir)
            .map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).collect())
            .unwrap_or_default();
        names.sort();
        names
            .iter()
            .map(|p| {
                let bytes = fs::read(p).unwrap();
                bytes
                    .split(|b| *b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect()
            })
            .collect()
    }

    fn docker_run(&self) -> Option<Vec<String>> {
        self.docker_calls().into_iter().find(|c| c.first().map(String::as_str) == Some("run"))
    }

    fn docker_verbs(&self) -> Vec<String> {
        self.docker_calls()
            .iter()
            .map(|c| c.iter().take(2).cloned().collect::<Vec<_>>().join(" "))
            .collect()
    }

    fn lms_log(&self) -> Vec<String> {
        fs::read_to_string(self.fakes.join("lms.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn stdin_blob(&self) -> Option<String> {
        fs::read_to_string(self.fakes.join("docker.stdin")).ok()
    }

    fn flows(&self) -> Vec<Value> {
        flows_under(&self.state.join("flows"))
    }

    /// Waits on what a test asserts, never a fixed sleep the sampler's tick could outrun (#3621). Join the watcher
    /// after the dispatch.
    fn hold_open_until(&self, mut done: impl FnMut(&[Value]) -> bool + Send + 'static) -> std::thread::JoinHandle<()> {
        let (root, release) = (self.state.join("flows"), self.fakes.join("release"));
        let _ = fs::remove_file(&release);
        self.fake("run-script", HELD_OPEN);
        std::thread::spawn(move || {
            let hang_guard = std::time::Instant::now() + HANG_GUARD;
            while !done(&flows_under(&root)) && std::time::Instant::now() < hang_guard {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            fs::write(&release, "").unwrap();
        })
    }

    fn actions(&self) -> Vec<String> {
        self.flows()
            .iter()
            .map(|r| r.get("action").and_then(Value::as_str).unwrap_or("?").to_string())
            .collect()
    }

    fn record(&self, action: &str) -> Value {
        let all = self.flows();
        all.iter()
            .find(|r| r.get("action").and_then(Value::as_str) == Some(action))
            .cloned()
            .unwrap_or_else(|| panic!("no `{action}` record; got {:?}", self.actions()))
    }

    fn container(&self, trajectory: &str, stdout: &str, stderr: &str, exit: i32) {
        self.fake("trajectory.jsonl", trajectory);
        self.fake("run-stdout", stdout);
        self.fake("run-stderr", stderr);
        self.fake("run-exit", exit.to_string());
    }

    fn reset_calls(&self) {
        let _ = fs::remove_dir_all(self.fakes.join("docker-calls"));
        let _ = fs::remove_file(self.fakes.join("run-script"));
        let _ = fs::remove_file(self.fakes.join("lms.log"));
    }

    fn opts(&self) -> DispatchOpts {
        opts_with(&self.profiles)
    }
}

/// How long a held container waits before calling the dispatch hung: never
/// the thing a test measures.
const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);

/// The fake container's run script for [`Rig::hold_open_until`]: wait for
/// the release file, or [`HANG_GUARD`]'s 60 s (1200 naps of 50 ms).
const HELD_OPEN: &str =
    "i=0\nwhile [ ! -f \"$FAKE_DOCKER_STATE_DIR/release\" ] && [ \"$i\" -lt 1200 ]; do sleep 0.05; i=$((i+1)); done\n";

fn flows_under(root: &Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == "jsonl") {
                for line in fs::read_to_string(&p).unwrap_or_default().lines() {
                    if let Ok(v) = serde_json::from_str::<Value>(line) {
                        out.push(v);
                    }
                }
            }
        }
    }
    out
}

fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn lms_ps(models: &[(&str, &str, u32)]) -> String {
    Value::Array(
        models
            .iter()
            .map(|(id, key, ctx)| {
                json!({"identifier": id, "modelKey": key, "status": "loaded", "sizeBytes": 1_000_000_000u64, "contextLength": ctx})
            })
            .collect(),
    )
    .to_string()
}

fn session() -> SessionId {
    SessionId::adhoc(RunId::standalone("boundary").unwrap(), "coder", "pin")
}

fn opts_with(profiles: &Path) -> DispatchOpts {
    DispatchOpts {
        declared_runtimes: Default::default(),
        model_endpoint_only: false,
        workdir_git_writable: false,
        finding_sites: None,
        allow_utility_model: false,
        remote_origin: None,
        live_channel: false,
        brief_refs: Vec::new(),
        workspace_read_only: false,
        record_context: None,
        resume_from: None,
        host_out: None,
        max_turns_override: None,
        timeout_override_seconds: None,
        role_id: "coder".to_string(),
        message: "smoke".to_string(),
        session: session(),
        timeout_seconds: 120,
        skip_preflight: true,
        json: true,
        workdir: None,
        phase_id: None,
        machine: None,
        wait: true,
        compaction: CompactionDispatchArgs::default(),
        profile_name: None,
        config_path: Some(profiles.to_string_lossy().into_owned()),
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

const ONE_TURN: &str = concat!(
    r#"{"model":"darkmux:model-a","prompt_chars":5,"system_chars":10,"ts":1,"type":"dispatch.start"}"#,
    "\n",
    r#"{"finish_reason":"tool_calls","seq":1,"tool_calls":[{"arguments_chars":3,"id":"t1","name":"read"}],"ts":2,"type":"model.completed","usage":{"completion_tokens":7,"prompt_tokens":11,"total_tokens":18}}"#,
    "\n",
    r#"{"args_chars":3,"ok":true,"result_chars":40,"seq":1,"tool_name":"read","tool_seq":0,"ts":3,"type":"tool.completed"}"#,
    "\n",
    r#"{"finish_reason":"stop","seq":2,"tool_calls":[],"ts":4,"type":"model.completed","usage":{"completion_tokens":5,"prompt_tokens":20,"total_tokens":25}}"#,
    "\n",
);

const ENVELOPE: &str =
    r#"{"result":"stop","final_assistant":"done","trajectory_path":"/darkmux-out/.darkmux-runtime/trajectory.jsonl"}"#;

/// fd 2 points at a file for the call, so the operator-facing lines are observable; the container's stderr is piped.
fn run(rig: &Rig, opts: DispatchOpts) -> (anyhow::Result<DispatchResult>, String) {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let path = rig.fakes.join(format!("host-stderr.{n}"));
    let file = fs::File::create(&path).unwrap();
    let _ = std::io::stderr().flush();
    // SAFETY: plain fd juggling on this process's own stderr, restored below.
    let saved = unsafe { libc::dup(2) };
    unsafe { libc::dup2(file.as_raw_fd(), 2) };
    let res = dispatch(opts);
    let _ = std::io::stderr().flush();
    unsafe {
        libc::dup2(saved, 2);
        libc::close(saved);
    }
    (res, fs::read_to_string(&path).unwrap_or_default())
}

fn arg_after<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
    argv.iter().position(|a| a == flag).and_then(|i| argv.get(i + 1)).map(String::as_str)
}

fn has_pair(argv: &[String], flag: &str, value: &str) -> bool {
    argv.windows(2).any(|w| w[0] == flag && w[1] == value)
}

fn payload(r: &Value) -> &Value {
    r.get("payload").unwrap_or(&Value::Null)
}

fn bookends(rig: &Rig) -> Vec<String> {
    rig.actions().into_iter().filter(|a| a.starts_with("dispatch.start") || a == "dispatch.complete" || a == "dispatch.error").collect()
}


#[test]
#[serial]
fn a_bad_enum_setting_refuses_before_any_record_or_docker_call() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_THERMAL_PAUSE_AT", "bogus");
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("a bad enum value refuses the dispatch"));
    assert!(err.contains("DARKMUX_THERMAL_PAUSE_AT") && err.contains("bogus"), "{err}");
    assert!(rig.docker_calls().is_empty(), "docker ran: {:?}", rig.docker_verbs());
    assert!(rig.lms_log().is_empty(), "lms ran: {:?}", rig.lms_log());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn an_unknown_key_in_the_profiles_file_refuses_before_any_record_or_docker_call() {
    own_process!();
    let rig = Rig::new();
    fs::write(
        &rig.profiles,
        r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}},"default_profile":"fast","bogus_key":1}"#,
    )
    .unwrap();
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("an unknown key refuses the dispatch"));
    assert!(err.contains("bogus_key"), "{err}");
    assert!(rig.docker_calls().is_empty(), "docker ran: {:?}", rig.docker_verbs());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn a_resume_with_no_checkpoint_is_refused_before_model_selection_or_a_record() {
    own_process!();
    let rig = Rig::new();
    let mut o = rig.opts();
    let nowhere = rig.state.join("not-an-out-dir");
    fs::create_dir_all(&nowhere).unwrap();
    o.resume_from = Some(nowhere);
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("no checkpoint refuses"));
    assert!(err.starts_with("darkmux dispatch --resume-from: darkmux dispatch: RESUME CHECKPOINT NOT FOUND"), "{err}");
    // ODDITY (#3237): the image is checked first, so the checkpoint check refuses a missing origin record.
    assert_eq!(rig.docker_verbs(), vec!["image inspect"]);
    assert!(rig.lms_log().is_empty(), "refused before model selection: {:?}", rig.lms_log());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn an_unreachable_docker_daemon_refuses_before_a_record() {
    own_process!();
    let rig = Rig::new();
    rig.fake("docker-version-fail", "Cannot connect to the Docker daemon");
    let mut o = rig.opts();
    o.skip_preflight = false;
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("no daemon, no dispatch"));
    assert!(err.starts_with("darkmux's runtime requires Docker, but `docker version` failed:"), "{err}");
    assert!(err.contains("Cannot connect to the Docker daemon"), "{err}");
    assert_eq!(rig.docker_verbs(), vec!["version --format".to_string()]);
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn skip_preflight_skips_the_daemon_probe_but_not_the_image_check() {
    own_process!();
    let rig = Rig::new();
    rig.fake("docker-version-fail", "Cannot connect to the Docker daemon");
    rig.labels(&[("darkmux-runtime:latest", "0.0.1")]);
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("a mismatched image is refused"));
    // The version is this build's own, so a release bump never breaks it.
    let expected = format!(
        "no runtime image for darkmux {} is available: the local one was skipped and the pull failed.",
        env!("CARGO_PKG_VERSION")
    );
    assert!(err.starts_with(&expected), "{err}");
    assert!(err.contains("0.0.1"), "{err}");
    let verbs = rig.docker_verbs();
    assert!(!verbs.iter().any(|v| v.starts_with("version")), "{verbs:?}");
    assert!(rig.docker_run().is_none(), "{verbs:?}");
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn an_unknown_role_is_refused_after_the_image_check() {
    own_process!();
    let rig = Rig::new();
    let mut o = rig.opts();
    o.role_id = "no-such-role".into();
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("unknown role"));
    assert_eq!(err, "role not found: no-such-role");
    // ODDITY (#3237): the image is inspected, and could be pulled, before the role is looked up.
    assert_eq!(rig.docker_verbs(), vec!["image inspect".to_string()]);
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn a_user_role_without_a_prompt_is_refused() {
    own_process!();
    let rig = Rig::new();
    let roles = rig.state.join("roles");
    fs::create_dir_all(&roles).unwrap();
    fs::write(
        roles.join("pin-noprompt.json"),
        r#"{"schema_version":"1.0","id":"pin-noprompt","description":"d","skills":[],"tool_palette":{"allow":["read"],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
    )
    .unwrap();
    let mut o = rig.opts();
    o.role_id = "pin-noprompt".into();
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("no prompt"));
    assert!(err.contains("role 'pin-noprompt' has no readable .md system prompt"), "{err}");
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn a_missing_workdir_is_refused_before_model_selection() {
    own_process!();
    let rig = Rig::new();
    let mut o = rig.opts();
    o.workdir = Some(rig.state.join("no-such-dir"));
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("missing workdir"));
    assert!(err.starts_with("workdir path does not exist or cannot be resolved:"), "{err}");
    assert!(rig.lms_log().is_empty(), "model selection ran: {:?}", rig.lms_log());
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn a_placeholder_model_fails_model_selection_before_a_record() {
    own_process!();
    let rig = Rig::new();
    fs::write(&rig.profiles, r#"{"profiles":{"fast":{"models":[{"id":"<your-model>","n_ctx":8192}]}},"default_profile":"fast"}"#)
        .unwrap();
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("no model"));
    assert!(err.starts_with("model selection failed: darkmux: profile `fast` still names the placeholder `<your-model>`"), "{err}");
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

/// ODDITY (#3237): an undefined `--profile` falls back to `default_profile` with one stderr line.
#[test]
#[serial]
fn an_unknown_profile_falls_back_to_the_default_with_a_warning() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.profile_name = Some("no-such-profile".into());
    let (res, stderr) = run(&rig, o);
    assert_eq!(res.expect("runs on the default").exit_code, 0);
    assert!(
        stderr.contains("requested profile `no-such-profile` is not defined on this machine; using default_profile `fast` instead"),
        "{stderr}"
    );
    assert!(has_pair(&rig.docker_run().unwrap(), "--model", "darkmux:model-a"));
}

#[test]
#[serial]
fn a_model_that_will_not_load_fails_before_a_record() {
    own_process!();
    let rig = Rig::new();
    rig.resident(&[]);
    rig.fake("lms-load-fail", "out of memory");
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("load failure"));
    assert!(err.starts_with("model selection failed: darkmux: model `model-a` could not load at n_ctx=32000"), "{err}");
    assert_eq!(
        rig.lms_log(),
        vec!["ps --json", "ls --json", "ps --json", "ls --json", "server status --json", "load model-a --context-length 32000 --identifier darkmux:model-a -y"]
    );
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}


#[test]
#[serial]
fn a_clean_local_dispatch_returns_the_runtime_result_and_brackets_it_with_start_and_complete() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "runtime stderr line\n", 0);
    let (res, _) = run(&rig, rig.opts());
    let res = res.expect("a clean dispatch");

    assert_eq!(res.exit_code, 0);
    assert_eq!(res.stderr, "runtime stderr line\n", "the container's stderr passes through as-is");
    assert_eq!(res.session_id, session());
    let out = res.out_dir.clone().expect("the container path names its out-dir");
    let fold = res.trajectory.as_ref().expect("the tailer's fold");
    assert_eq!((fold.turns(), fold.model_calls, fold.tokens.total), (2, 2, 43));
    assert_eq!(fs::read_to_string(out.join(".prompt.txt")).unwrap(), "smoke", "the message rides a prompt file");

    let env: Value = serde_json::from_str(&res.stdout).expect("--json stdout stays one JSON object");
    assert_eq!(env["result"], "stop");
    assert_eq!(env["final_assistant"], "done");
    assert_eq!(
        env["trajectory_path"].as_str().unwrap(),
        out.join(".darkmux-runtime/trajectory.jsonl").to_str().unwrap()
    );
    assert_eq!(env["metrics"]["model"], "darkmux:model-a");
    assert_eq!((env["metrics"]["turns"].as_u64(), env["metrics"]["total_tokens"].as_u64()), (Some(2), Some(43)));
    assert_eq!(env["bounds"]["inactivity_timeout_seconds"], json!({"value": 600, "source": "built-in"}));
    assert!(env.get("detections").is_some(), "{env}");
    // ODDITY (#3237): `host` and `host_window` appear only if the sampler ticked first; the sampler tests pin them.

    let actions = rig.actions();
    let start = actions.iter().position(|a| a == "dispatch.start").unwrap();
    let complete = actions.iter().position(|a| a == "dispatch.complete").unwrap();
    let runtime = actions.iter().position(|a| a == "telemetry.runtime").unwrap();
    assert!(start < complete && complete < runtime, "{actions:?}");
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.complete"]);
    let exec = res.execution.as_ref().unwrap().to_string();
    for r in rig.flows().iter().filter(|r| r.get("session_id").is_some()) {
        assert_eq!(r["execution_id"], exec.as_str(), "{r}");
        assert_eq!(r["session_id"], session().wire(), "{r}");
    }

    let s = rig.record("dispatch.start");
    assert_eq!(s["model"], "darkmux:model-a");
    assert_eq!(s["handle"], "coder");
    let sp = payload(&s);
    assert_eq!(sp["prompt"], "smoke");
    assert_eq!(sp["image"], "darkmux-runtime:latest");
    assert!(sp.get("endpoint").is_none(), "a local dispatch names no endpoint: {sp}");
    assert_eq!(sp["tools_requested"], json!(["read", "search", "edit", "write", "bash", "create_mod"]));

    let c = rig.record("dispatch.complete");
    let cp = payload(&c);
    assert_eq!(c["level"], "info");
    assert_eq!((cp["exit_code"].as_i64(), cp["result_class"].as_str()), (Some(0), Some("ok")));
    assert_eq!((cp["total_turns"].as_u64(), cp["total_tools"].as_u64()), (Some(2), Some(1)));
    assert_eq!(cp["total_tokens"], 43);
    assert_eq!(cp["live"]["enabled"], false);
    assert_eq!(payload(&rig.record("telemetry.runtime"))["turns"], 2);

    assert_eq!(rig.docker_verbs(), vec!["image inspect", "run --rm"]);

    let ws = sp["workspace"].as_str().unwrap();
    assert!(Path::new(ws).is_dir(), "{ws}");
    assert!(rig.state.join("cache").is_dir());
    let tokens: Vec<Value> = rig.flows().into_iter().filter(|r| r["action"] == "telemetry.tokens").collect();
    assert_eq!(tokens.len(), 2);
    assert!(tokens.iter().all(|t| payload(t)["endpoint"] == "http://localhost:1234/v1"), "{tokens:?}");
}

#[test]
#[serial]
fn an_unreachable_daemon_is_nudged_about_once_at_the_top() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, stderr) = run(&rig, rig.opts());
    res.unwrap();
    assert!(stderr.starts_with("[!] darkmux serve isn't reachable on 127.0.0.1:"), "{stderr}");
    assert_eq!(stderr.matches("darkmux serve isn't reachable").count(), 1);
}

#[test]
#[serial]
fn phase_and_step_ids_ride_the_records() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.phase_id = Some("phase-7".into());
    o.step_id = Some("step-9".into());
    let (res, _) = run(&rig, o);
    res.unwrap();
    for action in ["dispatch.start", "dispatch.turn", "telemetry.tokens", "dispatch.complete", "telemetry.runtime"] {
        assert_eq!(rig.record(action)["phase_id"], "phase-7", "{action}");
    }
    assert_eq!(payload(&rig.record("dispatch.turn"))["step_id"], "step-9");
    assert!(payload(&rig.record("dispatch.start")).get("step_id").is_none());
}

#[test]
#[serial]
fn a_configured_turn_delay_reaches_a_local_container_but_never_a_hosted_one() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_TURN_DELAY_MS", "500");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    assert!(has_pair(&rig.docker_run().unwrap(), "-e", "DARKMUX_TURN_DELAY_MS=500"));
    assert_eq!(payload(&rig.record("dispatch.start"))["turn_delay_ms"], 500);

    rig.reset_calls();
    rig.env().set("PIN_HOSTED_KEY", "sk-pin");
    hosted_profiles(&rig, "http://127.0.0.1:9/v1");
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    assert!(has_pair(&rig.docker_run().unwrap(), "-e", "DARKMUX_TURN_DELAY_MS=0"));
}

#[test]
#[serial]
fn a_hosted_brains_per_dispatch_cap_is_charged_and_warned() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("PIN_HOSTED_KEY", "sk-pin");
    fs::write(
        &rig.profiles,
        json!({
            "profiles": {"cloud": {"models": [{"id": "gpt-remote", "n_ctx": 100000, "endpoint": "mock"}]}},
            "endpoints": {"mock": {"url": "http://127.0.0.1:9/v1", "auth": {"type": "bearer", "key_env": "PIN_HOSTED_KEY"}, "limits": {"tokens_per_dispatch": 10}}},
            "default_profile": "cloud"
        })
        .to_string(),
    )
    .unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    let warn = rig.record("budget.warn");
    assert_eq!(warn["level"], "warn");
    let p = payload(&warn);
    assert_eq!((p["scope"].as_str(), p["spent"].as_u64(), p["limit"].as_u64()), (Some("dispatch"), Some(18), Some(10)));
    assert_eq!(rig.actions().iter().filter(|a| *a == "budget.warn").count(), 1, "warned once");
    let tokens: Vec<Value> = rig.flows().into_iter().filter(|r| r["action"] == "telemetry.tokens").collect();
    assert_eq!(tokens.len(), 2);
    for t in &tokens {
        assert_eq!(
            (payload(t)["endpoint"].as_str(), payload(t)["endpoint_id"].as_str()),
            (Some("openai:127.0.0.1:9/gpt-remote"), Some("mock"))
        );
    }
}

#[test]
#[serial]
fn an_unmanaged_compactors_key_is_piped_beside_nothing_else() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("PIN_UTIL_KEY", "sk-util");
    fs::write(
        &rig.profiles,
        json!({
            "schema_version": "2.1",
            "profiles": {"fast": {"models": [{"id": "model-a", "n_ctx": 32000}]}},
            "default_profile": "fast",
            "endpoints": {"mlx-local": {"url": "http://127.0.0.1:8080/v1", "auth": {"type": "bearer", "key_env": "PIN_UTIL_KEY"}}},
            "internal": {"utility": {"id": "mlx-util", "n_ctx": 16384, "endpoint": "mlx-local"}}
        })
        .to_string(),
    )
    .unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    let argv = rig.docker_run().unwrap();
    assert!(argv.contains(&"-i".to_string()) && argv.contains(&"--compactor-auth-header-stdin".to_string()), "{argv:?}");
    assert!(!argv.contains(&"--auth-header-stdin".to_string()), "the local brain needs no secret");
    assert_eq!(rig.stdin_blob().as_deref(), Some(r#"{"compactor":{"header":"Authorization","value":"Bearer sk-util"}}"#));
}


#[test]
#[serial]
fn the_container_argv_carries_the_resolved_dispatch() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    let res = res.unwrap();
    let argv = rig.docker_run().unwrap();
    let out = res.out_dir.unwrap();
    let exec = res.execution.unwrap().to_string();

    assert_eq!(arg_after(&argv, "--name"), Some("darkmux-dispatch-boundary.solo.adhoc.coder.pin"));
    let fence = argv.iter().position(|a| a == "--").unwrap();
    assert_eq!(argv[fence + 1], "sha256:id-of-darkmux-runtime:latest", "the checked image runs by id");
    assert_eq!(argv[fence + 2], "run");
    assert!(argv.contains(&format!("{}:/darkmux-out", out.display())), "{argv:?}");
    assert!(argv.iter().any(|a| a.ends_with(":/workspace") && a.contains("darkmux-dispatch-coder-")), "{argv:?}");
    assert!(argv.contains(&format!("{}:/darkmux-cache", rig.state.join("cache").display())), "{argv:?}");
    for (flag, value) in [
        ("--model", "darkmux:model-a"),
        ("--role-id", "coder"),
        ("--execution-id", exec.as_str()),
        ("--prompt-file", "/darkmux-out/.prompt.txt"),
        ("--base-url", "http://host.docker.internal:1234/v1"),
        ("--allowed-tools", "read,search,edit,write,bash,create_mod"),
        ("--context-window", "32000"),
    ] {
        assert!(has_pair(&argv, flag, value), "`{flag} {value}` missing: {argv:?}");
    }
    assert!(argv.contains(&"--json".to_string()));
    assert!(!argv.contains(&"smoke".to_string()), "the message never rides argv (#386)");
    assert!(!argv.contains(&"-i".to_string()), "no stdin without a secret to pipe");
    let system = arg_after(&argv, "--system").unwrap();
    assert!(system.starts_with("<!--\nThis file is embedded into specialist-role system prompts"), "the preamble leads a specialist prompt");
    assert!(system.contains("\n\n---\n\n# Coder role"), "{system}");
    for env in [
        "DARKMUX_TURN_DELAY_MS=0",
        "DARKMUX_INACTIVITY_TIMEOUT_SECONDS=600",
        "DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE=built-in",
        "DARKMUX_MAX_PAUSE_MS=900000",
    ] {
        assert!(has_pair(&argv, "-e", env), "`-e {env}` missing: {argv:?}");
    }
    assert!(!argv.contains(&"--max-turns".to_string()) && !argv.contains(&"--max-tokens".to_string()));
}

#[test]
#[serial]
fn a_text_mode_dispatch_returns_the_runtime_stdout_untouched() {
    own_process!();
    let rig = Rig::new();
    let text = "dispatching to model: m\n\n--- final assistant message ---\nOK\n";
    rig.container(ONE_TURN, text, "", 0);
    let mut o = rig.opts();
    o.json = false;
    let (res, stderr) = run(&rig, o);
    assert_eq!(res.unwrap().stdout, text);
    assert!(!stderr.contains("is not an envelope"), "text mode never parses an envelope (#3164): {stderr}");
    assert!(!rig.docker_run().unwrap().contains(&"--json".to_string()));
}

#[test]
#[serial]
fn an_operator_workdir_and_out_dir_are_mounted_as_given_and_kept() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let work = rig.state.join("work");
    let out = rig.state.join("out");
    fs::create_dir_all(&work).unwrap();
    let mut o = rig.opts();
    o.workdir = Some(work.clone());
    o.host_out = Some(out.clone());
    o.workspace_read_only = true;
    let (res, _) = run(&rig, o);
    let res = res.unwrap();
    let work = work.canonicalize().unwrap();
    assert_eq!(res.out_dir.as_deref(), Some(out.as_path()));
    let argv = rig.docker_run().unwrap();
    assert!(argv.contains(&format!("{}:/workspace:ro", work.display())), "{argv:?}");
    assert!(argv.contains(&format!("{}:/darkmux-out", out.display())), "{argv:?}");
    assert_eq!(payload(&rig.record("dispatch.start"))["workspace"], work.display().to_string());
    assert!(work.is_dir() && out.join(".prompt.txt").is_file());
}

#[test]
#[serial]
fn turn_and_timeout_overrides_reach_the_container() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.max_turns_override = Some(7);
    o.timeout_override_seconds = Some(42);
    let (res, _) = run(&rig, o);
    res.unwrap();
    let argv = rig.docker_run().unwrap();
    assert!(has_pair(&argv, "-e", "DARKMUX_INACTIVITY_TIMEOUT_SECONDS=42"), "{argv:?}");
    assert!(has_pair(&argv, "--max-turns", "7"), "{argv:?}");
    let bounds = payload(&rig.record("dispatch.start"))["bounds"].clone();
    assert_eq!(bounds["inactivity_timeout_seconds"], json!({"value": 42, "source": "cli"}));
    assert_eq!(bounds["max_turns"], json!({"value": 7, "source": "launcher"}));
}

#[test]
#[serial]
fn a_base_url_override_skips_residency_and_addresses_the_bare_model() {
    own_process!();
    let rig = Rig::new();
    rig.resident(&[]);
    rig.fake("lms-load-fail", "must not load");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.model_base_url_override = Some("http://127.0.0.1:9/v1".into());
    let (res, _) = run(&rig, o);
    res.expect("no LM Studio residency on the mock path");
    let argv = rig.docker_run().unwrap();
    // ODDITY (#3237): a loopback override reaches the container unchanged, where 127.0.0.1 is the container.
    assert_eq!(arg_after(&argv, "--base-url"), Some("http://127.0.0.1:9/v1"));
    assert!(has_pair(&argv, "--model", "model-a"), "the bare id on the wire: {argv:?}");
    assert!(rig.lms_log().iter().all(|l| !l.starts_with("load")), "{:?}", rig.lms_log());
    assert_eq!(payload(&rig.record("telemetry.tokens"))["endpoint"], "http://127.0.0.1:9/v1", "usage names the override");
}

/// Why: #3395, #1257.
#[test]
#[serial]
fn a_lab_dispatch_returns_what_it_ran_with() {
    own_process!();
    use darkmux_crew::dispatch_record::{ModelSeat, WindowFrom};
    let rig = Rig::new();
    rig.resident(&[("darkmux:model-a", "model-a", 131072)]);
    let started = r#"{"type":"dispatch.start","ts":1,"model":"darkmux:model-a","request":{"max_tokens_per_call":32000,"reasoning_checkpoint_interval":1000,"generation_checkpoint_interval":4000,"temperature":0.2}}"#;
    rig.container(&format!("{started}\n{ONE_TURN}"), ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.lab_inputs = Some(darkmux_crew::dispatch::LabInputs::Builtin);
    let got = run(&rig, o).0.expect("a clean dispatch").recorded.expect("a container run records what it ran with");
    let window = &got.models[0];
    assert_eq!((window.seat, window.model.as_str()), (ModelSeat::Primary, "darkmux:model-a"));
    assert_eq!((window.n_ctx, window.from), (Some(131072), WindowFrom::Engine), "the engine holds more than the profile's 32000");
    assert_eq!((got.request.max_tokens, got.request.temperature), (Some(32000), Some(0.2)));
    assert_eq!(got.engine_args, None, "darkmux started no server");
    assert_eq!(got.compaction.unwrap().context_window, Some(32000), "compaction is planned by the profile's window");
    let start = serde_json::to_value(&got.start).unwrap();
    let wire = payload(&rig.record("dispatch.start")).clone();
    for key in ["bounds", "system_sha256", "role"] {
        assert!(wire[key].is_object() || wire[key].is_string(), "{key}: {wire}");
        assert_eq!(start[key], wire[key], "{key} is the flow record's own");
    }
}

const FAKE_TENSORFOLD: &str = r#"#!/bin/sh
case "$1" in
  --version) echo 'tensorfold-native 1.2.5' ;;
  info) printf 'weights: 0.01 GiB (1024 bytes)\nmemory floor: 0.01 GiB (weights plus a margin)\n' ;;
  serve) exec python3 -u -c '
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
a = sys.argv[1:]
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        body = json.dumps({"object": "list", "data": [{"id": a[a.index("--name") + 1]}]}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(body)
    def log_message(self, *args): pass
class S(HTTPServer):
    def server_bind(self):
        import socketserver
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "localhost", self.server_address[1]
S(("127.0.0.1", int(a[a.index("--port") + 1])), H).serve_forever()' "$@" ;;
esac
"#;

/// The server runs before the dispatch, so nothing asks how much memory this machine has free. Why: #1257.
#[test]
#[serial]
fn a_lab_dispatch_returns_the_model_in_the_server_darkmux_started() {
    own_process!();
    use darkmux_profiles::engine::{server, tensorfold::Tensorfold};
    let mut rig = Rig::new();
    let bin = rig.state.join("bin");
    fs::create_dir_all(&bin).unwrap();
    darkmux_types::test_isolation::publish_executable(&bin, "tensorfold-native", FAKE_TENSORFOLD);
    let repo = rig.state.join("hub/models--TensorFold--m");
    let revision = "a".repeat(40);
    let folder = repo.join("snapshots").join(&revision);
    fs::create_dir_all(&folder).unwrap();
    fs::create_dir_all(repo.join("refs")).unwrap();
    fs::write(repo.join("refs/main"), &revision).unwrap();
    fs::write(folder.join("config.json"), r#"{"quantization": {"bits": 4, "group_size": 64}}"#).unwrap();
    rig.env().set("DARKMUX_TENSORFOLD_BIN", bin.join("tensorfold-native"));
    let hub = repo.parent().unwrap().to_path_buf();
    rig.env().set("HF_HUB_CACHE", &hub);
    let port = closed_port();
    fs::write(
        &rig.profiles,
        json!({"profiles": {"fast": {"models": [{"id": "TensorFold/m", "n_ctx": 32000, "endpoint": "tf"}]}},
            "endpoints": {"tf": {"managed": "tensorfold", "port": port}}, "default_profile": "fast"})
        .to_string(),
    )
    .unwrap();
    let tf = Tensorfold::installed();
    let model = darkmux_types::ProfileModel { id: "TensorFold/m".into(), n_ctx: Some(32000), ..Default::default() };
    let spec = tf.serve_spec("tf", port, &model, tf.verified_version().unwrap()).unwrap();
    let started = server::ensure(&spec, &server::Dirs::under_home(), server::Bounds::default(), &|_| false, &mut |_| {}).unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.lab_inputs = Some(darkmux_crew::dispatch::LabInputs::Builtin);
    let (got, stderr) = run(&rig, o);
    let _ = darkmux_types::child_registry::kill_group(started.record().pid, darkmux_types::child_registry::SIGKILL);
    let served = got.unwrap_or_else(|e| panic!("{e:#}\n{stderr}")).recorded.unwrap().served.expect("darkmux started the server");
    assert_eq!((served.engine_version.as_deref(), served.quant.as_deref()), (Some("tensorfold-native 1.2.5"), Some("4bit")));
    assert_eq!(served.folder.expect("the folder the engine reads").path, folder);
    assert!(!serde_json::to_string(&rig.flows()).unwrap().contains("snapshots"), "no flow record names the folder");
}

#[test]
#[serial]
fn a_reuse_reads_no_catalog_and_loads_nothing() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    assert_eq!(res.expect("reuses the resident at 32000").exit_code, 0);
    let lms = rig.lms_log();
    assert!(lms.iter().any(|l| l == "ps --json"), "residency was read: {lms:?}");
    assert!(lms.iter().all(|l| !l.starts_with("ls") && !l.starts_with("load")), "{lms:?}");
}

#[test]
#[serial]
fn a_server_lm_studio_reports_off_is_started_before_the_dispatch() {
    own_process!();
    for (report, starts) in [(r#"{"running":false}"#, 1), (r#"{"running":true,"port":1234}"#, 0)] {
        let rig = Rig::new();
        rig.fake("lms-server.json", report);
        rig.fake("lms-server-after-start.json", r#"{"running":true,"port":1234}"#);
        rig.container(ONE_TURN, ENVELOPE, "", 0);
        let (res, stderr) = run(&rig, rig.opts());
        assert_eq!(res.expect("the dispatch runs").exit_code, 0, "{report}");
        let lms = rig.lms_log();
        let started: Vec<&String> = lms.iter().filter(|l| l.starts_with("server start")).collect();
        assert_eq!(started.len(), starts, "{report}: {lms:?}");
        if starts == 1 {
            assert_eq!(started[0], "server start --port 1234");
            assert!(stderr.contains("started LM Studio's local server"), "{stderr}");
            let r = rig.record("machine.engine_server.start");
            assert_eq!((r["session_id"].is_null(), r["execution_id"].is_null()), (true, true), "{r}");
            let p = payload(&r);
            assert_eq!((p["engine"].as_str(), p["port"].as_u64(), p["command"].as_str()), (Some("lmstudio"), Some(1234), Some("lms server start --port 1234")), "{p}");
            assert!(p["elapsed_ms"].is_u64(), "{p}");
        } else {
            let none = ["machine.engine_server.start", "machine.engine_server.error"];
            assert!(!rig.actions().iter().any(|a| none.contains(&a.as_str())), "{:?}", rig.actions());
        }
    }
}

#[test]
#[serial]
fn a_server_that_does_not_start_fails_the_dispatch_naming_the_command() {
    own_process!();
    let rig = Rig::new();
    rig.fake("lms-server.json", r#"{"running":false}"#);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("the dispatch is refused"));
    assert!(err.contains("Run `lms server start --port 1234`") && err.contains("[engine_unavailable]"), "{err}");
    assert!(rig.docker_run().is_none(), "no container ran");
    assert!(bookends(&rig).is_empty(), "refused before the execution started: {:?}", rig.actions());
    let r = rig.record("machine.engine_server.error");
    assert_eq!(r["level"], "error");
    let p = payload(&r);
    assert_eq!(p["command"], "lms server start --port 1234");
    assert!(p["error"].as_str().unwrap().contains("still reports it off"), "{p}");
}

#[test]
#[serial]
fn a_model_that_is_not_resident_is_loaded_namespaced_at_its_context() {
    own_process!();
    let rig = Rig::new();
    rig.resident(&[]);
    rig.fake("lms-ps-after-load.json", lms_ps(&[("darkmux:model-a", "model-a", 32000)]));
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    let lms = rig.lms_log();
    assert!(lms.contains(&"load model-a --context-length 32000 --identifier darkmux:model-a -y".to_string()), "{lms:?}");
}

#[test]
#[serial]
fn a_load_lm_studio_holds_below_the_profiles_context_fails_before_a_record() {
    own_process!();
    let rig = Rig::new();
    rig.resident(&[]);
    rig.fake("lms-ps-after-load.json", lms_ps(&[("darkmux:model-a", "model-a", 4096)]));
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("held at 4096"));
    assert!(
        err.starts_with("model selection failed: darkmux: `darkmux:model-a` loaded at context 4096, below the n_ctx=32000 asked"),
        "{err}"
    );
    assert!(err.contains("set the profile's `n_ctx` to 4096 or less"), "{err}");
    assert!(rig.docker_run().is_none(), "no container ran on the short model");
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn a_model_another_dispatch_holds_at_the_wrong_context_is_never_unloaded() {
    own_process!();
    let rig = Rig::new();
    rig.resident(&[("darkmux:model-a", "model-a", 4096)]);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let other = darkmux_types::residency_lease::LeaseGuard::acquire();
    other.write(&["darkmux:model-a".to_string()]).unwrap();
    let (res, _) = run(&rig, rig.opts());
    drop(other);
    let err = res.expect_err("refused");
    assert_eq!(darkmux_crew::engine_dispatch::refusal_code(&err), Some("busy"), "{err:#}");
    assert!(rig.lms_log().iter().all(|l| !l.starts_with("unload")), "{:?}", rig.lms_log());
}

#[test]
#[serial]
fn a_model_resident_at_the_wrong_context_is_unloaded_then_loaded_at_its_own() {
    own_process!();
    let rig = Rig::new();
    rig.resident(&[("darkmux:model-a", "model-a", 4096)]);
    rig.fake("lms-ps-after-unload.json", lms_ps(&[]));
    rig.fake("lms-ps-after-load.json", lms_ps(&[("darkmux:model-a", "model-a", 32000)]));
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    let lms = rig.lms_log();
    let unload = lms.iter().position(|l| l == "unload darkmux:model-a").unwrap_or_else(|| panic!("{lms:?}"));
    let load = lms
        .iter()
        .position(|l| l == "load model-a --context-length 32000 --identifier darkmux:model-a -y")
        .unwrap_or_else(|| panic!("{lms:?}"));
    assert!(unload < load, "the stale instance goes before the reload: {lms:?}");
}

#[test]
#[serial]
fn a_dispatch_warns_when_the_engine_lists_residents_other_than_the_selected_model() {
    own_process!();
    let rig = Rig::new();
    rig.resident(&[]);
    // The load "succeeds" but `lms ps` then lists only another model: the
    // #408 cross-check reads the engine's resident ids and says so.
    rig.fake("lms-ps-after-load.json", lms_ps(&[("darkmux:other", "other", 4096)]));
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, stderr) = run(&rig, rig.opts());
    res.unwrap();
    assert!(
        stderr.contains("selects `model-a`, but LMStudio has loaded [other, darkmux:other]"),
        "{stderr}"
    );
}

#[test]
#[serial]
fn operator_identity_is_appended_to_a_local_system_prompt() {
    own_process!();
    let rig = Rig::new();
    fs::write(rig.state.join("identity.md"), "PIN-IDENTITY-MARKER").unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    let argv = rig.docker_run().unwrap();
    assert!(arg_after(&argv, "--system").unwrap().contains("PIN-IDENTITY-MARKER"));
}

#[test]
#[serial]
fn a_workdir_whose_git_lives_outside_the_mount_warns_records_and_tells_the_model() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let work = rig.state.join("wt");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join(".git"), "gitdir: /somewhere/else/.git/worktrees/wt\n").unwrap();
    let mut o = rig.opts();
    o.workdir = Some(work);
    let (res, stderr) = run(&rig, o);
    res.unwrap();
    assert!(stderr.contains("is a git WORKTREE, not an ordinary checkout"), "{stderr}");
    let actions = rig.actions();
    let warn = actions.iter().position(|a| a == "dispatch.workdir_git_unavailable").expect("the git record");
    assert!(warn < actions.iter().position(|a| a == "dispatch.start").unwrap(), "{actions:?}");
    let rec = rig.record("dispatch.workdir_git_unavailable");
    assert_eq!(rec["level"], "warn");
    let p = payload(&rec);
    assert_eq!(p["issue"], 2294);
    assert_eq!(p["checkouts"][0]["gitdir_target"], "/somewhere/else/.git/worktrees/wt");
    assert_eq!(p["checkouts"][0]["container_path"], "/workspace");
    let system = arg_after(&rig.docker_run().unwrap(), "--system").unwrap().to_string();
    assert!(system.contains("workspace-note"), "the model is told: {system}");
}

#[test]
#[serial]
fn a_utility_role_gets_no_preamble_and_unknown_tool_tokens_are_named() {
    own_process!();
    let rig = Rig::new();
    let roles = rig.state.join("roles");
    fs::create_dir_all(&roles).unwrap();
    fs::write(
        roles.join("pin-util.json"),
        r#"{"schema_version":"1.0","id":"pin-util","role_family":"utility","description":"d","skills":[],"tool_palette":{"allow":["read","exce"],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
    )
    .unwrap();
    fs::write(roles.join("pin-util.md"), "# PIN UTIL PROMPT\n").unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.role_id = "pin-util".into();
    let (res, stderr) = run(&rig, o);
    res.unwrap();
    let argv = rig.docker_run().unwrap();
    assert_eq!(arg_after(&argv, "--system"), Some("# PIN UTIL PROMPT\n"), "no preamble for a utility role");
    assert_eq!(arg_after(&argv, "--allowed-tools"), Some("read,search"), "the unknown token is dropped");
    assert!(stderr.contains("darkmux dispatch: role `pin-util` declares unknown tool-vocab tokens: [exce]"), "{stderr}");
}

#[test]
#[serial]
fn a_role_with_feedback_templates_forwards_them() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.role_id = "code-reviewer".into();
    let (res, _) = run(&rig, o);
    res.unwrap();
    let argv = rig.docker_run().unwrap();
    let fb = arg_after(&argv, "--feedback-templates-json").expect("templates forwarded");
    let v: Value = serde_json::from_str(fb).unwrap();
    assert!(v.is_object() || v.is_array(), "{fb}");
}

#[test]
#[serial]
fn a_non_darkmux_image_gets_the_runtime_binary_injected() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.image = Some("rust:slim".into());
    let (res, stderr) = run(&rig, o);
    res.unwrap();
    let _ = stderr;
    assert_eq!(
        rig.docker_verbs(),
        vec!["image inspect", "image inspect", "create --", "cp fakecid:/usr/local/bin/darkmux-runtime", "rm -f", "run --rm"],
        "the darkmux image is checked, then its binary extracted"
    );
    let argv = rig.docker_run().unwrap();
    let fence = argv.iter().position(|a| a == "--").unwrap();
    assert_eq!(argv[fence + 1], "rust:slim", "the operator's image runs by its ref");
    assert!(has_pair(&argv, "--entrypoint", "/darkmux-runtime"), "{argv:?}");
    let bin = rig.state.join("runtime/darkmux-runtime");
    assert!(argv.contains(&format!("{}:/darkmux-runtime:ro", bin.display())), "{argv:?}");
    assert_eq!(payload(&rig.record("dispatch.start"))["image"], "rust:slim");
}

#[test]
#[serial]
fn a_json_dispatch_whose_stdout_is_not_an_envelope_says_so_and_passes_it_through() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, "not json\n", "", 0);
    let (res, stderr) = run(&rig, rig.opts());
    assert_eq!(res.unwrap().stdout, "not json\n");
    assert!(stderr.contains("darkmux: the runtime's stdout is not an envelope this darkmux reads"), "{stderr}");
}

#[test]
#[serial]
fn a_live_channel_dispatch_says_so_on_its_terminal_record() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.live_channel = true;
    let (res, _) = run(&rig, o);
    res.unwrap();
    assert_eq!(payload(&rig.record("dispatch.complete"))["live"]["enabled"], true);
}


#[test]
#[serial]
fn a_failing_container_still_returns_its_result_closes_with_an_error_and_is_killed_by_name() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_MACHINE_ID", "bench");
    rig.container(ONE_TURN, r#"{"result":"error","final_assistant":""}"#, "boom\n", 3);
    let (res, _) = run(&rig, rig.opts());
    let res = res.expect("a container that ran is a result, not an Err");
    assert_eq!(res.exit_code, 3);
    let kept = auto_workspaces(&rig);
    assert_eq!(kept.len(), 1, "{kept:?}");
    let named = format!("darkmux dispatch: its workspace is kept on bench at {}", kept[0].display());
    assert_eq!(res.stderr, format!("boom\n{named}\n"));
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.error"]);
    let term = rig.record("dispatch.error");
    assert_eq!(term["level"], "error");
    let p = payload(&term);
    assert_eq!((p["exit_code"].as_i64(), p["result_class"].as_str()), (Some(3), Some("error")));
    assert_eq!(p["stderr_excerpt"], format!("boom\n{named}"), "the record names the folder too");
    assert_eq!(p["total_turns"], 2, "the turns it finished are reported");
    assert_eq!(payload(&rig.record("telemetry.runtime"))["turns"], 2);
    assert_eq!(rig.docker_verbs(), vec!["image inspect", "run --rm", "kill darkmux-dispatch-boundary.solo.adhoc.coder.pin"]);
    assert!(res.out_dir.unwrap().join(".prompt.txt").is_file(), "the out-dir is kept");
}

#[test]
#[serial]
fn an_error_after_start_closes_with_dispatch_error_and_reclaims_the_auto_workspace() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.image = Some("bad image".into());
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("an invalid image ref"));
    assert_eq!(err, "image ref `bad image` contains whitespace or control characters — refusing");
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.error"]);
    assert!(rig.docker_run().is_none());
    let term = rig.record("dispatch.error");
    // ODDITY (#3237): the record carries the bookend guard's generic text, not the caller's error.
    assert_eq!(
        payload(&term),
        &json!({"result_class": "error", "error": "dispatch terminated before completion (early return or panic)", "total_turns": 0})
    );
    // ODDITY (#3237): the darkmux image's binary is extracted before the operator's image ref is validated.
    assert_eq!(
        rig.docker_verbs(),
        vec!["image inspect", "image inspect", "create --", "cp fakecid:/usr/local/bin/darkmux-runtime", "rm -f"]
    );
    // The auto workspace is reclaimed; the out-dir (and its origin record) stays.
    let mut left: Vec<String> = fs::read_dir(rig.state.join("tmp"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    left.sort();
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(left.iter().all(|n| n.starts_with("darkmux-out-coder-")), "{left:?}");
    assert!(left.iter().any(|n| n.ends_with(".execution.lock")) && left.iter().any(|n| n.ends_with(".resume_origin.json")), "{left:?}");
}

#[test]
#[serial]
fn a_dispatch_after_a_stop_spawns_nothing_and_writes_no_record() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    darkmux_types::interrupt::raise_for_test();
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("a stopped run starts no dispatch"));
    assert!(err.contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL) && err.contains("did not start"), "{err}");
    assert_eq!(rig.docker_verbs(), Vec::<String>::new(), "no docker call after the stop");
    assert_eq!(rig.actions(), Vec::<String>::new(), "no record for an execution that never started");
}

#[test]
#[serial]
fn an_interrupt_mid_run_kills_the_container_and_closes_with_an_error() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    // `exec`: the registered pid IS the sleeping "container", so the
    // tailer's SIGKILL ends it and leaves no orphan holding the pipes.
    rig.fake("run-script", "exec sleep 30\n");
    let raiser = std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(800));
        darkmux_types::interrupt::raise_for_test();
    });
    let started = std::time::Instant::now();
    let (res, _) = run(&rig, rig.opts());
    raiser.join().unwrap();
    let err = format!("{:#}", res.expect_err("an interrupted run is an Err"));
    let _ = started;
    assert_eq!(
        err,
        "darkmux-runtime container dispatch interrupted by an operator signal (SIGINT/SIGTERM/SIGHUP): \
         the container `darkmux-dispatch-boundary.solo.adhoc.coder.pin` was killed mid-run"
    );
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.error"]);
    let p = payload(&rig.record("dispatch.error")).clone();
    assert_eq!(p["error"].as_str(), Some(err.as_str()));
    assert_eq!((p["stop_reason"].as_str(), p["total_turns"].as_u64()), (Some("interrupted"), Some(2)));
    assert!(!rig.actions().contains(&"telemetry.runtime".to_string()), "{:?}", rig.actions());
    let kills = rig.docker_verbs().iter().filter(|v| v.starts_with("kill ")).count();
    assert_eq!(kills, 2, "the teardown kill and the armed guard's: {:?}", rig.docker_verbs());
    assert_eq!(auto_workspaces(&rig), Vec::<PathBuf>::new(), "a run that changed nothing leaves no folder");
}

/// Why: #3763.
#[test]
#[serial]
fn an_abort_recorded_by_another_process_ends_a_running_dispatch_and_starts_no_other() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 137);
    rig.fake(
        "run-script",
        "i=0\nuntil grep -aqs '^kill' \"$FAKE_DOCKER_STATE_DIR\"/docker-calls/* || [ \"$i\" -ge 600 ]; do sleep 0.05; i=$((i+1)); done\n",
    );
    let run_id = darkmux_types::session_id::RunId::mission("m-aborted").unwrap();
    let session = darkmux_types::session_id::SessionId::adhoc(run_id.clone(), "coder", "n1".to_string());
    let opts = DispatchOpts { session, ..rig.opts() };
    let mission = darkmux_crew::lifecycle::mission_path(run_id.mission_id().unwrap());
    let aborter = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        fs::create_dir_all(mission.parent().unwrap()).unwrap();
        fs::write(mission, r#"{"status":"aborted"}"#).unwrap();
    });
    let (res, _) = run(&rig, opts);
    aborter.join().unwrap();
    res.expect_err("an aborted run is an Err");
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.error"]);
    assert_eq!(payload(&rig.record("dispatch.error"))["stop_reason"], "darkmux mission abort");

    let (docker_calls, records) = (rig.docker_verbs(), rig.actions());
    let (res, _) = darkmux_crew::step_stop::within(&run_id, "p1", || run(&rig, rig.opts()));
    let err = format!("{:#}", res.expect_err("an aborted mission starts no dispatch"));
    assert!(err.contains("`darkmux mission abort`") && err.contains("did not start"), "{err}");
    assert_eq!((rig.docker_verbs(), rig.actions()), (docker_calls, records), "nothing ran and nothing was recorded");
}

/// A step may dispatch in a run of its own, as the coder phase's review does. Why: #3763.
#[test]
#[serial]
fn an_abort_of_the_steps_phase_ends_a_dispatch_that_runs_under_its_own_run() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 137);
    rig.fake(
        "run-script",
        "i=0\nuntil grep -aqs '^kill' \"$FAKE_DOCKER_STATE_DIR\"/docker-calls/* || [ \"$i\" -ge 400 ]; do sleep 0.05; i=$((i+1)); done\n",
    );
    let step_run = darkmux_types::session_id::RunId::mission("m-parent").unwrap();
    let review = darkmux_types::session_id::RunId::mission("dispatch-reviewer-1").unwrap();
    let session = darkmux_types::session_id::SessionId::adhoc(review, "code-reviewer", "n1".to_string());
    let phase = darkmux_crew::lifecycle::phase_path("m-parent", "p1");
    let aborter = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        fs::create_dir_all(phase.parent().unwrap()).unwrap();
        fs::write(phase, r#"{"status":"abandoned"}"#).unwrap();
    });
    let began = std::time::Instant::now();
    let opts = DispatchOpts { session, phase_id: None, ..rig.opts() };
    let (res, _) = darkmux_crew::step_stop::within(&step_run, "p1", || run(&rig, opts));
    aborter.join().unwrap();
    res.expect_err("a stopped dispatch is an Err");
    assert!(began.elapsed() < std::time::Duration::from_secs(12), "it ran to its own end: {:?}", began.elapsed());
    assert_eq!(payload(&rig.record("dispatch.error"))["stop_reason"], "darkmux mission abort --phase");
}

/// Runs `before_the_stop` in the fake container's shell (`$ws` is the workspace), then stops the dispatch as Ctrl-C does.
fn stopped_run(rig: &Rig, opts: DispatchOpts, before_the_stop: &str) -> (String, String) {
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    rig.fake(
        "run-script",
        format!(
            "for a; do case \"$a\" in *:/workspace) ws=\"${{a%:/workspace}}\" ;; esac; done\n\
             {before_the_stop}\n: > \"$state/ready\"\nexec sleep 30\n"
        ),
    );
    let ready = rig.fakes.join("ready");
    let raiser = std::thread::spawn(move || {
        let hang_guard = std::time::Instant::now() + HANG_GUARD;
        while !ready.exists() && std::time::Instant::now() < hang_guard {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        darkmux_types::interrupt::raise_for_test();
    });
    let (res, stderr) = run(rig, opts);
    raiser.join().unwrap();
    (format!("{:#}", res.expect_err("a stopped run is an Err")), stderr)
}

fn auto_workspaces(rig: &Rig) -> Vec<PathBuf> {
    fs::read_dir(rig.state.join("tmp"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("darkmux-dispatch-")))
        .collect()
}

#[test]
#[serial]
fn a_stopped_run_keeps_what_it_wrote_and_its_error_names_the_folder() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_MACHINE_ID", "bench");
    let (err, _) = stopped_run(&rig, rig.opts(), "echo partial > \"$ws/report.md\"");
    let kept = auto_workspaces(&rig);
    assert_eq!(kept.len(), 1, "the workspace the record describes is still there: {kept:?}");
    assert_eq!(fs::read_to_string(kept[0].join("report.md")).unwrap(), "partial\n");
    assert!(err.contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL), "{err}");
    assert!(err.ends_with(&format!("; its workspace is kept on bench at {}", kept[0].display())), "{err}");
    let p = payload(&rig.record("dispatch.error")).clone();
    assert_eq!(p["error"].as_str(), Some(err.as_str()), "the record names it too");
    assert_eq!(p["workspace_changes"]["files_changed"], 1);
    assert_eq!(payload(&rig.record("dispatch.start"))["workspace"].as_str(), kept[0].to_str());
}

#[test]
#[serial]
fn a_stopped_run_that_wrote_only_what_the_measure_leaves_out_keeps_it() {
    own_process!();
    let rig = Rig::new();
    let (err, _) = stopped_run(&rig, rig.opts(), "mkdir -p \"$ws/node_modules/x\" && echo 1 > \"$ws/node_modules/x/i.js\"");
    assert_eq!(payload(&rig.record("dispatch.error"))["workspace_changes"]["files_changed"], 0);
    let kept = auto_workspaces(&rig);
    assert!(kept.len() == 1 && kept[0].join("node_modules/x/i.js").is_file(), "0 files counted is not nothing written: {kept:?}");
    assert!(err.contains("its workspace is kept "), "{err}");
}

#[test]
#[serial]
fn a_stopped_lab_run_leaves_no_workspace() {
    own_process!();
    let rig = Rig::new();
    let mut o = rig.opts();
    o.lab_inputs = Some(darkmux_crew::dispatch::LabInputs::Builtin);
    let (err, _) = stopped_run(&rig, o, "echo partial > \"$ws/report.md\"");
    assert_eq!(auto_workspaces(&rig), Vec::<PathBuf>::new());
    assert!(!err.contains("kept"), "{err}");
}

#[test]
#[serial]
fn stopping_a_run_held_for_heat_leaves_the_folder_its_resume_command_names() {
    own_process!();
    stop_while_held_for_heat_then_resume(None);
}

#[test]
#[serial]
fn a_lab_run_stopped_while_held_for_heat_leaves_that_folder_too() {
    own_process!();
    stop_while_held_for_heat_then_resume(Some(darkmux_crew::dispatch::LabInputs::Builtin));
}

fn stop_while_held_for_heat_then_resume(lab_inputs: Option<darkmux_crew::dispatch::LabInputs>) {
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_THERMAL_EPISODE_THRESHOLD", "1");
    scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "serious"}}"#);
    // It wrote no file: only the printed command makes the empty folder worth keeping.
    let held = format!(
        "printf '%s' '{CHECKPOINT}' > \"$out/checkpoint.json\"\n\
         i=0; while ! grep -rq thermal-episode-limit '{}' && [ \"$i\" -lt 1200 ]; do sleep 0.05; i=$((i+1)); done",
        rig.state.join("flows").display()
    );
    let mut o = rig.opts();
    o.lab_inputs = lab_inputs;
    let (err, _) = stopped_run(&rig, o, &held);
    let hint = payload(&rests(&rig)[0])["resume_hint"].as_str().unwrap().to_string();
    let named = |flag: &str| {
        let words: Vec<&str> = hint.split(' ').collect();
        let at = words.iter().position(|w| *w == flag).unwrap_or_else(|| panic!("{flag}: {hint}"));
        PathBuf::from(words[at + 1])
    };
    let workdir = named("--workdir");
    assert!(workdir.is_dir(), "the printed command names a folder that exists: {hint}");
    assert!(err.contains("its workspace is kept "), "{err}");

    darkmux_types::interrupt::reset_for_test();
    rig.reset_calls();
    scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "nominal"}}"#);
    let mut o = rig.opts();
    o.resume_from = Some(named("--resume-from"));
    o.workdir = Some(workdir);
    let (res, _) = run(&rig, o);
    assert_eq!(res.expect("the printed command resumes the run").exit_code, 0);
}

#[test]
#[serial]
fn an_inactivity_timeout_marks_stderr_and_kills_by_name() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_MACHINE_ID", "bench");
    rig.container(ONE_TURN, ENVELOPE, "partial\n", 137);
    rig.fake("run-script", "sleep 6\n");
    let mut o = rig.opts();
    o.timeout_override_seconds = Some(1);
    let started = std::time::Instant::now();
    let (res, _) = run(&rig, o);
    let res = res.expect("a timed-out container is still a result");
    let _ = started;
    assert_eq!(res.exit_code, 137);
    assert!(
        res.stderr.starts_with(
            "darkmux dispatch: INACTIVITY TIMEOUT — no proof-of-work signal in 1s — container \
             `darkmux-dispatch-boundary.solo.adhoc.coder.pin` was killed by the watchdog."
        ),
        "{}",
        res.stderr
    );
    assert!(res.stderr.contains("This dispatch's budget came from `--timeout`"), "{}", res.stderr);
    assert!(res.stderr.contains("\npartial\n"), "the container's own stderr follows the marker: {}", res.stderr);
    let kept = auto_workspaces(&rig);
    let named = format!("its workspace is kept on bench at {}", kept[0].display());
    assert!(res.stderr.ends_with(&format!("{named}\n")), "{}", res.stderr);
    assert!(payload(&rig.record("dispatch.error"))["stderr_excerpt"].as_str().unwrap().ends_with(&named));
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.error"]);
    assert_eq!(payload(&rig.record("dispatch.error"))["exit_code"], 137);
    assert_eq!(
        rig.docker_verbs(),
        vec![
            "image inspect",
            "run --rm",
            "kill darkmux-dispatch-boundary.solo.adhoc.coder.pin",
            "kill darkmux-dispatch-boundary.solo.adhoc.coder.pin"
        ],
        "the watchdog's kill, then the armed guard's"
    );
}


fn hosted_profiles(rig: &Rig, url: &str) {
    fs::write(
        &rig.profiles,
        json!({
            "profiles": {"cloud": {"models": [{"id": "gpt-remote", "n_ctx": 100000, "endpoint": "mock"}]}},
            "endpoints": {"mock": {"url": url, "auth": {"type": "bearer", "key_env": "PIN_HOSTED_KEY"}}},
            "default_profile": "cloud"
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
#[serial]
fn a_tool_less_role_on_a_hosted_endpoint_runs_one_http_call_and_no_container() {
    own_process!();
    use httpmock::prelude::*;
    let mut rig = Rig::new();
    rig.env().set("PIN_HOSTED_KEY", "sk-pin");
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions");
        then.status(200).header("content-type", "application/json").json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "hosted ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        }));
    });
    hosted_profiles(&rig, &server.url("/v1"));
    let mut o = rig.opts();
    o.role_id = "pr-reviewer".into();
    let call_timeout = o.timeout_seconds;
    let (res, _) = run(&rig, o);
    let res = res.expect("the hosted single-shot");
    mock.assert_hits(1);
    assert!(rig.docker_calls().is_empty(), "no container on the single-shot path: {:?}", rig.docker_verbs());
    assert!(rig.lms_log().is_empty(), "no LM Studio: {:?}", rig.lms_log());
    assert_eq!((res.exit_code, res.out_dir.as_ref(), res.trajectory.as_ref()), (0, None, None));
    let ran = res.recorded.as_ref().expect("a single call records what it ran with");
    assert_eq!((ran.request.max_tokens, ran.request.temperature), (Some(4096), None), "the cap nobody set is still sent");
    assert_eq!(ran.request.timeout_seconds, Some(call_timeout));
    assert_eq!((ran.models[0].model.as_str(), ran.models[0].n_ctx), ("gpt-remote", Some(100000)));
    let env: Value = serde_json::from_str(&res.stdout).unwrap();
    let label = format!("openai:127.0.0.1:{}/gpt-remote", server.port());
    assert_eq!(env["final_assistant"], "hosted ok");
    assert_eq!(env["metrics"]["endpoint"], label.as_str());
    // (#3211) This mock answers unstreamed, so no chunk heartbeat comes between the turn's opener and its record.
    assert_eq!(
        rig.actions()[1..],
        ["dispatch.start", "dispatch.turn.heartbeat", "dispatch.turn", "telemetry.tokens", "dispatch.complete"]
    );
    let s = rig.record("dispatch.start");
    assert_eq!((s["handle"].as_str(), s["model"].as_str()), (Some("pr-reviewer"), Some("gpt-remote")));
    assert_eq!(payload(&s)["endpoint"], label.as_str());
    let c = payload(&rig.record("dispatch.complete")).clone();
    assert_eq!((c["exit_code"].as_i64(), c["total_tokens"].as_u64()), (Some(0), Some(5)));
}

#[test]
#[serial]
fn a_tool_less_role_on_the_loopback_default_engine_carries_identity() {
    own_process!();
    use httpmock::prelude::*;
    let mut rig = Rig::new();
    fs::write(rig.state.join("identity.md"), "PIN-IDENTITY-MARKER").unwrap();
    let server = MockServer::start();
    let with_identity = server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions").body_contains("PIN-IDENTITY-MARKER");
        then.status(200).header("content-type", "application/json").json_body(json!({
            "choices": [{"message": {"role": "assistant", "content": "local ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        }));
    });
    fs::write(
        &rig.profiles,
        json!({
            "profiles": {"local": {"models": [{"id": "m", "n_ctx": 32768}]}},
            "endpoints": {"mlx": {"url": server.url("/v1")}},
            "default_profile": "local"
        })
        .to_string(),
    )
    .unwrap();
    rig.env().set("DARKMUX_DEFAULT_ENGINE", "mlx");
    let mut o = rig.opts();
    o.role_id = "pr-reviewer".into();
    let (res, _) = run(&rig, o);
    res.expect("the single-shot on the default engine");
    with_identity.assert_hits(1);
}

#[test]
#[serial]
fn a_resume_on_a_tool_less_hosted_role_is_refused_before_the_http_call() {
    own_process!();
    use httpmock::prelude::*;
    let mut rig = Rig::new();
    rig.env().set("PIN_HOSTED_KEY", "sk-pin");
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions");
        then.status(200).json_body(json!({"choices": [{"message": {"content": "x"}}]}));
    });
    hosted_profiles(&rig, &server.url("/v1"));
    let mut o = rig.opts();
    o.role_id = "pr-reviewer".into();
    o.resume_from = Some(rig.state.join("whatever"));
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("refused"));
    assert!(err.contains("not supported on the unmanaged-endpoint single-shot dispatch path"), "{err}");
    mock.assert_hits(0);
    assert!(rig.docker_calls().is_empty());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn an_endpointless_profile_runs_on_the_default_engine_and_says_it_may_switch() {
    own_process!();
    let mut rig = Rig::new();
    fs::write(
        &rig.profiles,
        json!({
            "profiles": {"local": {"models": [{"id": "mlx-community/Qwen3-30B-A3B-4bit", "n_ctx": 32768}]}},
            "endpoints": {"mlx": {"url": "http://127.0.0.1:9/v1"}},
            "default_profile": "local"
        })
        .to_string(),
    )
    .unwrap();
    rig.env().set("DARKMUX_DEFAULT_ENGINE", "mlx");
    fs::write(rig.state.join("identity.md"), "PIN-IDENTITY-MARKER").unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, stderr) = run(&rig, rig.opts());
    res.expect("the dispatch runs on the default engine");
    let argv = rig.docker_run().unwrap();
    for (flag, value) in [
        ("--model", "mlx-community/Qwen3-30B-A3B-4bit"),
        ("--chat-url", "http://host.docker.internal:9/v1/chat/completions"),
    ] {
        assert!(has_pair(&argv, flag, value), "`{flag} {value}` missing: {argv:?}");
    }
    assert!(rig.lms_log().is_empty(), "LM Studio is never asked anything: {:?}", rig.lms_log());
    assert_eq!(
        stderr.matches("`mlx` loads the model a request names; this dispatch sends `mlx-community/Qwen3-30B-A3B-4bit`").count(),
        1,
        "said once: {stderr}"
    );
    assert!(arg_after(&argv, "--system").unwrap().contains("PIN-IDENTITY-MARKER"), "identity stays on this machine");
    let sp = payload(&rig.record("dispatch.start")).clone();
    assert_eq!(sp["endpoint"], "openai:127.0.0.1:9/mlx-community/Qwen3-30B-A3B-4bit", "recorded host-side");
}

#[test]
#[serial]
fn a_tool_granting_role_on_a_hosted_endpoint_runs_in_the_container_with_the_secret_on_stdin() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("PIN_HOSTED_KEY", "sk-pin");
    fs::write(rig.state.join("identity.md"), "PIN-IDENTITY-MARKER").unwrap();
    hosted_profiles(&rig, "http://127.0.0.1:9/v1");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.expect("the agentic-remote container path");
    let argv = rig.docker_run().unwrap();
    let rt = argv.iter().position(|a| a == "--").unwrap();
    assert!(argv[..rt].contains(&"-i".to_string()), "stdin is opened for the secret: {argv:?}");
    for (flag, value) in [
        ("--model", "gpt-remote"),
        // (#3209) Dialed from inside the container, so a loopback endpoint
        // reaches the host; the recorded endpoint below keeps 127.0.0.1.
        ("--chat-url", "http://host.docker.internal:9/v1/chat/completions"),
        ("--context-window", "100000"),
        // ODDITY (#3237): the LM Studio base still rides along on a hosted brain.
        ("--base-url", "http://host.docker.internal:1234/v1"),
    ] {
        assert!(has_pair(&argv, flag, value), "`{flag} {value}` missing: {argv:?}");
    }
    assert!(argv.contains(&"--auth-header-stdin".to_string()));
    assert!(!argv.iter().any(|a| a.contains("sk-pin")), "the secret never rides argv");
    assert_eq!(rig.stdin_blob().as_deref(), Some(r#"{"header":"Authorization","value":"Bearer sk-pin"}"#));
    let sp = payload(&rig.record("dispatch.start")).clone();
    assert_eq!(sp["endpoint"], "openai:127.0.0.1:9/gpt-remote");
    assert_eq!(sp["bounds"]["turn_delay_ms"]["source"], "forced-agentic-remote");
    assert!(rig.lms_log().iter().all(|l| l == "ps --json"), "no residency for a hosted brain: {:?}", rig.lms_log());
    assert!(!arg_after(&argv, "--system").unwrap().contains("PIN-IDENTITY-MARKER"), "identity never leaves the machine");
}

/// (#2233, #2247) The secret is larger than a 64 KiB pipe holds, so the write fails every time. On Linux with
/// 16 or 64 KiB pages a pipe holds more, and this test fails without a defect.
#[test]
#[serial]
fn a_secret_write_the_container_refuses_kills_the_container_by_name() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("PIN_HOSTED_KEY", "k".repeat(96 * 1024));
    hosted_profiles(&rig, "http://127.0.0.1:9/v1");
    rig.fake("run-refuses-stdin", "");
    let (res, _) = run(&rig, rig.opts());
    let err = res.expect_err("a secret the container never read fails the dispatch");
    assert!(format!("{err:#}").contains("writing remote auth header to container stdin"), "{err:#}");
    assert!(rig.stdin_blob().is_none(), "the fake container never read its stdin");
    assert_eq!(
        rig.docker_verbs(),
        vec!["image inspect", "run --rm", "kill darkmux-dispatch-boundary.solo.adhoc.coder.pin"],
        "the run, then the armed guard's kill by name"
    );
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.error"]);
}

#[test]
#[serial]
fn force_container_puts_a_tool_less_hosted_role_in_the_container() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("PIN_HOSTED_KEY", "sk-pin");
    hosted_profiles(&rig, "http://127.0.0.1:9/v1");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.role_id = "pr-reviewer".into();
    o.force_container = true;
    let (res, _) = run(&rig, o);
    res.expect("forced into the container");
    assert!(rig.docker_run().is_some());
}


#[test]
#[serial]
fn a_managed_utility_model_is_loaded_at_its_own_window_before_the_container() {
    own_process!();
    let rig = Rig::new();
    fs::write(
        &rig.profiles,
        json!({
            "profiles": {"fast": {"models": [{"id": "model-a", "n_ctx": 32000}]}},
            "default_profile": "fast",
            "internal": {"utility": {"id": "util-m", "n_ctx": 16384}}
        })
        .to_string(),
    )
    .unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, stderr) = run(&rig, rig.opts());
    res.unwrap();
    let argv = rig.docker_run().unwrap();
    assert!(!stderr.contains("no compactor is bound"), "{stderr}");
    let lms = rig.lms_log();
    let load = lms.iter().position(|l| l == "load util-m --context-length 16384 --identifier darkmux:util-m -y");
    assert!(load.is_some(), "the utility loads at ITS window (#1616): {lms:?}");
    assert!(has_pair(&argv, "--compactor-model", "darkmux:util-m"), "{argv:?}");
    assert!(has_pair(&argv, "--compactor-context-window", "16384"), "{argv:?}");
    assert!(has_pair(&argv, "--context-window", "32000"), "{argv:?}");
}

#[test]
#[serial]
fn no_bound_compactor_is_said_out_loud() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, stderr) = run(&rig, rig.opts());
    res.unwrap();
    assert!(stderr.contains("no compactor is bound for this dispatch"), "{stderr}");
    assert!(!rig.docker_run().unwrap().contains(&"--compactor-model".to_string()));
}

#[test]
#[serial]
fn a_utility_model_on_an_unmanaged_endpoint_compacts_there_and_is_never_loaded() {
    own_process!();
    let rig = Rig::new();
    fs::write(
        &rig.profiles,
        json!({
            "schema_version": "2.1",
            "profiles": {"fast": {"models": [{"id": "model-a", "n_ctx": 32000}]}},
            "default_profile": "fast",
            "endpoints": {"mlx-local": {"url": "http://127.0.0.1:8080/v1", "dialect": "chat-completions-max-tokens"}},
            "internal": {"utility": {"id": "mlx-util", "n_ctx": 16384, "endpoint": "mlx-local"}}
        })
        .to_string(),
    )
    .unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    let argv = rig.docker_run().unwrap();
    for (flag, value) in [
        ("--compactor-model", "mlx-util"),
        ("--compactor-chat-url", "http://host.docker.internal:8080/v1/chat/completions"),
        ("--compactor-dialect", "chat-completions-max-tokens"),
        ("--compactor-context-window", "16384"),
    ] {
        assert!(has_pair(&argv, flag, value), "`{flag} {value}` missing: {argv:?}");
    }
    assert!(rig.lms_log().iter().all(|l| !l.contains("mlx-util")), "{:?}", rig.lms_log());
}


const CHECKPOINT: &str = r#"{"schema_version":3,"role_id":"coder","messages":[]}"#;

#[test]
#[serial]
fn a_resume_stages_the_origin_checkpoint_and_a_clean_finish_closes_the_origin() {
    own_process!();
    let rig = Rig::new();
    let work = rig.state.join("work");
    fs::create_dir_all(&work).unwrap();

    // 1. An origin run that leaves a checkpoint and does not finish cleanly.
    rig.container(ONE_TURN, ENVELOPE, "", 1);
    rig.fake("run-script", format!("printf '%s' '{CHECKPOINT}' > \"$out/checkpoint.json\"\n"));
    let mut o = rig.opts();
    o.workdir = Some(work.clone());
    let (first, _) = run(&rig, o);
    let origin = first.unwrap().out_dir.unwrap();
    assert!(origin.join("checkpoint.json").is_file());
    let origin_meta = |dir: &Path| -> Value {
        let mut name = dir.file_name().unwrap().to_os_string();
        name.push(".resume_origin.json");
        serde_json::from_str(&fs::read_to_string(dir.with_file_name(name)).unwrap()).unwrap()
    };
    assert_eq!(origin_meta(&origin)["container"], "darkmux-dispatch-boundary.solo.adhoc.coder.pin");

    // 2. Its resume: the checkpoint lands in the NEW out-dir and the
    // container is told to reload it.
    rig.reset_calls();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.workdir = Some(work.clone());
    o.resume_from = Some(origin.clone());
    let (second, stderr) = run(&rig, o);
    let second = second.expect("a valid resume runs");
    let out = second.out_dir.clone().unwrap();
    assert_ne!(out, origin);
    assert_eq!(fs::read_to_string(out.join("checkpoint.json")).unwrap(), CHECKPOINT);
    assert!(
        stderr.contains(&format!("darkmux dispatch: resuming from checkpoint at {} (staged into {})", origin.display(), out.display())),
        "{stderr}"
    );
    let argv = rig.docker_run().unwrap();
    assert!(has_pair(&argv, "--resume", "/darkmux-out/checkpoint.json"), "{argv:?}");
    let starts: Vec<Value> = rig.flows().into_iter().filter(|r| r["action"] == "dispatch.start").collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["execution_id"], starts[1]["execution_id"]);
    assert_eq!(second.execution.as_ref().unwrap().to_string(), starts[0]["execution_id"].as_str().unwrap());
    assert!(payload(&starts[0]).get("resumed_from").is_none());
    assert_eq!(payload(&starts[1])["resumed_from"], origin.display().to_string());
    assert_eq!(origin_meta(&origin)["containers"], json!(["darkmux-dispatch-boundary.solo.adhoc.coder.pin"]));

    // 3. The resume finished cleanly, so its origin is complete: a second
    // resume of it is refused before any container.
    rig.reset_calls();
    let mut o = rig.opts();
    o.workdir = Some(work);
    o.resume_from = Some(origin);
    let (third, _) = run(&rig, o);
    let err = format!("{:#}", third.expect_err("a completed origin cannot be resumed"));
    assert!(err.contains("RESUME ALREADY COMPLETED"), "{err}");
    assert!(rig.docker_calls().is_empty(), "refused before the image check: {:?}", rig.docker_verbs());
}

// The sampler ticks every 2s of real time: these tests hold the container open and assert records, never
// how many ticks ran (#3621).

fn telemetry_lms(rig: &Rig) -> Vec<Value> {
    lms_events(&rig.flows())
}

fn lms_events(flows: &[Value]) -> Vec<Value> {
    flows.iter().filter(|r| r["action"] == "telemetry.lms").map(|r| payload(r).clone()).collect()
}

fn replace_file(path: &Path, body: &str) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body).unwrap();
    fs::rename(&tmp, path).unwrap();
}

#[test]
#[serial]
fn the_first_lms_sample_is_a_baseline_tagged_by_seat() {
    own_process!();
    let rig = Rig::new();
    fs::write(
        &rig.profiles,
        json!({
            "profiles": {"fast": {"models": [{"id": "model-a", "n_ctx": 32000}]}},
            "default_profile": "fast",
            "internal": {"utility": {"id": "util-m", "n_ctx": 16384}}
        })
        .to_string(),
    )
    .unwrap();
    rig.resident(&[("darkmux:model-a", "model-a", 32000), ("darkmux:util-m", "util-m", 16384), ("users-own", "users-own", 4096)]);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let watcher = rig.hold_open_until(|flows| lms_events(flows).len() >= 3);
    let (res, _) = run(&rig, rig.opts());
    watcher.join().unwrap();
    res.unwrap();
    assert_eq!(
        telemetry_lms(&rig),
        vec![
            json!({"event": "load", "model": "model-a", "gb": 1, "role": "primary", "baseline": true}),
            json!({"event": "load", "model": "util-m", "gb": 1, "role": "utility", "baseline": true}),
            json!({"event": "load", "model": "users-own", "gb": 1, "role": "resident", "baseline": true}),
        ]
    );
}

#[test]
#[serial]
fn a_residency_change_mid_run_is_recorded_as_an_unload_and_a_load() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    // Once a first tick has recorded the baseline, model-b replaces model-a;
    // the run ends once a later tick has recorded the change.
    let (ps, mid) = (rig.fakes.join("lms-ps.json"), lms_ps(&[("darkmux:model-b", "model-b", 8192)]));
    let mut swapped = false;
    let watcher = rig.hold_open_until(move |flows| {
        let lms = lms_events(flows);
        if !swapped && !lms.is_empty() {
            replace_file(&ps, &mid);
            swapped = true;
        }
        lms.iter().any(|p| p["event"] == "unload")
    });
    let (res, _) = run(&rig, rig.opts());
    watcher.join().unwrap();
    res.unwrap();
    assert_eq!(
        telemetry_lms(&rig),
        vec![
            json!({"event": "load", "model": "model-a", "gb": 1, "role": "primary", "baseline": true}),
            json!({"event": "load", "model": "model-b", "gb": 1, "role": "resident"}),
            json!({"event": "unload", "model": "model-a", "role": "primary"}),
        ],
        "a baseline, then only the changes"
    );
}

fn scenario(rig: &mut Rig, lines: &str) -> PathBuf {
    let path = rig.state.join("scenario.jsonl");
    fs::write(&path, lines).unwrap();
    rig.env().set("DARKMUX_HOST_SOURCE_SCRIPT", &path);
    path
}

struct ServerStandIn(std::process::Child);

impl ServerStandIn {
    fn id(&self) -> u32 {
        self.0.id()
    }
    fn alive(&self) -> bool {
        let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &self.id().to_string()]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        !stat.trim().is_empty() && !stat.trim_start().starts_with('Z')
    }
}

impl Drop for ServerStandIn {
    fn drop(&mut self) {
        let _ = darkmux_types::child_registry::kill_group(self.id(), darkmux_types::child_registry::SIGKILL);
        let _ = self.0.wait();
    }
}

fn engine_server_stand_in(endpoint: &str) -> ServerStandIn {
    let mut cmd = std::process::Command::new("sleep");
    cmd.arg("30");
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let child = cmd.spawn().unwrap();
    let stamp = (0..50)
        .find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            darkmux_platform::current().process_start_stamp(child.id())
        })
        .expect("a start stamp");
    let model = format!("TensorFold/{endpoint}");
    let rec = darkmux_types::engine_record::EngineRecord {
        schema: darkmux_types::engine_record::ENGINE_RECORD_SCHEMA,
        endpoint: endpoint.into(),
        engine: "tensorfold".into(),
        model: model.clone(),
        n_ctx: 8192,
        port: 1,
        pid: child.id(),
        start_stamp: stamp,
        owner_pid: std::process::id(),
        argv: vec!["tensorfold-native".into(), "--name".into(), format!("darkmux:{model}")],
        log: "/dev/null".into(),
        started_at_ms: 0,
        engine_version: "tensorfold-native 1.2.4".into(),
        model_dir: None,
        model_files: None,
    };
    darkmux_types::engine_record::write_in(&darkmux_types::engine_record::dir(), &rec).unwrap();
    ServerStandIn(child)
}

fn rests(rig: &Rig) -> Vec<Value> {
    rests_in(&rig.flows())
}

fn rests_in(flows: &[Value]) -> Vec<Value> {
    flows.iter().filter(|r| r["action"] == "dispatch.rest").cloned().collect()
}

fn rested_with(flows: &[Value], key: &str, value: &str) -> bool {
    rests_in(flows).iter().any(|r| payload(r)[key] == value)
}

#[test]
#[serial]
fn a_critical_machine_trips_the_breaker_writes_the_pace_file_and_ejects_darkmux_models() {
    own_process!();
    let mut rig = Rig::new();
    let script = scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "critical"}}"#);
    rig.resident(&[("darkmux:model-a", "model-a", 32000), ("users-own", "users-own", 4096)]);
    rig.fake("lms-ps-after-unload.json", lms_ps(&[("users-own", "users-own", 4096)]));
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    rig.fake("run-script", "sleep 3\n");
    // (#3450, operator "Stop all") An engine server darkmux started, held by
    // another dispatch's lease: tier 5 stops it too.
    let server = engine_server_stand_in("tf");
    let other = darkmux_types::residency_lease::LeaseGuard::acquire();
    other.write(&["darkmux:TensorFold/tf".to_string()]).unwrap();
    let (res, stderr) = run(&rig, rig.opts());
    let out = res.unwrap().out_dir.unwrap();
    let sim = script.display().to_string();
    assert!(stderr.contains("darkmux: ⚠ host source — SIMULATED host readings"), "{stderr}");
    let r = rests(&rig);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(
        payload(&r[0]),
        &json!({"reason": "thermal-critical", "state": "critical", "pause": true, "simulated_host_source": sim})
    );
    let pace: Value = serde_json::from_str(&fs::read_to_string(out.join("pace.json")).unwrap()).unwrap();
    assert_eq!((pace["pause"].as_bool(), pace["reason"].as_str()), (Some(true), Some("thermal-critical")));
    // Tier 5: every darkmux-owned resident is unloaded; the user's is not.
    let unloads: Vec<String> = rig.lms_log().into_iter().filter(|l| l.starts_with("unload")).collect();
    assert_eq!(unloads, vec!["unload darkmux:model-a"]);
    let eject = payload(&rig.record("thermal.tier5_eject")).clone();
    assert_eq!(eject["ejected"], json!([{"identifier": "darkmux:model-a", "context": 32000}]), "{eject}");
    assert_eq!(eject["user_loaded_count"], 1);
    assert_eq!(eject["stopped_servers"], json!([{"endpoint": "tf", "model": "TensorFold/tf", "pid": server.id()}]), "{eject}");
    assert!(!server.alive(), "the held engine server is stopped");
    drop(other);
    let hw = payload(&rig.record("dispatch.complete"))["host_window"].clone();
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) || darkmux_platform::current().memory_snapshot().is_some() {
        assert_eq!((hw["thermal_worst_state"].as_str(), hw["simulated_host_source"].as_str()), (Some("critical"), Some(sim.as_str())));
    } else {
        // ODDITY (#3237): the host window exists only when the CPU/RAM/GPU probe read something.
        assert!(hw.is_null(), "{hw}");
    }
}

#[test]
#[serial]
fn a_serious_machine_pauses_the_run_and_resumes_it_when_nominal() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_THERMAL_RESUME_HOLD_MS", "1");
    scenario(&mut rig, "{\"hold_ms\": 2500, \"thermal\": {\"state\": \"serious\"}}\n{\"hold_ms\": 600000, \"thermal\": {\"state\": \"nominal\"}}\n");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let watcher = rig.hold_open_until(|flows| rested_with(flows, "state", "nominal"));
    let (res, _) = run(&rig, rig.opts());
    watcher.join().unwrap();
    let out = res.unwrap().out_dir.unwrap();
    let r: Vec<(String, String, bool)> = rests(&rig)
        .iter()
        .map(|r| {
            let p = payload(r);
            (p["reason"].as_str().unwrap().into(), p["state"].as_str().unwrap().into(), p["pause"].as_bool().unwrap())
        })
        .collect();
    assert_eq!(r, vec![("thermal".into(), "serious".into(), true), ("thermal".into(), "nominal".into(), false)]);
    assert!(rests(&rig).iter().all(|r| r["level"] == "info"), "routine pacing is info");
    let pace: Value = serde_json::from_str(&fs::read_to_string(out.join("pace.json")).unwrap()).unwrap();
    assert_eq!(pace["pause"], false, "{pace}");
}

#[test]
#[serial]
fn a_fair_machine_enters_the_duty_cycle_and_leaves_it_when_nominal() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_THERMAL_RESUME_HOLD_MS", "1");
    scenario(&mut rig, "{\"hold_ms\": 2500, \"thermal\": {\"state\": \"fair\"}}\n{\"hold_ms\": 600000, \"thermal\": {\"state\": \"nominal\"}}\n");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let watcher = rig.hold_open_until(|flows| rested_with(flows, "state", "nominal"));
    let (res, _) = run(&rig, rig.opts());
    watcher.join().unwrap();
    res.unwrap();
    let r: Vec<Value> = rests(&rig).iter().map(|r| payload(r).clone()).collect();
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!((r[0]["reason"].as_str(), r[0]["state"].as_str(), r[0]["pause"].as_bool()), (Some("thermal-duty-cycle"), Some("fair"), Some(false)));
    assert_eq!(r[0]["delay_ms"], 15000, "the entry carries its delay");
    assert_eq!((r[1]["reason"].as_str(), r[1]["state"].as_str(), r[1]["pause"].as_bool()), (Some("thermal-duty-cycle"), Some("nominal"), Some(false)));
    assert!(r[1].get("delay_ms").is_none(), "{:?}", r[1]);
}

#[test]
#[serial]
fn a_low_battery_pauses_the_run() {
    own_process!();
    let mut rig = Rig::new();
    scenario(&mut rig, r#"{"hold_ms": 600000, "battery": {"charge_pct": 10}}"#);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    rig.fake("run-script", "sleep 3\n");
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    let r = rests(&rig);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0]["level"], "info");
    let p = payload(&r[0]);
    assert_eq!((p["reason"].as_str(), p["state"].as_str(), p["pause"].as_bool()), (Some("battery"), Some("10% (floor 50%)"), Some(true)));
}

#[test]
#[serial]
fn the_episode_limit_holds_the_run_for_the_operator() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_THERMAL_EPISODE_THRESHOLD", "1");
    scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "serious"}}"#);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    rig.fake("run-script", "sleep 3\n");
    let (res, stderr) = run(&rig, rig.opts());
    let out = res.unwrap().out_dir.unwrap();
    assert!(stderr.contains("darkmux: this machine reached `serious` 1 time(s) this mission — pausing indefinitely"), "{stderr}");
    let r = rests(&rig);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0]["level"], "warn", "an operator-actionable hold");
    let p = payload(&r[0]);
    assert_eq!((p["reason"].as_str(), p["episode"].as_u64(), p["pause"].as_bool()), (Some("thermal-episode-limit"), Some(1), Some(true)));
    assert!(p["checklist"].as_str().unwrap().starts_with("worth checking: ambient temperature"));
    let hint = p["resume_hint"].as_str().unwrap();
    assert!(hint.starts_with(&format!("darkmux dispatch coder --resume-from {} --workdir ", out.display())), "{hint}");
}

#[test]
#[serial]
fn a_dispatch_emits_the_machine_curve_only_when_no_one_else_holds_the_sampler_lock() {
    own_process!();
    let rig = Rig::new();
    let lock = rig.state.join("liveness/host-sampler.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    // Held by a live process (this test's parent), heartbeating now.
    let parent = std::os::unix::process::parent_id();
    fs::write(
        &lock,
        json!({"pid": parent, "machine_uid": null, "started_ts_ms": now, "heartbeat_ts_ms": now, "interval_ms": 600000, "owner": "daemon"}).to_string(),
    )
    .unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    assert!(!rig.actions().contains(&"machine.telemetry".to_string()), "{:?}", rig.actions());
    // The same dispatch with the lock free is the machine's sampler.
    fs::remove_file(&lock).unwrap();
    let watcher = rig.hold_open_until(|flows| flows.iter().any(|r| r["action"] == "machine.telemetry"));
    let (res, _) = run(&rig, rig.opts());
    watcher.join().unwrap();
    res.unwrap();
    let curve = rig.record("machine.telemetry");
    assert_eq!(curve["source"], "host");
    assert!(payload(&curve).get("sampled_at_ms").is_some(), "{curve}");
}


#[test]
#[serial]
fn a_malformed_user_role_file_fails_role_loading() {
    own_process!();
    let rig = Rig::new();
    let roles = rig.state.join("roles");
    fs::create_dir_all(&roles).unwrap();
    fs::write(
        roles.join("broken.json"),
        r#"{"schema_version":"1.0","id":"broken","role_family":"bogus","description":"d","skills":[],"tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
    )
    .unwrap();
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("a broken role file"));
    assert!(err.starts_with("loading crew roles for internal dispatch: role `broken` has `role_family: \"bogus\"`"), "{err}");
    // ODDITY (#3237): roles load twice; routing loads them first, so this refuses before the image check.
    assert!(rig.docker_calls().is_empty(), "{:?}", rig.docker_verbs());
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn an_out_dir_that_cannot_be_made_fails_before_start_and_reclaims_the_auto_workspace() {
    own_process!();
    let rig = Rig::new();
    let blocker = rig.state.join("a-file");
    fs::write(&blocker, "x").unwrap();
    let mut o = rig.opts();
    o.host_out = Some(blocker.join("out"));
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("out-dir under a file"));
    assert!(err.contains("a-file/out: Not a directory"), "{err}");
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
    let left: Vec<_> = fs::read_dir(rig.state.join("tmp")).unwrap().filter_map(|e| e.ok()).collect();
    assert!(left.is_empty(), "the auto workspace is reclaimed: {:?}", left.iter().map(|e| e.file_name()).collect::<Vec<_>>());
}

#[test]
#[serial]
fn a_hosted_brain_whose_key_is_unset_fails_before_start() {
    own_process!();
    let rig = Rig::new();
    hosted_profiles(&rig, "http://127.0.0.1:9/v1");
    let (res, _) = run(&rig, rig.opts());
    let err = format!("{:#}", res.expect_err("no key"));
    assert!(err.contains("PIN_HOSTED_KEY"), "the error names the variable: {err}");
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn an_unmanaged_compactor_whose_key_is_unset_fails_after_start_and_closes_it() {
    own_process!();
    let rig = Rig::new();
    fs::write(
        &rig.profiles,
        json!({
            "schema_version": "2.1",
            "profiles": {"fast": {"models": [{"id": "model-a", "n_ctx": 32000}]}},
            "default_profile": "fast",
            "endpoints": {"mlx-local": {"url": "http://127.0.0.1:8080/v1", "auth": {"type": "bearer", "key_env": "PIN_UTIL_KEY"}}},
            "internal": {"utility": {"id": "mlx-util", "n_ctx": 16384, "endpoint": "mlx-local"}}
        })
        .to_string(),
    )
    .unwrap();
    let mut o = rig.opts();
    o.record_context = Some(crawl_unit(Some("pin-crawl")));
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("no compactor key"));
    assert!(err.contains("PIN_UTIL_KEY"), "{err}");
    assert!(rig.docker_run().is_none());
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.error"]);
    assert_eq!(payload(&rig.record("dispatch.error"))["context"], json!({"unit": "unit-1", "workspace": "pin-crawl"}));
}

#[test]
#[serial]
fn a_panic_after_the_threads_start_still_closes_the_start_and_kills_by_name() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_TEST_PANIC_AFTER_GUARD_SPAWN", "1");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let opts = rig.opts();
    let baseline = darkmux_crew::concurrent_dispatch::active_detached_thread_count();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dispatch(opts)));
    // The guards only SIGNAL the threads; wait for them to leave, so this
    // process never exits under a live thread (and every kill has landed).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while darkmux_crew::concurrent_dispatch::active_detached_thread_count() != baseline {
        assert!(std::time::Instant::now() < deadline, "a dispatch thread outlived the panic");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let msg = caught.err().and_then(|p| p.downcast_ref::<&str>().map(|s| s.to_string())).expect("dispatch panicked");
    assert!(msg.contains("#2642 test-injected panic"), "{msg}");
    assert_eq!(bookends(&rig), vec!["dispatch.start", "dispatch.error"]);
    assert_eq!(payload(&rig.record("dispatch.error"))["error"], "dispatch terminated before completion (early return or panic)");
    assert!(
        rig.docker_verbs().contains(&"kill darkmux-dispatch-boundary.solo.adhoc.coder.pin".to_string()),
        "{:?}",
        rig.docker_verbs()
    );
}


fn crawl_unit(workspace: Option<&str>) -> darkmux_flow::payload::RecordContext {
    darkmux_flow::payload::RecordContext {
        unit: Some("unit-1".into()),
        workspace: workspace.map(str::to_string),
        ..Default::default()
    }
}

#[test]
#[serial]
fn a_breaker_on_a_crawl_unit_drops_the_crawls_stop_file_and_carries_its_context() {
    own_process!();
    let mut rig = Rig::new();
    scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "critical"}}"#);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    rig.fake("run-script", "sleep 3\n");
    let mut o = rig.opts();
    o.record_context = Some(crawl_unit(Some("pin-crawl")));
    let (res, _) = run(&rig, o);
    res.unwrap();
    let stop = rig.state.join("crawl/pin-crawl/STOP");
    assert!(stop.is_file(), "the breaker stops the crawl");
    // An ad hoc session belongs to no mission, so the STOP names none.
    assert_eq!(fs::read_to_string(&stop).unwrap(), "thermal-critical\n");
    for action in ["dispatch.start", "dispatch.rest", "dispatch.complete"] {
        let p = payload(&rig.record(action)).clone();
        assert_eq!(p["context"], json!({"unit": "unit-1", "workspace": "pin-crawl"}), "{action}: {p}");
    }
    assert!(!rig.actions().iter().any(|a| a == FlowAction::ThermalStopUnresolved.as_str()), "{:?}", rig.actions());
}

#[test]
#[serial]
fn a_breaker_in_a_mission_signs_the_stop_file_with_the_mission() {
    own_process!();
    let mut rig = Rig::new();
    scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "critical"}}"#);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    rig.fake("run-script", "sleep 3\n");
    let mut o = rig.opts();
    o.session = SessionId::step(RunId::mission("m-pin").unwrap(), "s1");
    o.record_context = Some(crawl_unit(Some("pin-crawl")));
    let (res, _) = run(&rig, o);
    res.unwrap();
    assert_eq!(fs::read_to_string(rig.state.join("crawl/pin-crawl/STOP")).unwrap(), "thermal-critical mission=m-pin\n");
}

#[test]
#[serial]
fn a_breaker_on_a_crawl_unit_with_no_stop_path_says_so() {
    own_process!();
    let mut rig = Rig::new();
    scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "critical"}}"#);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    rig.fake("run-script", "sleep 3\n");
    let mut o = rig.opts();
    o.record_context = Some(crawl_unit(None));
    let (res, _) = run(&rig, o);
    res.unwrap();
    let warn: Vec<Value> = rig.flows().into_iter().filter(|r| r["level"] == "warn" && r["source"] == "thermal").collect();
    assert_eq!(warn.len(), 1, "{:?}", rig.actions());
    assert_eq!(warn[0]["action"], "thermal.stop_unresolved");
    let p = payload(&warn[0]);
    assert_eq!(
        (p["stop_written"].as_bool(), p["cause"].as_str(), p["reason"].as_str()),
        (Some(false), Some("path_underivable"), Some("record_context.workspace is missing"))
    );
    assert_eq!(p["context"], json!({"unit": "unit-1"}));
}

#[test]
#[serial]
fn an_operator_hold_on_a_crawl_unit_with_no_stop_path_says_so() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_THERMAL_EPISODE_THRESHOLD", "1");
    scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "serious"}}"#);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    rig.fake("run-script", "sleep 3\n");
    let mut o = rig.opts();
    o.record_context = Some(crawl_unit(None));
    let (res, _) = run(&rig, o);
    res.unwrap();
    let warn: Vec<Value> = rig.flows().into_iter().filter(|r| r["level"] == "warn" && r["source"] == "thermal").collect();
    assert_eq!(warn.len(), 1, "{:?}", rig.actions());
    assert_eq!(warn[0]["action"], "thermal.stop_unresolved");
    let p = payload(&warn[0]);
    assert_eq!(
        (p["stop_written"].as_bool(), p["cause"].as_str(), p["reason"].as_str()),
        (Some(false), Some("path_underivable"), Some("record_context.workspace is missing"))
    );
    assert_eq!(p["context"], json!({"unit": "unit-1"}));
}

#[test]
#[serial]
fn a_pause_held_past_its_limit_trips_the_breaker_without_an_eject() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_THERMAL_MAX_PAUSE_MS", "1");
    scenario(&mut rig, r#"{"hold_ms": 600000, "thermal": {"state": "serious"}}"#);
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let watcher = rig.hold_open_until(|flows| rested_with(flows, "reason", "thermal-critical"));
    let (res, _) = run(&rig, rig.opts());
    watcher.join().unwrap();
    res.unwrap();
    let r: Vec<(String, String, bool)> = rests(&rig)
        .iter()
        .map(|r| {
            let p = payload(r);
            (p["reason"].as_str().unwrap().into(), p["state"].as_str().unwrap().into(), p["pause"].as_bool().unwrap())
        })
        .collect();
    assert_eq!(r, vec![("thermal".into(), "serious".into(), true), ("thermal-critical".into(), "serious".into(), true)]);
    // Tier 5 is for a literal `critical` reading only.
    assert!(rig.lms_log().iter().all(|l| !l.starts_with("unload")), "{:?}", rig.lms_log());
    let tier5 = [FlowAction::ThermalTier5Eject.as_str(), FlowAction::ThermalTier5EjectFailed.as_str()];
    assert!(!rig.actions().iter().any(|a| tier5.contains(&a.as_str())), "{:?}", rig.actions());
}

#[test]
#[serial]
fn a_disarmed_thermal_tier_is_announced_at_start() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_THERMAL_RESUME_AT", "nominal");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, stderr) = run(&rig, rig.opts());
    res.unwrap();
    assert_eq!(stderr.matches("tier 2 DISARMED").count(), 1, "said once, at start");
    assert!(stderr.contains("darkmux: ⚠ thermal ladder — tier 2 DISARMED for this dispatch: resume_at=`nominal`"), "{stderr}");
}

#[test]
#[serial]
fn a_one_ms_machine_interval_stamps_the_previous_writes_cost_on_the_next_sample() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "1");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let watcher = rig.hold_open_until(|flows| flows.iter().filter(|r| r["action"] == "machine.telemetry").count() >= 2);
    let (res, _) = run(&rig, rig.opts());
    watcher.join().unwrap();
    res.unwrap();
    let curve: Vec<Value> = rig.flows().into_iter().filter(|r| r["action"] == "machine.telemetry").map(|r| payload(&r).clone()).collect();
    assert!(curve.len() >= 2, "{curve:?}");
    assert!(curve[0].get("prev_record_write_ms").is_none(), "the first has no previous write: {}", curve[0]);
    assert!(curve[1]["prev_record_write_ms"].is_u64(), "{}", curve[1]);
    assert_eq!(curve[0]["interval_ms"], 1);
}

#[test]
#[serial]
fn a_zero_machine_sampler_interval_never_emits_the_machine_curve() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "0");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (res, _) = run(&rig, rig.opts());
    res.unwrap();
    assert!(!rig.actions().contains(&"machine.telemetry".to_string()), "{:?}", rig.actions());
    assert!(!rig.state.join("liveness/host-sampler.lock").exists());
}

#[test]
#[serial]
fn a_sampler_lock_released_mid_run_is_taken_over() {
    own_process!();
    let rig = Rig::new();
    let lock = rig.state.join("liveness/host-sampler.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let parent = std::os::unix::process::parent_id();
    fs::write(
        &lock,
        json!({"pid": parent, "machine_uid": null, "started_ts_ms": now, "heartbeat_ts_ms": now, "interval_ms": 600000, "owner": "daemon"}).to_string(),
    )
    .unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    // Released once, after a first tick is recorded, so the sampler started
    // while it was held.
    let mut released = false;
    let watcher = rig.hold_open_until(move |flows| {
        if !released && !lms_events(flows).is_empty() {
            fs::remove_file(&lock).unwrap();
            released = true;
        }
        flows.iter().any(|r| r["action"] == "machine.telemetry")
    });
    let (res, _) = run(&rig, rig.opts());
    watcher.join().unwrap();
    res.unwrap();
    assert!(rig.actions().contains(&"machine.telemetry".to_string()), "{:?}", rig.actions());
}

#[test]
#[serial]
fn an_existing_out_dir_is_refused_before_start() {
    own_process!();
    let rig = Rig::new();
    let out = rig.state.join("out");
    fs::create_dir_all(&out).unwrap();
    let mut o = rig.opts();
    o.host_out = Some(out.clone());
    let (res, _) = run(&rig, o);
    let err = format!("{:#}", res.expect_err("an existing out-dir"));
    assert!(err.contains(&format!("refusing to create {} — something already exists at that path", out.display())), "{err}");
    assert!(rig.docker_run().is_none());
    assert!(bookends(&rig).is_empty(), "records: {:?}", rig.actions());
}

#[test]
#[serial]
fn a_session_id_with_characters_docker_refuses_reaches_the_container_name_escaped() {
    own_process!();
    let rig = Rig::new();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.session = SessionId::adhoc(RunId::standalone("boundary").unwrap(), "coder", "a+b/c d");
    let (res, _) = run(&rig, o);
    res.unwrap();
    // ODDITY (#3237): the wire form already escapes, so the name's `-` substitution never fires for a session id.
    assert_eq!(arg_after(&rig.docker_run().unwrap(), "--name"), Some("darkmux-dispatch-boundary.solo.adhoc.coder.a_2Bb_2Fc_20d"));
}

#[test]
#[serial]
fn a_role_with_an_empty_feedback_template_map_forwards_none() {
    own_process!();
    let rig = Rig::new();
    let roles = rig.state.join("roles");
    fs::create_dir_all(&roles).unwrap();
    fs::write(
        roles.join("pin-fb.json"),
        r#"{"schema_version":"1.0","id":"pin-fb","description":"d","skills":[],"tool_palette":{"allow":["read"],"deny":[]},"escalation_contract":"bail-with-explanation","feedback_templates":{}}"#,
    )
    .unwrap();
    fs::write(roles.join("pin-fb.md"), "# FB\n").unwrap();
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let mut o = rig.opts();
    o.role_id = "pin-fb".into();
    let (res, _) = run(&rig, o);
    res.unwrap();
    assert!(!rig.docker_run().unwrap().contains(&"--feedback-templates-json".to_string()));
}

#[test]
#[serial]
fn the_context_telemetry_carries_the_earliest_compaction_trigger() {
    own_process!();
    let traj = concat!(
        r#"{"type":"dispatch.context","seq":1,"ts":2,"used":1000,"max":32000}"#,
        "\n"
    );
    for (tokens, ratio, want) in [(None, None, 16000u64), (Some(10000), Some(0.25f32), 8000), (Some(5000), Some(0.25), 5000), (Some(9000), None, 9000)] {
        let rig = Rig::new();
        rig.container(traj, ENVELOPE, "", 0);
        let mut o = rig.opts();
        o.compaction.threshold_tokens = tokens;
        o.compaction.threshold_ratio = ratio;
        let (res, _) = run(&rig, o);
        res.unwrap();
        let ctx = payload(&rig.record("telemetry.context")).clone();
        assert_eq!(ctx, json!({"used": 1000, "max": 32000, "threshold": want}), "tokens={tokens:?} ratio={ratio:?}");
    }
}


fn windowed_profiles(rig: &Rig, policy: &str) {
    fs::write(
        &rig.profiles,
        json!({
            "profiles": {"cloud": {"models": [{"id": "gpt-remote", "n_ctx": 100000, "endpoint": "mock"}]}},
            "endpoints": {"mock": {
                "url": "http://127.0.0.1:9/v1",
                "auth": {"type": "bearer", "key_env": "PIN_HOSTED_KEY"},
                "limits": {"window": {"period": "1h", "calls": 1}, "policy": policy}
            }},
            "default_profile": "cloud"
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
#[serial]
fn a_full_window_is_surfaced_before_the_next_dispatch_starts() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("PIN_HOSTED_KEY", "sk-pin");
    // The first run spends under `off`, so nothing in this process has
    // surfaced the window yet; then the budget is switched on.
    windowed_profiles(&rig, "off");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    let (first, _) = run(&rig, rig.opts());
    first.unwrap();
    assert!(!rig.actions().contains(&"budget.warn".to_string()), "{:?}", rig.actions());
    windowed_profiles(&rig, "warn");
    let before = rig.flows().len();
    let (second, _) = run(&rig, rig.opts());
    second.unwrap();
    let after: Vec<Value> = rig.flows().into_iter().skip(before).collect();
    let actions: Vec<&str> = after.iter().map(|r| r["action"].as_str().unwrap_or("?")).collect();
    assert_eq!(&actions[..2], ["budget.warn", "dispatch.start"], "the gate speaks before the start: {actions:?}");
    let p = payload(&after[0]);
    assert_eq!(
        (p["scope"].as_str(), p["metric"].as_str(), p["spent"].as_u64(), p["limit"].as_u64()),
        (Some("endpoint"), Some("calls"), Some(2), Some(1))
    );
}

#[test]
#[serial]
fn a_window_filled_mid_run_pauses_the_container_through_the_pace_file() {
    own_process!();
    let mut rig = Rig::new();
    rig.env().set("PIN_HOSTED_KEY", "sk-pin");
    windowed_profiles(&rig, "wait");
    rig.container(ONE_TURN, ENVELOPE, "", 0);
    // The pacer checks on its first tick, then every 5s.
    rig.fake("run-script", "sleep 8\n");
    let (res, _) = run(&rig, rig.opts());
    let out = res.unwrap().out_dir.unwrap();
    assert!(rig.actions().contains(&"budget.wait".to_string()), "{:?}", rig.actions());
    let r = rests(&rig);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(payload(&r[0]), &json!({"reason": "budget", "state": "mock", "pause": true}));
    let pace: Value = serde_json::from_str(&fs::read_to_string(out.join("pace.json")).unwrap()).unwrap();
    assert_eq!((pace["pause"].as_bool(), pace["reason"].as_str()), (Some(true), Some("budget")));
}
