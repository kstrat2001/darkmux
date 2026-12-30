//! A local single-shot call (radio's answer) leases its model while it runs. A fake `lms` and a loopback server only.
//! Why: #1487, #2663.

use super::hosted_key_tests::{answer, read_request};
use super::*;
use darkmux_gestalt::mock::{HostOp, MockHost};
use darkmux_gestalt::Placement;
use darkmux_types::residency_lease::{live_leased_models, live_loaded_models_by_process, LeaseGuard};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

const OK: &str = r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

struct Env(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl Env {
    fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
        let saved = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
        for (k, v) in vars {
            put(k, v.map(Into::into));
        }
        Env(saved)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for (k, v) in self.0.drain(..) {
            put(k, v);
        }
    }
}

fn put(key: &str, value: Option<std::ffi::OsString>) {
    // SAFETY: every test here is #[serial].
    unsafe {
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
}

struct Call<T> {
    result: Result<DispatchResult>,
    /// What `during` saw while the model server held the request.
    seen: T,
    /// Models leased once the call has returned.
    left: Vec<String>,
    warned: Vec<String>,
    /// Each `lms` call, `ps` followed by the lease files there were when it ran.
    lms: Vec<String>,
}

struct Setup {
    /// `None` never answers.
    reply: Option<(u16, &'static str)>,
    /// The server is named as `model_base_url_override` instead of LM Studio's address.
    overridden: bool,
    /// What each `lms ps` lists as `darkmux:m`'s context, in order, 0 for not resident; the last one stays.
    ps: &'static [u32],
    unwritable: bool,
    timeout_seconds: u32,
    load_seconds: u32,
}

const ANSWERED: Setup = Setup { reply: Some((200, OK)), overridden: false, ps: &[8192], unwritable: false, timeout_seconds: 15, load_seconds: 0 };

/// `ps` lists what the script says, `load` and `unload` succeed; every call is logged to `lms.log`.
fn fake_lms(home: &std::path::Path, ps: &[u32], load_seconds: u32) -> String {
    for (n, ctx) in ps.iter().enumerate() {
        let listed = match ctx {
            0 => "[]".to_string(),
            _ => format!(r#"[{{"identifier":"darkmux:m","modelKey":"m","status":"idle","contextLength":{ctx}}}]"#),
        };
        std::fs::write(home.join(format!("ps-{}", (b'a' + n as u8) as char)), listed).unwrap();
    }
    let lms = home.join("lms");
    let script = format!(
        "#!/bin/sh\ncd '{}'\ncase \"$1\" in\n\
         ps) echo \"ps $(ls residency 2>/dev/null)\" >> lms.log\n\
         set -- ps-*; cat \"$1\"; [ $# -gt 1 ] && rm \"$1\"; exit 0 ;;\n\
         load) echo load >> lms.log; sleep {load_seconds} ;;\n\
         unload) echo unload >> lms.log ;;\n\
         *) exit 1 ;;\nesac\n",
        home.display()
    );
    std::fs::write(&lms, script).unwrap();
    std::fs::set_permissions(&lms, std::fs::Permissions::from_mode(0o755)).unwrap();
    lms.to_str().unwrap().to_string()
}

/// One answer from `darkmux:m`.
fn call_while<T: Send + 'static>(setup: Setup, during: impl FnOnce() -> T + Send + 'static) -> Call<T> {
    call_through(dispatch_local_single_shot, setup, during)
}

fn call_through<T: Send + 'static>(
    dispatch: impl FnOnce(DispatchOpts) -> Result<DispatchResult>,
    setup: Setup,
    during: impl FnOnce() -> T + Send + 'static,
) -> Call<T> {
    let home = TempDir::new().unwrap();
    let at = |name: &str| home.path().join(name).to_str().unwrap().to_string();
    let lms = fake_lms(home.path(), setup.ps, setup.load_seconds);
    if setup.unwritable {
        std::fs::write(at("residency"), "a file where the leases go").unwrap();
    }
    let profiles = at("profiles.json");
    // Already namespaced, so the id alone never tells an overridden server's model from darkmux's own.
    std::fs::write(&profiles, r#"{"profiles":{"p":{"models":[{"id":"darkmux:m","n_ctx":8192}]}},"default_profile":"p"}"#).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let (returned, call_returned) = std::sync::mpsc::channel::<()>();
    let reply = setup.reply;
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream);
        let seen = during();
        match reply {
            Some((status, body)) => drop(stream.write_all(answer(status, body).as_bytes())),
            None => {
                let _ = call_returned.recv_timeout(std::time::Duration::from_secs(20));
            }
        }
        seen
    });

    let flows = at("flows");
    let _env = Env::set(&[
        ("DARKMUX_HOME", home.path().to_str()),
        ("DARKMUX_FLOWS_DIR", Some(&flows)),
        ("DARKMUX_REDIS_URL", None),
        ("DARKMUX_LMS_BIN", Some(&lms)),
        ("DARKMUX_LMSTUDIO_URL", Some(&url)),
        ("DARKMUX_MEMORY_PRESSURE_GATE", Some("off")),
    ]);
    let mut opts = dispatch_preflight_probe_opts();
    opts.role_id = "pr-reviewer".to_string(); // built-in, tool-less
    opts.timeout_seconds = setup.timeout_seconds;
    opts.config_path = Some(profiles);
    opts.model_base_url_override = setup.overridden.then(|| format!("{url}/v1"));
    let mut result = None;
    let warned = capture_preflight_warnings(|| result = Some(dispatch(opts)));
    let left = LeaseGuard::acquire().all_live_leased_models();
    let _ = returned.send(());
    // A call that failed before it asked must not leave the server waiting.
    drop(std::net::TcpStream::connect(addr));
    let lms = std::fs::read_to_string(at("lms.log")).unwrap_or_default().lines().map(str::to_string).collect();
    Call { result: result.unwrap(), seen: server.join().unwrap(), left, warned, lms }
}

