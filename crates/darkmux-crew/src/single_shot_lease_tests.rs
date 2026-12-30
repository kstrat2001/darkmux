//! A local single-shot call (radio's answer) leases its model while it runs. A fake `lms` and a loopback server only.
//! Why: #1487, #2663.

use super::hosted_key_tests::{answer, read_request};
use super::*;
use darkmux_gestalt::mock::{HostOp, MockHost};
use darkmux_gestalt::Placement;
use darkmux_types::residency_lease::{live_leased_models, LeaseGuard};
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
}

/// One answer from `darkmux:m`, already resident; `reply` `None` never answers. `overridden` names the server as
/// `model_base_url_override` instead of LM Studio's address.
fn call_while<T: Send + 'static>(
    reply: Option<(u16, &'static str)>,
    overridden: bool,
    during: impl FnOnce() -> T + Send + 'static,
) -> Call<T> {
    let home = TempDir::new().unwrap();
    let at = |name: &str| home.path().join(name).to_str().unwrap().to_string();
    let lms = at("lms");
    std::fs::write(
        &lms,
        "#!/bin/sh\n[ \"$1\" = ps ] || exit 1\n\
         echo '[{\"identifier\":\"darkmux:m\",\"modelKey\":\"m\",\"status\":\"idle\",\"contextLength\":8192}]'\n",
    )
    .unwrap();
    std::fs::set_permissions(&lms, std::fs::Permissions::from_mode(0o755)).unwrap();
    let profiles = at("profiles.json");
    // Already namespaced, so the id alone never tells an overridden server's model from darkmux's own.
    std::fs::write(&profiles, r#"{"profiles":{"p":{"models":[{"id":"darkmux:m","n_ctx":8192}]}},"default_profile":"p"}"#).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (returned, call_returned) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream);
        let seen = during();
        match reply {
            Some((status, body)) => stream.write_all(answer(status, body).as_bytes()).unwrap(),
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
    ]);
    let mut opts = dispatch_preflight_probe_opts();
    opts.role_id = "pr-reviewer".to_string(); // built-in, tool-less
    opts.timeout_seconds = if reply.is_some() { 30 } else { 1 };
    opts.config_path = Some(profiles);
    opts.model_base_url_override = overridden.then(|| format!("{url}/v1"));
    let result = dispatch_local_single_shot(opts);
    let left = LeaseGuard::acquire().all_live_leased_models();
    let _ = returned.send(());
    Call { result, seen: server.join().unwrap(), left }
}

/// As another process reads this one's lease.
fn leased_now() -> Vec<String> {
    live_leased_models(0)
}

#[test]
#[serial]
fn a_local_answer_leases_its_model_and_releases_it_on_every_exit() {
    for (exit, reply, ok) in
        [("answered", Some((200, OK)), true), ("refused", Some((500, "{}")), false), ("timed out", None, false)]
    {
        let call = call_while(reply, false, leased_now);
        assert_eq!(call.result.is_ok(), ok, "{exit}: {:?}", call.result.err());
        assert_eq!(call.seen, ["darkmux:m"], "{exit}: leased while the model answers");
        assert!(call.left.is_empty(), "{exit}: released after: {:?}", call.left);
    }
}

#[test]
#[serial]
fn an_answer_from_a_server_darkmux_did_not_load_leases_nothing() {
    let call = call_while(Some((200, OK)), true, leased_now);
    call.result.expect("the mock answers");
    assert!(call.seen.is_empty(), "{:?}", call.seen);
}

/// The Exclusive pass of a dispatch that starts while the answer is being written: it returns, and unloads nothing in use.
#[test]
#[serial]
fn a_dispatch_starting_mid_answer_neither_waits_nor_unloads_the_answering_model() {
    for wanted in ["m", "other"] {
        let call = call_while(Some((200, OK)), false, move || {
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
