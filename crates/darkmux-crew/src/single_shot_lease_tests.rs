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
}

const ANSWERED: Setup = Setup { reply: Some((200, OK)), overridden: false, ps: &[8192], unwritable: false, timeout_seconds: 15 };

/// `ps` lists what the script says, `load` and `unload` succeed; every call is logged to `lms.log`.
fn fake_lms(home: &std::path::Path, ps: &[u32]) -> String {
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
         load|unload) echo \"$1\" >> lms.log ;;\n\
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
    let lms = fake_lms(home.path(), setup.ps);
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

/// Canceled `after` the request arrived; the call is timed from the cancel to its return.
fn canceled(reply: Option<(u16, &'static str)>, after: Duration) -> (Call<()>, Duration) {
    let wanted = Arc::new(Mutex::new(Some(crate::step_stop::Wanted::default())));
    let (canceled_at, at) = std::sync::mpsc::channel();
    let cancel = wanted.clone();
    let call = call_through(
        move |opts| {
            let call = wanted.lock().unwrap().as_ref().unwrap().call(move || dispatch_local_single_shot(opts));
            call()
        },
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