/// As another process reads this one's lease: every model named, and those confirmed loaded.
fn leased_now() -> (Vec<String>, Vec<String>) {
    let loaded = live_loaded_models_by_process(0).into_iter().flat_map(|(_, models)| models).collect();
    (live_leased_models(0), loaded)
}

fn only(id: &str) -> (Vec<String>, Vec<String>) {
    (vec![id.to_string()], vec![id.to_string()])
}

#[test]
#[serial]
fn a_local_answer_leases_its_model_and_releases_it_on_every_exit() {
    for (exit, reply, ok) in
        [("answered", Some((200, OK)), true), ("refused", Some((500, "{}")), false), ("timed out", None, false)]
    {
        let call = call_while(Setup { reply, timeout_seconds: if reply.is_some() { 15 } else { 1 }, ..ANSWERED }, leased_now);
        assert_eq!(call.result.is_ok(), ok, "{exit}: {:?}", call.result.err());
        assert_eq!(call.seen, only("darkmux:m"), "{exit}: leased, and read as in use, while the model answers");
        assert!(call.left.is_empty(), "{exit}: released after: {:?}", call.left);
    }
}

#[test]
#[serial]
fn an_answer_from_a_server_darkmux_did_not_load_leases_nothing() {
    let call = call_while(Setup { overridden: true, ..ANSWERED }, leased_now);
    call.result.expect("the mock answers");
    assert_eq!(call.seen, Default::default());
}

/// The Exclusive pass of a dispatch that starts while the answer is being written: it returns, and unloads nothing in use.
#[test]
#[serial]
fn a_dispatch_starting_mid_answer_neither_waits_nor_unloads_the_answering_model() {
    for wanted in ["m", "other"] {
        let call = call_while(ANSWERED, move || {
            let mut host = MockHost::new()
                .resident("darkmux:m", "m", 8192, Some(1_000))
                .resident("darkmux:idle", "idle", 8192, Some(1_000))
                .cataloged("other", 1_000);
            let want = Placement {
                model_key: wanted.to_string(),
                identifier: format!("darkmux:{wanted}"),
                min_ctx: 8192,
                seat: "coder".to_string(),
            };
            crate::concurrent_dispatch::ensure_wave_loaded(
                &[want],
                &crate::step_kinds::FixedEstimator::default(),
                &mut host,
                &LeaseGuard::acquire(),
                None,
                &crate::lms_room::ServerRoom::without_machine(),
            )
            .map(|()| host.ops)
        });
        call.result.expect("the answer completes");
        let ops = call.seen.expect("the other dispatch gets its model");
        let unloaded: Vec<&str> =
            ops.iter().filter_map(|op| match op { HostOp::Unload { identifier } => Some(identifier.as_str()), _ => None }).collect();
        assert_eq!(unloaded, ["darkmux:idle"], "wanting `{wanted}`: {ops:?}");
    }
}

#[test]
#[serial]
fn an_answer_goes_on_without_its_lease_when_the_home_cannot_be_written() {
    let call = call_while(Setup { unwritable: true, ..ANSWERED }, || ());
    assert_eq!(call.result.expect("the model is resident, so it answers").stdout, "ok");
    assert_eq!(call.warned.len(), 1, "{:?}", call.warned);
    assert!(call.warned[0].contains("darkmux:m") && call.warned[0].contains("writable"), "{:?}", call.warned);
}

/// Another process can unload the model between the listing that found it resident and the lease.
#[test]
#[serial]
fn a_resident_model_is_looked_at_again_once_leased() {
    for (then, looks, changes) in [
        (&[8192][..], Some(2), &[][..]),
        // Gone, then loaded again by another process.
        (&[8192, 0, 8192], Some(4), &[]),
        (&[8192, 0, 0, 0, 8192], None, &["load"]),
        // Its own lease must not refuse its reload.
        (&[8192, 0, 4096, 0, 8192], None, &["unload", "load"]),
    ] {
        let call = call_while(Setup { ps: then, ..ANSWERED }, leased_now);
        let (ps, changed): (Vec<&str>, Vec<&str>) = call.lms.iter().map(String::as_str).partition(|l| l.starts_with("ps"));
        assert!(call.result.is_ok(), "{then:?}: {:?} after {:?}", call.result.err(), call.lms);
        assert_eq!(changed, changes, "{then:?}");
        assert!(looks.is_none_or(|n| n == ps.len()), "{then:?}: {:?}", call.lms);
        assert!(call.lms[1].ends_with(".lease"), "{then:?}: leased before the second look: {:?}", call.lms);
        assert_eq!(call.seen, only("darkmux:m"), "{then:?}");
        assert!(call.left.is_empty(), "{then:?}: {:?}", call.left);
    }
}

/// Until the dispatch has a lease of its own, what the preflight hands over is all that keeps the model.
#[test]
#[serial]
fn a_sandboxed_dispatch_is_handed_the_lease_its_preflight_took() {
    let home = TempDir::new().unwrap();
    let lms = fake_lms(home.path(), &[8192], 0);
    let profiles = home.path().join("profiles.json");
    std::fs::write(&profiles, r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8192}]}},"default_profile":"p"}"#).unwrap();
    let _env = Env::set(&[
        ("DARKMUX_HOME", home.path().to_str()),
        ("DARKMUX_LMS_BIN", Some(&lms)),
        ("DARKMUX_MEMORY_PRESSURE_GATE", Some("off")),
    ]);
    let mut opts = dispatch_preflight_probe_opts();
    opts.config_path = Some(profiles.to_str().unwrap().to_string());
    let role = crate::loader::load_roles().unwrap().into_iter().find(|r| r.id == "pr-reviewer").unwrap();
    let (model, _, _, hold) = resolve_container_model(&role, &opts, None).unwrap();
    assert_eq!(model, "darkmux:m");
    assert_eq!(leased_now(), only("darkmux:m"));
    drop(hold);
    assert_eq!(leased_now(), Default::default());
}

/// Dropped by whichever thread cancels.
type Held = Arc<Mutex<Option<crate::step_stop::Wanted>>>;

fn held() -> Held {
    Arc::new(Mutex::new(Some(Default::default())))
}

/// `work` as the call `held` waits for.
fn for_caller<T>(held: &Held, work: impl FnOnce() -> T) -> T {
    let call = held.lock().unwrap().as_ref().unwrap().call(work);
    call()
}

/// Canceled `after` the request arrived; the call is timed from the cancel to its return.
fn canceled(reply: Option<(u16, &'static str)>, after: Duration) -> (Call<()>, Duration) {
    let wanted = held();
    let (canceled_at, at) = std::sync::mpsc::channel();
    let cancel = wanted.clone();
    let call = call_through(
        move |opts| for_caller(&wanted, || dispatch_local_single_shot(opts)),
        Setup { reply, ..ANSWERED },
        move || {
            std::thread::spawn(move || {
                std::thread::sleep(after);
                canceled_at.send(Instant::now()).unwrap();
                cancel.lock().unwrap().take();
            });
        },
    );
    let took = at.recv().unwrap().elapsed();
    (call, took)
}

/// The second waits out the 30 s a rate-limited endpoint asks for.
#[test]
#[serial]
fn a_canceled_answer_ends_its_call_and_releases_its_model() {
    for (at, reply) in [("mid-answer", None), ("between tries", Some((429, "{}")))] {
        let (call, took) = canceled(reply, Duration::from_millis(1500));
        let error = format!("{:#}", call.result.expect_err(at));
        assert!(error.contains("its caller canceled it"), "{at}: {error}");
        assert!(took < Duration::from_secs(10), "{at}: ended with the cancel, not the timeout: {took:?}");
        assert!(call.left.is_empty(), "{at}: {:?}", call.left);
    }
}

#[test]
#[serial]
fn an_answer_canceled_before_it_starts_touches_no_model() {
    let call = call_through(
        |opts| {
            let wanted = crate::step_stop::Wanted::default();
            let call = wanted.call(move || dispatch_local_single_shot(opts));
            drop(wanted);
            call()
        },
        ANSWERED,
        || (),
    );
    let error = format!("{:#}", call.result.expect_err("canceled"));
    assert!(error.contains("did not start"), "{error}");
    assert_eq!(call.lms, Vec::<String>::new());
}

/// The load itself is not cut short; what follows it is.
#[test]
#[serial]
fn an_answer_canceled_while_its_model_loads_records_no_call() {
    let mut records = vec![];
    let call = call_through(
        |opts| {
            let home = PathBuf::from(opts.config_path.as_ref().unwrap()).parent().unwrap().to_path_buf();
            let (wanted, session, log) = (held(), opts.session.clone(), home.join("lms.log"));
            let cancel = wanted.clone();
            let loading = std::thread::spawn(move || {
                let until = Instant::now() + Duration::from_secs(20);
                let started = || std::fs::read_to_string(&log).is_ok_and(|l| l.lines().any(|l| l == "load"));
                while !started() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(20));
                }
                cancel.lock().unwrap().take();
            });
            let result = for_caller(&wanted, || dispatch_local_single_shot(opts));
            loading.join().unwrap();
            let flows = home.join("flows");
            std::fs::create_dir_all(&flows).unwrap();
            records = drain_flow_records_for_session(&flows, &session);
            result
        },
        Setup { ps: &[0, 0, 8192], load_seconds: 1, ..ANSWERED },
        || (),
    );
    let error = format!("{:#}", call.result.expect_err("canceled"));
    assert!(call.lms.iter().any(|l| l == "load"), "{:?}", call.lms);
    let calls: Vec<_> = records.iter().filter(|r| r["action"].as_str().is_some_and(|a| a.starts_with("dispatch."))).collect();
    assert!(calls.is_empty(), "{error}: {calls:?}");
    assert!(error.contains("its caller canceled it"), "{error}");
    assert!(call.left.is_empty(), "{:?}", call.left);
}

/// Answers `GET /v1/models`; a `POST` streams nothing, or one piece when `first-piece` is there, and then hangs.
const HANGING_SERVER: &str = r#"
import json, os, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
a = sys.argv[1:]
port = int(a[a.index("--port") + 1]); name = a[a.index("--name") + 1]
home = os.environ["DARKMUX_HOME"]
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        body = json.dumps({"object": "list", "data": [{"id": name}]}).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        if os.path.exists(home + "/first-piece"):
            self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.end_headers()
            self.wfile.write(b'data: {"choices":[{"delta":{"content":"Hel"}}]}\n\n'); self.wfile.flush()
        open(home + "/asked", "w").close()
        time.sleep(20)
    def log_message(self, *args): pass
class S(HTTPServer):
    def server_bind(self):
        import socketserver
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "localhost", self.server_address[1]
S(("127.0.0.1", port), H).serve_forever()
"#;

fn hanging_engine() -> PathBuf {
    use crate::engine_dispatch::tests::stable_script;
    let server = stable_script("hanging_server.py", HANGING_SERVER);
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'tensorfold-native 1.2.4' ;;\n  \
         info) printf 'weights: 0.01 GiB (1024 bytes)\\nmemory floor: 0.01 GiB (weights plus a margin)\\n' ;;\n  \
         serve) shift; exec python3 -u {} serve \"$@\" ;;\nesac\n",
        server.display()
    );
    stable_script("tensorfold-native-hanging", &script)
}

struct Unmanaged {
    result: Result<DispatchResult>,
    records: Vec<serde_json::Value>,
    /// What the call charged its endpoint's budget.
    charged: Option<u64>,
}

/// One dispatch through `dispatch_unmanaged` to `endpoint`.
fn unmanaged(endpoint: serde_json::Value, wanted: &Held, flows: &std::path::Path) -> Unmanaged {
    let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
        "profiles": {"p": {"models": [{"id": "TensorFold/m", "n_ctx": 8192, "endpoint": "e"}]}},
        "endpoints": {"e": endpoint}
    }))
    .unwrap();
    reg.materialize_endpoints();
    let target = crate::target::target_for("p".into(), Default::default(), reg.profiles["p"].models[0].clone()).unwrap();
    let mut opts = dispatch_preflight_probe_opts();
    opts.session = crate::test_session("canceled-unmanaged");
    opts.timeout_seconds = 15;
    let budget = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
    let result = crate::budget::with_test_env(budget.clone(), || {
        crate::engine_dispatch::with_test_machine(std::rc::Rc::new(crate::engine_dispatch::tests::RealLeases), || {
            for_caller(wanted, || dispatch_unmanaged(&opts, &ExecutionId::mint(), "s", &Default::default(), &target, true))
        })
    });
    let charged = budget.record(darkmux_flow::FlowAction::BudgetWarn).and_then(|r| r.payload_json()["spent"].as_u64());
    Unmanaged { result, records: drain_flow_records_for_session(flows, &opts.session), charged }
}

fn ends(records: &[serde_json::Value]) -> Vec<(&str, Option<&str>)> {
    let ends = records.iter().filter(|r| matches!(r["action"].as_str(), Some("dispatch.error" | "dispatch.complete")));
    ends.map(|r| (r["action"].as_str().unwrap(), r["payload"]["stop_reason"].as_str())).collect()
}

/// An answer from darkmux's own engine server or a hosted endpoint streams. Why: #2925.
#[test]
#[serial]
fn a_canceled_streamed_answer_ends_its_call_is_charged_and_releases_its_server() {
    for (at, first_piece) in [("before the first byte", false), ("mid-stream", true)] {
        let home = TempDir::new().unwrap();
        let path = |name: &str| home.path().join(name);
        if first_piece {
            std::fs::write(path("first-piece"), "").unwrap();
        }
        let bin = hanging_engine();
        let _env = Env::set(&[
            ("DARKMUX_HOME", home.path().to_str()),
            ("DARKMUX_FLOWS_DIR", path("flows").to_str()),
            ("DARKMUX_REDIS_URL", None),
            ("DARKMUX_TENSORFOLD_BIN", bin.to_str()),
        ]);
        let wanted = held();
        let cancel = wanted.clone();
        let asked = path("asked");
        let watch = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(20);
            while !asked.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(500));
            let leased = live_leased_models(0);
            cancel.lock().unwrap().take();
            (leased, Instant::now())
        });
        let port = darkmux_types::test_ports::fixture_port();
        let endpoint = serde_json::json!({"managed": "tensorfold", "port": port, "limits": {"tokens_per_dispatch": 1}});
        let call = unmanaged(endpoint, &wanted, &path("flows"));
        let returned = Instant::now();
        let left = LeaseGuard::acquire().all_live_leased_models();
        let (leased, canceled_at) = watch.join().unwrap();
        for rec in darkmux_types::engine_record::list_in(&path("run").join("engines")).0 {
            let _ = darkmux_types::child_registry::kill_pid(rec.pid, darkmux_types::child_registry::SIGKILL);
        }

        let error = format!("{:#}", call.result.expect_err(at));
        assert!(error.contains("its caller canceled it"), "{at}: {error}");
        assert_eq!(leased, ["darkmux:TensorFold/m"], "{at}: the server is leased while it answers");
        let took = returned.saturating_duration_since(canceled_at);
        assert!(took < Duration::from_secs(5), "{at}: ended with the cancel, not the timeout: {took:?}");
        assert!(left.is_empty(), "{at}: {left:?}");
        assert_eq!(ends(&call.records), [("dispatch.error", Some("interrupted"))], "{at}: {:?}", call.records);
        assert!(call.charged.is_some_and(|n| n > 1), "{at}: the server had the request: {:?}", call.charged);
    }
}

/// Canceled in the wait after a 429: the refused request is free, and the next one is never sent.
#[test]
#[serial]
fn a_call_canceled_before_its_request_goes_out_is_not_charged() {
    let home = TempDir::new().unwrap();
    let flows = home.path().join("flows");
    let _env =
        Env::set(&[("DARKMUX_HOME", home.path().to_str()), ("DARKMUX_FLOWS_DIR", flows.to_str()), ("DARKMUX_REDIS_URL", None)]);
    let url = crate::budget::tests::status_http_mock("429 Too Many Requests", "{}");
    let wanted = held();
    let cancel = wanted.clone();
    let canceler = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        cancel.lock().unwrap().take();
    });
    let call = unmanaged(serde_json::json!({"url": url, "limits": {"tokens_per_dispatch": 1}}), &wanted, &flows);
    canceler.join().unwrap();
    let error = format!("{:#}", call.result.expect_err("canceled"));
    assert!(error.contains("was not sent"), "{error}");
    assert_eq!(ends(&call.records), [("dispatch.error", Some("interrupted"))], "{:?}", call.records);
    assert_eq!(call.charged, None);
}

/// curl's own exit says whether the request went out; one darkmux killed may have sent it.
#[test]
fn a_canceled_call_that_never_connected_is_not_charged() {
    use std::os::unix::process::ExitStatusExt;
    let ended = |raw: i32| {
        let wanted = crate::step_stop::Wanted::default();
        let status = std::process::ExitStatus::from_raw(raw);
        let out = std::process::Output { status, stdout: vec![], stderr: vec![] };
        let call = wanted.call(move || failed_curl_exit("http://h.example/v1", &out, None, false));
        drop(wanted);
        match call() {
            Some(HostedCallError::Other(e)) => (e.to_string().contains("its caller canceled it"), call_may_have_spent(&e)),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(ended(9), (true, true), "killed");
    assert_eq!(ended(7 << 8), (true, false), "a refused connection");
    assert_eq!(ended(56 << 8), (true, true), "cut off while receiving");
}
