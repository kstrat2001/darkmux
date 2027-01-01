//! Runs a dispatch here, or submits a `profile@machine` one to the owning machine's fleet listener: #2916.

use crate::WorkJob;
use darkmux_types::session_id::SessionId;
use anyhow::{anyhow, Result};
use std::time::{SystemTime, UNIX_EPOCH};

#[allow(clippy::too_many_arguments)]
pub fn build_work_job(
    target_machine: String,
    role_id: String,
    message: String,
    session_id: SessionId,
    profile: Option<String>,
    workdir: Option<String>,
    image: Option<String>,
    timeout_seconds: u32,
    published_by_machine: Option<String>,
) -> WorkJob {
    let published_at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_else(|_| {
            // A pre-epoch clock stamps 0: say so rather than silently mislabel the job. Why: #906.
            eprintln!("darkmux: system clock is before the Unix epoch — stamping published_at_unix_ms=0");
            0
        });
    WorkJob {
        target_machine,
        target_machine_uid: None,
        role_id,
        message,
        session_id,
        profile,
        workdir,
        image,
        timeout_seconds,
        published_at_unix_ms,
        published_by_machine,
        single_shot: None,
        boundary: None,
        mode: crate::SubmissionMode::Run,
    }
}


use crate::job::{Boundary, SingleShotJob};
use darkmux_crew::dispatch::{self, DispatchOpts, DispatchResult, RoutingDecision};

/// The raw primitive, for `phase_review`'s QA gate: its wave has already settled residency, so it must not
/// reconcile again.
pub fn dispatch_routed(opts: DispatchOpts) -> Result<DispatchResult> {
    dispatch_routed_via(opts, dispatch::dispatch)
}

/// The one reading of a `profile@machine` address; a plain profile name is left alone. Why: #2916.
pub fn apply_profile_address(opts: &mut DispatchOpts) -> Result<()> {
    let Some(raw) = opts.profile_name.as_deref() else { return Ok(()) };
    if !darkmux_types::profile_address::ProfileAddress::is_address(raw) {
        return Ok(());
    }
    let address = darkmux_types::profile_address::ProfileAddress::parse(raw)
        .map_err(|e| anyhow!("darkmux dispatch: {e}"))?;
    let Some(machine) = address.machine.clone() else {
        return Err(anyhow!("darkmux dispatch: profile address `{raw}` names no machine"));
    };
    if let Some(existing) = opts.machine.as_deref() {
        if !crate::job::same_machine(existing, &machine) {
            return Err(anyhow!(
                "darkmux dispatch: profile address `{raw}` names {machine}, but this dispatch was \
                 already addressed to {existing}; a dispatch runs on one machine"
            ));
        }
    }
    opts.profile_name = Some(address.profile);
    opts.machine = Some(machine);
    Ok(())
}

fn address_label(opts: &DispatchOpts, target: &str) -> String {
    match opts.profile_name.as_deref() {
        Some(p) => format!("{p}@{target}"),
        None => format!("@{target}"),
    }
}

/// `local_dispatch` is the caller's own primitive for a dispatch that stays here. Why: #1509.
pub fn dispatch_routed_via(
    opts: DispatchOpts,
    local_dispatch: impl FnOnce(DispatchOpts) -> Result<DispatchResult>,
) -> Result<DispatchResult> {
    dispatch_routed_single_shot(opts, None, None, local_dispatch)
}

/// For the radio answering seat: `single_shot` matters only to a peer, `boundary` is enforced wherever the
/// dispatch runs. Why: #3005, #3009.
pub fn dispatch_routed_single_shot(
    mut opts: DispatchOpts,
    single_shot: Option<SingleShotJob>,
    boundary: Option<Boundary>,
    local_dispatch: impl FnOnce(DispatchOpts) -> Result<DispatchResult>,
) -> Result<DispatchResult> {
    apply_profile_address(&mut opts)?;
    if let Some(target) = opts.machine.clone() {
        let local = darkmux_flow::resolve_machine_id();
        match dispatch::routing_decision(Some(target.as_str()), local.as_deref()) {
            RoutingDecision::Local {
                matches_was_explicit: true,
            } => {
                eprintln!(
                    "darkmux dispatch: `{}` names this machine; running it here.",
                    address_label(&opts, &target)
                );
                // The address is spent: the bare profile name resolves against this machine's own registry.
                opts.machine = None;
                enforce_local_boundary(&opts, boundary)?;
            }
            RoutingDecision::Remote {
                target,
                local_unknown: true,
            } => {
                // A submitted job cannot carry a local checkpoint, so it would start fresh and report success. Refused
                // before the route record is emitted or anything is sent. Why: #2584.
                if opts.resume_from.is_some() {
                    return Err(anyhow!(
                        "darkmux dispatch: --resume-from is not supported with \
                         `{}` (role `{}`): a submitted dispatch runs on the \
                         OTHER machine, which has no access to this machine's checkpoint: it \
                         would start fresh and report success regardless. darkmux never silently \
                         starts a dispatch fresh under a name that looked like a resume: resume \
                         on THIS machine (name a profile here, without `@{target}`) or start \
                         this role fresh there on purpose (drop --resume-from).",
                        address_label(&opts, &target),
                        opts.role_id
                    ));
                }
                // The receiver identifies the caller by the network, not by this name, so the job still goes out.
                eprintln!(
                    "{}",
                    darkmux_types::style::warn(&format!(
                        "darkmux dispatch: WARNING: this machine's machine_id is unresolvable. \
                         `{}` is submitted to {target} regardless. \
                         Set DARKMUX_MACHINE_ID (or `darkmux config set machine_id`) so the \
                         local-vs-remote decision is deterministic.",
                        address_label(&opts, &target)
                    ))
                );
                // Records the operator's pinned routing decision: #290.
                dispatch::emit_route_record(&opts, Some(&target));
                return dispatch_via_submission(opts, &target, single_shot, boundary);
            }
            RoutingDecision::Remote {
                target,
                local_unknown: false,
            } => {
                // As in the arm above. Why: #2584.
                if opts.resume_from.is_some() {
                    return Err(anyhow!(
                        "darkmux dispatch: --resume-from is not supported with \
                         `{}` (role `{}`): a submitted dispatch runs on the \
                         OTHER machine, which has no access to this machine's checkpoint: it \
                         would start fresh and report success regardless. darkmux never silently \
                         starts a dispatch fresh under a name that looked like a resume: resume \
                         on THIS machine (name a profile here, without `@{target}`) or start \
                         this role fresh there on purpose (drop --resume-from).",
                        address_label(&opts, &target),
                        opts.role_id
                    ));
                }
                dispatch::emit_route_record(&opts, Some(&target));
                return dispatch_via_submission(opts, &target, single_shot, boundary);
            }
            RoutingDecision::Local {
                matches_was_explicit: false,
            } => {
                // Unreachable: `opts.machine` is set here.
            }
        }
    }

    enforce_local_boundary(&opts, boundary)?;
    local_dispatch(opts)
}

/// A seat here gets the check a receiver makes, and the same typed refusal. The default engine on loopback
/// counts as this machine. Why: #316, #3016.
fn enforce_local_boundary(opts: &DispatchOpts, boundary: Option<Boundary>) -> Result<()> {
    let refusal = match boundary {
        None => return Ok(()),
        Some(Boundary::ManagedOnly) => {
            if !dispatch::dispatch_leaves_this_machine(&opts.role_id, opts.profile_name.as_deref(), None) {
                return Ok(());
            }
            crate::Refusal::BoundaryUnmanaged { profile: opts.profile_name.clone().unwrap_or_else(|| "(default)".into()) }
        }
        Some(Boundary::Unknown) => crate::Refusal::BoundaryUnknown,
    };
    Err(anyhow::Error::new(crate::SubmitRefused { code: refusal.code(), reason: refusal.reason("this machine") }))
}

/// What does not cross: `--timeout`, `--max-completion-tokens` (outside `single_shot`), compaction flags
/// and `--json`. A refusal is an `Err` carrying the receiver's own reason.
fn dispatch_via_submission(
    opts: DispatchOpts,
    target: &str,
    single_shot: Option<SingleShotJob>,
    boundary: Option<Boundary>,
) -> Result<DispatchResult> {
    let session_id = opts.session.clone();
    let mut job = build_work_job(
        target.to_string(),
        opts.role_id.clone(),
        opts.message.clone(),
        session_id.clone(),
        opts.profile_name.clone(),
        opts.workdir.as_ref().map(|p| p.display().to_string()),
        opts.image.clone(),
        opts.timeout_seconds,
        darkmux_flow::resolve_machine_id(),
    );
    job.single_shot = single_shot;
    job.boundary = boundary;
    eprintln!(
        "darkmux dispatch: submitting to {target} (run={}{})…",
        session_id.wire(),
        if opts.wait { ", waiting for the result" } else { "" }
    );
    let reply = crate::submission::submit_work(job, opts.wait)?;
    Ok(reply_to_dispatch_result(reply, &session_id, target))
}

pub(crate) fn reply_to_dispatch_result(
    reply: crate::SubmissionReply,
    session_id: &SessionId,
    target: &str,
) -> DispatchResult {
    use crate::ReplyStatus;
    let session_id = reply.session_id.clone().unwrap_or_else(|| session_id.clone());
    let run = session_id.wire();
    let follow = format!("Follow it in the viewer, or on {target} with `darkmux run list --kind dispatch`.");
    let stdout = match reply.status {
        // The receiver's own words, control characters removed.
        ReplyStatus::Queued => format!(
            "queued on {target}; not waiting (run={run}): {}. {follow}\n",
            crate::sanitize_remote_text(reply.reason.as_deref().unwrap_or("its seat is busy"))
        ),
        ReplyStatus::Accepted => format!("submitted to {target}; not waiting (run={run}). {follow}\n"),
        // Never read as success, whatever exit code the reply carried.
        ReplyStatus::Unknown => {
            return DispatchResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!(
                    "{target} answered with a status this darkmux does not recognize (is it on a newer darkmux?)\n"
                ),
                session_id,
                runtimes: Default::default(),
                execution: None,
                out_dir: None,
                trajectory: None,
                recorded: None,
            }
        }
        // Remote output never reaches the terminal raw: #2916.
        ReplyStatus::Completed | ReplyStatus::Error | ReplyStatus::Refused | ReplyStatus::Checked => {
            return DispatchResult {
                exit_code: reply.exit_code.unwrap_or(1),
                stdout: crate::sanitize_remote_text(&reply.stdout.unwrap_or_default()),
                stderr: crate::sanitize_remote_text(&reply.stderr.unwrap_or_default()),
                session_id,
                runtimes: Default::default(),
                execution: None,
                out_dir: None,
                trajectory: None,
                recorded: None,
            }
        }
    };
    // The run's bookkeeping lands on the receiving machine.
    DispatchResult { exit_code: 0, stdout, stderr: String::new(), session_id, runtimes: Default::default(), execution: None, out_dir: None, trajectory: None, recorded: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::time::Duration;

    /// All distinct, so a field swap fails.
    fn sample_job() -> WorkJob {
        build_work_job(
            "studio".to_string(),              // target_machine
            "coder".to_string(),               // role_id
            "do the thing".to_string(),        // message
            crate::test_session("sess-42"),    // session_id
            Some("coder-studio".to_string()),  // profile
            Some("/work/repo".to_string()),    // workdir
            Some("rust:slim".to_string()),     // image
            900,                               // timeout_seconds
            Some("laptop".to_string()),        // published_by_machine
        )
    }

    #[test]
    fn build_work_job_passes_fields_through_without_swap() {
        let j = sample_job();
        assert_eq!(j.target_machine, "studio");
        assert_eq!(j.role_id, "coder");
        assert_eq!(j.message, "do the thing");
        assert_eq!(j.session_id, crate::test_session("sess-42"));
        assert_eq!(j.profile.as_deref(), Some("coder-studio"));
        assert_eq!(j.workdir.as_deref(), Some("/work/repo"));
        assert_eq!(j.image.as_deref(), Some("rust:slim"));
        assert_eq!(j.timeout_seconds, 900);
        assert_eq!(j.published_by_machine.as_deref(), Some("laptop"));
        assert!(j.published_at_unix_ms > 0);
        j.validate().expect("a built job is valid");
    }

    #[test]
    fn a_completed_reply_carries_the_remote_exit_code_and_output() {
        let reply = crate::SubmissionReply {
            session_id: Some(crate::test_session("s-remote")),
            exit_code: Some(42),
            stdout: Some("out\x1b[2J".into()),
            stderr: Some("err".into()),
            ..crate::SubmissionReply::of(crate::ReplyStatus::Completed)
        };
        let local = crate::test_session("s-local");
        let r = reply_to_dispatch_result(reply, &local, "studio");
        assert_eq!((r.exit_code, r.stdout.as_str(), r.stderr.as_str()), (42, "out[2J", "err"), "the ESC byte is stripped");
        assert_eq!(r.session_id, crate::test_session("s-remote"));
        let accepted = crate::SubmissionReply::of(crate::ReplyStatus::Accepted);
        let r = reply_to_dispatch_result(accepted, &local, "studio");
        assert_eq!(r.exit_code, 0);
        assert!(r.stdout.contains(&format!("submitted to studio; not waiting (run={})", local.wire())), "{}", r.stdout);
        assert!(r.stdout.contains("darkmux run list --kind dispatch"), "it names the command that lists the run: {}", r.stdout);
        assert!(!r.stdout.contains("session"), "a routed job shows the run, never the session: {}", r.stdout);
        let queued = crate::SubmissionReply::of(crate::ReplyStatus::Queued);
        let r = reply_to_dispatch_result(queued, &local, "studio");
        assert!(r.stdout.contains(&format!("queued on studio; not waiting (run={})", local.wire())), "{}", r.stdout);
        assert!(!r.stdout.contains("session"), "{}", r.stdout);
    }

    #[test]
    fn an_unrecognized_reply_status_is_never_read_as_success() {
        let reply: crate::SubmissionReply =
            serde_json::from_str(r#"{"status": "paused", "exit_code": 0, "stdout": "done"}"#).unwrap();
        assert_eq!(reply.status, crate::ReplyStatus::Unknown);
        let r = reply_to_dispatch_result(reply, &crate::test_session("s-local"), "studio");
        assert_eq!(r.exit_code, 1);
        assert!(r.stderr.contains("does not recognize"), "{}", r.stderr);
        assert!(r.stdout.is_empty(), "the unknown reply's output is not passed through: {}", r.stdout);
    }


    fn local_opts(role_id: &str) -> DispatchOpts {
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
            timeout_override_seconds: None, // (#2480)
            role_id: role_id.to_string(),
            message: "hi".to_string(),
            session: crate::test_session("n"),
            timeout_seconds: 60,
            skip_preflight: false,
            json: true,
            workdir: None,
            phase_id: None,
            machine: None,
            wait: true,
            compaction: darkmux_crew::dispatch::CompactionDispatchArgs::default(),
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

    #[test]
    fn dispatch_routed_via_runs_the_injected_local_dispatch_on_the_local_fallthrough() {
        let called = std::cell::RefCell::new(false);
        let result = dispatch_routed_via(local_opts("coder"), |opts| {
            *called.borrow_mut() = true;
            assert_eq!(opts.role_id, "coder", "the SAME opts must reach the injected closure");
            Ok(DispatchResult {
                exit_code: 0,
                stdout: "injected stdout".to_string(),
                stderr: String::new(),
                session_id: crate::test_session("sess-injected"),
                runtimes: Default::default(),
                execution: None,
                out_dir: None,
                trajectory: None,
                recorded: None,
            })
        })
        .unwrap();

        assert!(*called.borrow(), "the local fall-through must call the injected closure");
        assert_eq!(result.stdout, "injected stdout");
        assert_eq!(result.session_id, crate::test_session("sess-injected"));
    }

    #[test]
    fn dispatch_routed_via_propagates_the_injected_closures_error() {
        let err = dispatch_routed_via(local_opts("coder"), |_opts| {
            Err(anyhow!("injected failure"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("injected failure"), "{err}");
    }

    // A real listener stands in for the peer: a refused resume must never dial it, and the control test below
    // proves the same setup does dial without one. Why: #2584.

    /// Closes each connection at once, so a sender that dials it fails fast.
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

    /// Restores the environment on drop.
    struct PeerEnv {
        _roster_dir: tempfile::TempDir,
        flows_dir: tempfile::TempDir,
        prev: Vec<(&'static str, Option<String>)>,
    }

    impl PeerEnv {
        fn new(port: u16) -> Self {
            let keys = [
                "DARKMUX_MACHINE_ID",
                "DARKMUX_FLEET_FILE",
                "DARKMUX_FLEET_LISTENER_PORT",
                "DARKMUX_SERVE_TOKEN",
                "DARKMUX_FLOWS_DIR",
            ];
            let prev = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
            let roster_dir = tempfile::TempDir::new().unwrap();
            let roster = roster_dir.path().join("fleet.json");
            std::fs::write(
                &roster,
                r#"{"version":"2","machines":{"peer-b":{"id":"peer-b","address":"127.0.0.1","added_unix_ms":1}}}"#,
            )
            .unwrap();
            let flows_dir = tempfile::TempDir::new().unwrap();
            unsafe {
                // Differs from the target. An unresolvable id needs its own process: `tests/resume_from_local_unknown_arm.rs`.
                std::env::set_var("DARKMUX_MACHINE_ID", "local-a");
                std::env::set_var("DARKMUX_FLEET_FILE", &roster);
                std::env::set_var("DARKMUX_FLEET_LISTENER_PORT", port.to_string());
                std::env::set_var("DARKMUX_SERVE_TOKEN", "test-fleet-token");
                // Re-resolved on every write, so an empty directory afterward proves no record was emitted.
                std::env::set_var("DARKMUX_FLOWS_DIR", flows_dir.path());
            }
            Self { _roster_dir: roster_dir, flows_dir, prev }
        }
    }

    impl Drop for PeerEnv {
        fn drop(&mut self) {
            unsafe {
                for (k, v) in &self.prev {
                    match v {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    #[test]
    #[serial]
    fn dispatch_routed_via_refuses_resume_from_before_anything_is_sent() {
        let (port, rx) = spawn_connection_counting_peer();
        let env = PeerEnv::new(port);

        let mut opts = local_opts("pr-reviewer");
        opts.profile_name = Some("host@peer-b".to_string());
        opts.resume_from = Some(std::path::PathBuf::from("/tmp/darkmux-2584-checkpoint"));

        let err = dispatch_routed_via(opts, |_opts| {
            panic!("local_dispatch must never be invoked for a host@peer-b dispatch");
        })
        .expect_err("--resume-from with a remote profile address must refuse, not submit");
        let msg = format!("{err:#}");

        assert!(msg.contains("`host@peer-b`"), "must name the address it was sent to: {msg}");
        assert!(
            msg.contains(
                "darkmux never silently \
                 starts a dispatch fresh under a name that looked like a resume"
            ),
            "must carry the same promise the other two guards state: {msg}"
        );
        match rx.recv_timeout(Duration::from_millis(300)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Ok(()) => panic!("dispatch_via_submission must never run for a refused resume, but the peer was dialed"),
            Err(e) => panic!("unexpected mock channel state: {e:?}"),
        }
        let files: Vec<_> = std::fs::read_dir(env.flows_dir.path())
            .map(|rd| rd.filter_map(|e| e.ok()).collect())
            .unwrap_or_default();
        assert!(files.is_empty(), "no flow record may be written before the refusal: {files:?}");
    }

    /// Why: #2916.
    #[test]
    #[serial]
    fn a_malformed_echoed_session_id_is_not_used() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                // Read the whole request before answering, or the client may still be writing.
                let mut got = Vec::new();
                let mut b = [0u8; 65536];
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                loop {
                    let n = s.read(&mut b).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&b[..n]);
                    let text = String::from_utf8_lossy(&got).to_string();
                    if let Some(h) = text.find("\r\n\r\n") {
                        let len = text[..h]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        if got.len() >= h + 4 + len {
                            break;
                        }
                    }
                }
                let body = r#"{"status":"completed","session_id":"x\u001b]0;pwned\u0007","exit_code":0,"stdout":"ok"}"#;
                let _ = s.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                        .as_bytes(),
                );
            }
        });
        let _env = PeerEnv::new(port);
        crate::submission::test_sender_provider::set(Box::new(crate::identity::StaticIdentityProvider {
            local: crate::identity::test_node("nLOCAL", "local-a", "100.64.0.1"),
            peers: vec![crate::identity::test_node("nPEERB", "peer-b", "127.0.0.1")],
            down: None,
        }));
        let mut opts = local_opts("pr-reviewer");
        opts.machine = Some("peer-b".to_string());
        let r = dispatch_routed_via(opts, |_| panic!("never local")).unwrap();
        assert_eq!(r.session_id, local_opts("pr-reviewer").session, "{:?}", r.session_id);
    }

    fn spawn_scripted_peer(reply: &'static str) -> (u16, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut got = Vec::new();
                let mut b = [0u8; 65536];
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let body = loop {
                    let n = s.read(&mut b).unwrap_or(0);
                    if n == 0 {
                        break String::new();
                    }
                    got.extend_from_slice(&b[..n]);
                    let text = String::from_utf8_lossy(&got).to_string();
                    if let Some(h) = text.find("\r\n\r\n") {
                        let len = text[..h]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        if got.len() >= h + 4 + len {
                            break text[h + 4..].to_string();
                        }
                    }
                };
                let _ = tx.send(body);
                let _ = s.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len())
                        .as_bytes(),
                );
            }
        });
        (port, rx)
    }

    fn peer_b_is_verified() {
        crate::submission::test_sender_provider::set(Box::new(crate::identity::StaticIdentityProvider {
            local: crate::identity::test_node("nLOCAL", "local-a", "100.64.0.1"),
            peers: vec![crate::identity::test_node("nPEERB", "peer-b", "127.0.0.1")],
            down: None,
        }));
    }

    /// Why: #2916.
    #[test]
    #[serial]
    fn an_address_is_submitted_to_its_machine_with_the_bare_profile() {
        let (port, rx) = spawn_scripted_peer("{\"status\":\"completed\",\"exit_code\":0,\"stdout\":\"done\"}\n");
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let mut opts = local_opts("radio-host");
        opts.profile_name = Some("host@Peer-B".to_string());
        let r = dispatch_routed_via(opts, |_| panic!("an address naming another machine never runs here")).unwrap();
        assert_eq!((r.exit_code, r.stdout.as_str()), (0, "done"));
        let sent: serde_json::Value = serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert_eq!(sent["job"]["profile"], "host", "the owner's own profile name crosses: {sent}");
        assert_eq!(sent["job"]["target_machine"], "Peer-B");
        assert_eq!(sent["schema"], "8.0", "a job with no target uid is written at the lowest version");
    }

    /// Why: #3028.
    #[test]
    #[serial]
    fn both_the_old_and_the_new_name_reach_the_renamed_peer_carrying_its_uid() {
        for address in ["host@peer-b", "host@Studio-Now"] {
            let (port, rx) = spawn_scripted_peer("{\"status\":\"completed\",\"exit_code\":0,\"stdout\":\"done\"}\n");
            let _env = PeerEnv::new(port);
            peer_b_is_verified();
            std::fs::write(
                std::env::var("DARKMUX_FLEET_FILE").unwrap(),
                r#"{"version":"2","machines":{"peer-b":{"id":"peer-b","address":"127.0.0.1","added_unix_ms":1,
                    "machine_uid":"UID-PEER-B","current_name":"studio-now"}}}"#,
            )
            .unwrap();
            let mut opts = local_opts("radio-host");
            opts.profile_name = Some(address.to_string());
            let r = dispatch_routed_via(opts, |_| panic!("never local")).unwrap();
            assert_eq!(r.exit_code, 0, "{address}");
            let sent: serde_json::Value = serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
            assert_eq!(sent["job"]["target_machine_uid"], "UID-PEER-B", "{address}: {sent}");
        }
    }

    /// Why: #3028.
    #[test]
    #[serial]
    fn an_entry_with_no_learned_uid_sends_no_uid() {
        let (port, rx) = spawn_scripted_peer("{\"status\":\"completed\",\"exit_code\":0,\"stdout\":\"done\"}\n");
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let mut opts = local_opts("radio-host");
        opts.profile_name = Some("host@peer-b".to_string());
        dispatch_routed_via(opts, |_| panic!("never local")).unwrap();
        let sent: serde_json::Value = serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(sent["job"].get("target_machine_uid").is_none(), "{sent}");
    }

    /// Why: #3005.
    #[test]
    #[serial]
    fn a_single_shot_dispatch_submits_its_mode_to_the_peer() {
        let single_shot = crate::SingleShotJob {
            humor: 61,
            surface: darkmux_flow::payload::RadioSurface::Cli,
            max_completion_tokens: 9_000,
        };
        for (mode, expected) in [
            (Some(single_shot), serde_json::json!({"humor": 61, "surface": "cli", "max_completion_tokens": 9000})),
            (None, serde_json::Value::Null),
        ] {
            let (port, rx) = spawn_scripted_peer("{\"status\":\"completed\",\"exit_code\":0,\"stdout\":\"done\"}\n");
            let _env = PeerEnv::new(port);
            peer_b_is_verified();
            let mut opts = local_opts("radio-host");
            opts.profile_name = Some("host@Peer-B".to_string());
            dispatch_routed_single_shot(opts, mode, None, |_| panic!("never local")).unwrap();
            let sent: serde_json::Value = serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
            assert_eq!(sent["job"]["single_shot"], expected, "{sent}");
        }
    }

    /// One local and one hosted profile; restores the environment on drop.
    struct Registry {
        _dir: tempfile::TempDir,
        prev: Option<String>,
    }

    impl Registry {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let file = dir.path().join("profiles.json");
            std::fs::write(
                &file,
                r#"{"profiles":{"cloud":{"models":[{"id":"hosted-model","n_ctx":32000,"endpoint":"mock"}]},
                                "deep":{"models":[{"id":"local-deep","n_ctx":8000}]}},
                    "endpoints":{"mock":{"url":"http://127.0.0.1:9/v1"}},
                    "default_profile":"deep"}"#,
            )
            .unwrap();
            let prev = std::env::var("DARKMUX_PROFILES").ok();
            unsafe { std::env::set_var("DARKMUX_PROFILES", &file) };
            Self { _dir: dir, prev }
        }
    }

    impl Drop for Registry {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_PROFILES", v),
                    None => std::env::remove_var("DARKMUX_PROFILES"),
                }
            }
        }
    }

    fn local_result() -> Result<DispatchResult> {
        Ok(DispatchResult { exit_code: 0, stdout: "here".into(), stderr: String::new(), session_id: crate::test_session("s"), runtimes: Default::default(), execution: None, out_dir: None, trajectory: None, recorded: None })
    }

    /// Why: #3016.
    #[test]
    #[serial]
    fn an_address_naming_this_machine_enforces_the_boundary_on_the_local_seat() {
        let (port, rx) = spawn_scripted_peer("{\"status\":\"completed\",\"exit_code\":0,\"stdout\":\"done\"}\n");
        let _env = PeerEnv::new(port);
        let _registry = Registry::new();

        let mut opts = local_opts("radio-host");
        opts.profile_name = Some("deep@local-a".to_string());
        let mut seen = None;
        let r = dispatch_routed_single_shot(opts, None, Some(Boundary::ManagedOnly), |o| {
            seen = Some((o.machine.clone(), o.profile_name.clone()));
            local_result()
        });
        assert_eq!(r.unwrap().stdout, "here");
        assert_eq!(seen, Some((None, Some("deep".to_string()))), "the address is spent before the local dispatch");

        for profile in ["cloud@local-a", "cloud"] {
            let mut opts = local_opts("radio-host");
            opts.profile_name = Some(profile.to_string());
            let err = dispatch_routed_single_shot(opts, None, Some(Boundary::ManagedOnly), |_| panic!("a hosted seat never runs under managed_only")).unwrap_err();
            assert_eq!(err.downcast_ref::<crate::SubmitRefused>().map(|r| r.code), Some(crate::RefusalCode::Boundary), "{profile}: {err:#}");
        }

        let mut opts = local_opts("radio-host");
        opts.profile_name = Some("cloud@local-a".to_string());
        assert!(dispatch_routed_single_shot(opts, None, None, |_| local_result()).is_ok(), "no boundary, no check");
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "nothing was submitted to a peer");
    }

    /// Why: #3009.
    #[test]
    #[serial]
    fn a_boundary_crosses_and_a_boundary_refusal_reaches_the_caller_typed() {
        let refused = format!("{}\n", serde_json::to_string(&crate::Refusal::BoundaryUnmanaged { profile: "cloud".into() }.reply("peer-b")).unwrap());
        let (port, rx) = spawn_scripted_peer(Box::leak(refused.into_boxed_str()));
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let mut opts = local_opts("radio-host");
        opts.profile_name = Some("cloud@Peer-B".to_string());
        let err = dispatch_routed_single_shot(opts, None, Some(Boundary::ManagedOnly), |_| panic!("never local")).unwrap_err();
        let sent: serde_json::Value = serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert_eq!(sent["job"]["boundary"], "managed_only", "{sent}");
        assert!(sent["job"].get("mode").is_none(), "a run writes no mode: {sent}");
        assert_eq!(err.downcast_ref::<crate::SubmitRefused>().map(|r| r.code), Some(crate::RefusalCode::Boundary), "{err:#}");
    }

    #[test]
    #[serial]
    fn check_route_submits_a_check_and_reads_the_answer() {
        let checked = "{\"status\":\"checked\",\"profile\":\"deep\",\"check\":{\"endpoint\":\"managed\",\"seat\":\"would_queue\"}}\n";
        let (port, rx) = spawn_scripted_peer(checked);
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let outcome = crate::check_route("deep@Peer-B", "radio-host", Some(Boundary::ManagedOnly));
        assert_eq!(
            outcome,
            crate::CheckOutcome::Routable {
                profile: "deep".into(),
                report: crate::CheckReport { endpoint: crate::EndpointClass::Managed, seat: crate::SeatOutlook::WouldQueue },
            }
        );
        let sent: serde_json::Value = serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert_eq!(sent["job"]["mode"], "check", "{sent}");
        assert_eq!(sent["job"]["message"], "", "a check sends no prompt text: {sent}");
        assert_eq!(
            (sent["job"]["role_id"].as_str(), sent["job"]["profile"].as_str(), sent["job"]["boundary"].as_str()),
            (Some("radio-host"), Some("deep"), Some("managed_only")),
            "{sent}"
        );
        assert_eq!(sent["schema"], "8.0", "a job with no target uid is written at the lowest version");
    }

    /// Why: #3009.
    #[test]
    #[serial]
    fn a_read_only_check_of_an_unpinned_peer_writes_nothing_and_sends_nothing() {
        let checked = "{\"status\":\"checked\",\"profile\":\"deep\",\"check\":{\"endpoint\":\"managed\",\"seat\":\"free\"}}\n";
        let (port, rx) = spawn_scripted_peer(checked);
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let roster = std::env::var("DARKMUX_FLEET_FILE").unwrap();
        let before = std::fs::read(&roster).unwrap();
        let outcome = crate::check_route_read_only("deep@Peer-B", "radio-host", None);
        assert_eq!(outcome, crate::ReadOnlyCheck::NotPinned { machine: "Peer-B".into() });
        assert_eq!(std::fs::read(&roster).unwrap(), before, "the roster must be untouched");
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "nothing may reach an unpinned node");
    }

    #[test]
    #[serial]
    fn a_read_only_check_of_a_pinned_peer_asks_it() {
        let checked = "{\"status\":\"checked\",\"profile\":\"deep\",\"check\":{\"endpoint\":\"managed\",\"seat\":\"free\"}}\n";
        let (port, rx) = spawn_scripted_peer(checked);
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let roster = std::env::var("DARKMUX_FLEET_FILE").unwrap();
        std::fs::write(
            &roster,
            r#"{"version":"2","machines":{"peer-b":{"id":"peer-b","address":"127.0.0.1","added_unix_ms":1,"node_id":"nPEERB"}}}"#,
        )
        .unwrap();
        let before = std::fs::read(&roster).unwrap();
        let outcome = crate::check_route_read_only("deep@Peer-B", "radio-host", None);
        assert!(matches!(outcome, crate::ReadOnlyCheck::Asked(crate::CheckOutcome::Routable { .. })), "{outcome:?}");
        assert_eq!(std::fs::read(&roster).unwrap(), before);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "a pinned peer is asked");
    }

    #[test]
    #[serial]
    fn check_route_without_a_route_is_unanswered() {
        for address in ["deep", "a@b@c"] {
            assert!(
                matches!(crate::check_route(address, "radio-host", None), crate::CheckOutcome::Unanswered { .. }),
                "{address}"
            );
        }
    }

    #[test]
    #[serial]
    fn an_address_naming_this_machine_runs_here_on_the_bare_profile() {
        let (port, rx) = spawn_connection_counting_peer();
        let _env = PeerEnv::new(port);
        let mut opts = local_opts("coder");
        opts.profile_name = Some("host@LOCAL-A".to_string());
        let mut seen = None;
        dispatch_routed_via(opts, |o| {
            seen = Some((o.profile_name.clone(), o.machine.clone()));
            Ok(DispatchResult { exit_code: 0, stdout: String::new(), stderr: String::new(), session_id: crate::test_session("s"), runtimes: Default::default(), execution: None, out_dir: None, trajectory: None, recorded: None })
        })
        .unwrap();
        assert_eq!(seen, Some((Some("host".to_string()), None)));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "nothing may be sent for a local address");
    }

    #[test]
    #[serial]
    fn a_bad_address_is_refused_before_anything_is_sent() {
        let (port, rx) = spawn_connection_counting_peer();
        let env = PeerEnv::new(port);
        for (profile, needle) in [("host@peer.b", "contains '.'"), ("@peer-b", "names no profile")] {
            let mut opts = local_opts("coder");
            opts.profile_name = Some(profile.to_string());
            let err = dispatch_routed_via(opts, |_| panic!("never local")).unwrap_err();
            assert!(format!("{err:#}").contains(needle), "{profile}: {err:#}");
        }
        let mut opts = local_opts("coder");
        opts.profile_name = Some("host@peer-b".to_string());
        opts.machine = Some("peer-c".to_string());
        let err = dispatch_routed_via(opts, |_| panic!("never local")).unwrap_err();
        assert!(format!("{err:#}").contains("already addressed to peer-c"), "{err:#}");
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "nothing may be sent");
        // Refused before the route record, too.
        let files: Vec<_> = std::fs::read_dir(env.flows_dir.path())
            .map(|rd| rd.filter_map(|e| e.ok()).collect())
            .unwrap_or_default();
        assert!(files.is_empty(), "no flow record may be written for a refused address: {files:?}");
    }

    #[test]
    #[serial]
    fn a_refused_connection_says_nothing_was_sent() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let mut opts = local_opts("radio-host");
        opts.profile_name = Some("host@peer-b".to_string());
        let msg = format!("{:#}", dispatch_routed_via(opts, |_| panic!("never local")).unwrap_err());
        assert!(msg.contains("nothing was sent") && !msg.contains("may still be running"), "{msg}");
        assert!(msg.contains("fleet listener") && msg.contains("not accepting connections"), "{msg}");
        assert!(!msg.contains("os error"), "{msg}");
    }

    #[test]
    #[serial]
    fn a_queued_answer_without_wait_is_reported_verbatim() {
        let (port, _rx) = spawn_scripted_peer(
            "{\"status\":\"queued\",\"session_id\":\"m-1.solo.relay.local-a.m-1.adhoc.coder.n\",\"reason\":\"peer-b is busy (x is running on big); the job is queued and runs when its seat frees\"}\n",
        );
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let mut opts = local_opts("radio-host");
        opts.profile_name = Some("host@peer-b".to_string());
        opts.wait = false;
        let r = dispatch_routed_via(opts, |_| panic!("never local")).unwrap();
        assert_eq!(r.exit_code, 0);
        assert!(r.stdout.contains("queued on peer-b") && r.stdout.contains("x is running on big"), "{}", r.stdout);
        assert_eq!(r.session_id, darkmux_types::session_id::SessionId::relay(crate::test_session("n"), "local-a"));
    }

    #[test]
    #[serial]
    fn a_waited_queued_job_returns_its_final_result() {
        let (port, _rx) = spawn_scripted_peer(
            "{\"status\":\"queued\",\"reason\":\"busy\"}\n{\"status\":\"completed\",\"exit_code\":3,\"stdout\":\"late\"}\n",
        );
        let _env = PeerEnv::new(port);
        peer_b_is_verified();
        let mut opts = local_opts("radio-host");
        opts.profile_name = Some("host@peer-b".to_string());
        let r = dispatch_routed_via(opts, |_| panic!("never local")).unwrap();
        assert_eq!((r.exit_code, r.stdout.as_str()), (3, "late"));
    }

    /// The control for the refusal test: without a resume, the same setup does dial the peer.
    #[test]
    #[serial]
    fn without_a_resume_the_same_setup_does_submit_to_the_peer() {
        let (port, rx) = spawn_connection_counting_peer();
        let _env = PeerEnv::new(port);
        // The sender verifies the node at 127.0.0.1 before sending, so name it as `peer-b`'s.
        crate::submission::test_sender_provider::set(Box::new(crate::identity::StaticIdentityProvider {
            local: crate::identity::test_node("nLOCAL", "local-a", "100.64.0.1"),
            peers: vec![crate::identity::test_node("nPEERB", "peer-b", "127.0.0.1")],
            down: None,
        }));
        let mut opts = local_opts("pr-reviewer");
        opts.machine = Some("peer-b".to_string());
        let err = dispatch_routed_via(opts, |_opts| panic!("never local")).unwrap_err();
        rx.recv_timeout(Duration::from_secs(5)).expect("the submission must have dialed the peer");
        let msg = format!("{err:#}");
        assert!(msg.contains("no answer from http://127.0.0.1:"), "{msg}");
        // The request reached the peer, so the sender cannot know whether it runs.
        assert!(msg.contains("may still be running on peer-b") && msg.contains(".relay.local-a."), "{msg}");
    }

    // A cheap proxy for the runtime tests, which are ground truth. It cannot see a function-pointer alias, or a
    // submission that never calls the function it scans for. Why: #2584, #2609.

    /// The index just past a comment, string or char literal that starts at `cs[i]`, else `None`.
    fn skip_non_code_span(cs: &[char], i: usize) -> Option<usize> {
        let c = cs[i];
        let next = cs.get(i + 1).copied();
        match c {
            '/' if next == Some('/') => {
                let mut j = i;
                while j < cs.len() && cs[j] != '\n' {
                    j += 1;
                }
                Some(j)
            }
            '/' if next == Some('*') => {
                let mut j = i + 2;
                while j + 1 < cs.len() && !(cs[j] == '*' && cs[j + 1] == '/') {
                    j += 1;
                }
                Some((j + 2).min(cs.len()))
            }
            'r' if next == Some('"') || next == Some('#') => {
                let mut hashes = 0usize;
                let mut j = i + 1;
                while cs.get(j) == Some(&'#') {
                    hashes += 1;
                    j += 1;
                }
                if cs.get(j) != Some(&'"') {
                    return None;
                }
                j += 1;
                loop {
                    if j >= cs.len() {
                        break;
                    }
                    if cs[j] == '"' && (1..=hashes).all(|k| cs.get(j + k) == Some(&'#')) {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                Some(j)
            }
            '"' => {
                let mut j = i + 1;
                while j < cs.len() && cs[j] != '"' {
                    if cs[j] == '\\' {
                        j += 1;
                    }
                    j += 1;
                }
                Some((j + 1).min(cs.len()))
            }
            '\'' => {
                let is_char_lit = match next {
                    Some('\\') => true,
                    Some(_) => cs.get(i + 2) == Some(&'\''),
                    None => false,
                };
                if is_char_lit {
                    let mut j = i + 1;
                    while j < cs.len() && cs[j] != '\'' {
                        if cs[j] == '\\' {
                            j += 1;
                        }
                        j += 1;
                    }
                    Some((j + 1).min(cs.len()))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// `pub(...) fn` must count: a function this misses drops out of the index silently. Why: #2609.
    fn fn_decl_prefix_len(cs: &[char], i: usize) -> Option<usize> {
        if cs[i..].starts_with(&['f', 'n', ' ']) {
            return Some(i + 3);
        }
        if !cs[i..].starts_with(&['p', 'u', 'b']) {
            return None;
        }
        let mut j = i + 3;
        if cs.get(j) == Some(&'(') {
            // Depth-matched, so any `pub(in path)` form works.
            let mut depth = 1i32;
            let mut k = j + 1;
            while k < cs.len() && depth > 0 {
                match cs[k] {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                k += 1;
            }
            if depth != 0 {
                return None; // unterminated — not genuine code; bail conservatively.
            }
            j = k;
        }
        let space_start = j;
        while cs.get(j) == Some(&' ') {
            j += 1;
        }
        if j == space_start {
            return None;
        }
        if cs[j..].starts_with(&['f', 'n', ' ']) {
            Some(j + 3)
        } else {
            None
        }
    }

    /// As `(name, body_start, body_end)` byte offsets, braces included.
    fn top_level_function_spans(src: &str) -> Vec<(String, usize, usize)> {
        let mut spans = Vec::new();
        let cs: Vec<char> = src.chars().collect();
        let byte_offsets: Vec<usize> = src.char_indices().map(|(b, _)| b).collect();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let at_line_start = i == 0 || cs[i - 1] == '\n';
            if at_line_start {
                if let Some(name_start) = fn_decl_prefix_len(&cs, i) {
                    let mut k = name_start;
                    while k < cs.len() && (cs[k].is_alphanumeric() || cs[k] == '_') {
                        k += 1;
                    }
                    let name: String = cs[name_start..k].iter().collect();
                    let mut j = k;
                    let mut paren_depth = 0i32;
                    while j < cs.len() {
                        match cs[j] {
                            '(' => paren_depth += 1,
                            ')' => paren_depth -= 1,
                            '{' if paren_depth == 0 => break,
                            ';' if paren_depth == 0 => break,
                            _ => {}
                        }
                        j += 1;
                    }
                    if j < cs.len() && cs[j] == '{' {
                        let mut depth = 0i32;
                        let mut m = j;
                        let body_start_char = j;
                        loop {
                            if m >= cs.len() {
                                break;
                            }
                            match cs[m] {
                                '{' => depth += 1,
                                '}' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        let start_b = byte_offsets[body_start_char];
                                        let end_b = if m + 1 < byte_offsets.len() {
                                            byte_offsets[m + 1]
                                        } else {
                                            src.len()
                                        };
                                        spans.push((name.clone(), start_b, end_b));
                                        break;
                                    }
                                }
                                _ => {}
                            }
                            m += 1;
                        }
                    }
                    i = j;
                    continue;
                }
            }
            i += 1;
        }
        spans
    }

    /// A descendant module sees this file's private items, so the scan must know of each one.
    fn top_level_mod_declarations(src: &str) -> Vec<String> {
        let cs: Vec<char> = src.chars().collect();
        let byte_offsets: Vec<usize> = src.char_indices().map(|(b, _)| b).collect();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let at_line_start = i == 0 || cs[i - 1] == '\n';
            if at_line_start {
                let lookahead: String = cs[i..(i + 15).min(cs.len())].iter().collect();
                let is_mod_decl = lookahead.starts_with("mod ")
                    || lookahead.starts_with("pub mod ")
                    || lookahead.starts_with("pub(crate) mod ");
                if is_mod_decl {
                    let mut j = i;
                    while j < cs.len() && cs[j] != '\n' {
                        j += 1;
                    }
                    let b0 = byte_offsets[i];
                    let b1 = if j < byte_offsets.len() { byte_offsets[j] } else { src.len() };
                    out.push(src[b0..b1].trim().to_string());
                }
            }
            i += 1;
        }
        out
    }

    /// Byte offsets of the name; the declaration itself is excluded.
    fn find_calls(src: &str, name: &str) -> Vec<usize> {
        let cs: Vec<char> = src.chars().collect();
        let byte_offsets: Vec<usize> = src.char_indices().map(|(b, _)| b).collect();
        let name_chars: Vec<char> = name.chars().collect();
        let mut hits = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let end = i + name_chars.len();
            let name_matches = end <= cs.len() && cs[i..end] == name_chars[..];
            if name_matches {
                let before_ok = i == 0 || !(cs[i - 1].is_alphanumeric() || cs[i - 1] == '_');
                let after_ok = cs.get(end).map(|c| !(c.is_alphanumeric() || *c == '_')).unwrap_or(true);
                if before_ok && after_ok {
                    let mut j = end;
                    while j < cs.len() && matches!(cs[j], ' ' | '\t' | '\r' | '\n') {
                        j += 1;
                    }
                    let is_call = cs.get(j) == Some(&'(');
                    let prefix: String = cs[i.saturating_sub(4)..i].iter().collect();
                    let is_declaration = prefix.ends_with("fn ");
                    if is_call && !is_declaration {
                        hits.push(byte_offsets[i]);
                    }
                }
            }
            i += 1;
        }
        hits
    }

    /// As `(cond_start, block_start, block_end)` byte offsets into `body`.
    fn find_if_blocks(body: &str) -> Vec<(usize, usize, usize)> {
        let cs: Vec<char> = body.chars().collect();
        let byte_offsets: Vec<usize> = body.char_indices().map(|(b, _)| b).collect();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let before_ok = i == 0 || !(cs[i - 1].is_alphanumeric() || cs[i - 1] == '_');
            let lookahead: String = cs[i..(i + 3).min(cs.len())].iter().collect();
            let is_if = before_ok && (lookahead.starts_with("if ") || lookahead.starts_with("if("));
            if is_if {
                let cond_start = i;
                let mut j = i + 2;
                let mut paren_depth = 0i32;
                loop {
                    if j >= cs.len() {
                        break;
                    }
                    if let Some(skip_to) = skip_non_code_span(&cs, j) {
                        j = skip_to;
                        continue;
                    }
                    match cs[j] {
                        '(' => paren_depth += 1,
                        ')' => paren_depth -= 1,
                        '{' if paren_depth <= 0 => break,
                        ';' if paren_depth <= 0 => break,
                        _ => {}
                    }
                    j += 1;
                }
                if j < cs.len() && cs[j] == '{' {
                    let block_start_char = j;
                    let mut depth = 0i32;
                    let mut m = j;
                    loop {
                        if m >= cs.len() {
                            break;
                        }
                        if let Some(skip_to) = skip_non_code_span(&cs, m) {
                            m = skip_to;
                            continue;
                        }
                        match cs[m] {
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    let cond_start_b = byte_offsets[cond_start];
                                    let block_start_b = byte_offsets[block_start_char];
                                    let block_end_b =
                                        if m + 1 < byte_offsets.len() { byte_offsets[m + 1] } else { body.len() };
                                    out.push((cond_start_b, block_start_b, block_end_b));
                                    break;
                                }
                            }
                            _ => {}
                        }
                        m += 1;
                    }
                }
                i = j;
                continue;
            }
            i += 1;
        }
        out
    }

    /// Struct-pattern braces are included; they never hold anything past their own `=>`.
    fn all_brace_block_spans(body: &str) -> Vec<(usize, usize)> {
        let cs: Vec<char> = body.chars().collect();
        let byte_offsets: Vec<usize> = body.char_indices().map(|(b, _)| b).collect();
        let mut stack: Vec<usize> = Vec::new();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            match cs[i] {
                '{' => stack.push(i),
                '}' => {
                    if let Some(start_char) = stack.pop() {
                        let start_b = byte_offsets[start_char];
                        let end_b =
                            if i + 1 < byte_offsets.len() { byte_offsets[i + 1] } else { body.len() };
                        out.push((start_b, end_b));
                    }
                }
                _ => {}
            }
            i += 1;
        }
        out
    }

    /// Not the scope for a call inside a `match` arm: see `guard_search_scope`. Falls back to all of `body`.
    fn nearest_enclosing_block(body: &str, at: usize) -> (usize, usize) {
        all_brace_block_spans(body)
            .into_iter()
            .filter(|(start, end)| *start <= at && at < *end)
            .min_by_key(|(start, end)| end - start)
            .unwrap_or((0, body.len()))
    }

    /// Byte offsets just past each `=>`; `inner` has its own braces stripped.
    fn depth0_arrow_ends(inner: &str) -> Vec<usize> {
        let cs: Vec<char> = inner.chars().collect();
        let byte_offsets: Vec<usize> = inner.char_indices().map(|(b, _)| b).collect();
        let mut depth = 0i32;
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            match cs[i] {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                '=' if depth == 0 && cs.get(i + 1) == Some(&'>') => {
                    let end_char = i + 2;
                    let end_b = if end_char < byte_offsets.len() {
                        byte_offsets[end_char]
                    } else {
                        inner.len()
                    };
                    out.push(end_b);
                    i += 2;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        out
    }

    /// `None` when the block is not a `match` body, or `at` sits before its first `=>` (a scrutinee or a pattern
    /// guard), a known gap: the wider fallback can then see a sibling arm's guard. Why: #2609.
    fn match_arm_span_within(
        body: &str,
        block_start: usize,
        block_end: usize,
        at: usize,
    ) -> Option<(usize, usize)> {
        if block_end < block_start + 2 {
            return None;
        }
        let inner = &body[block_start + 1..block_end - 1];
        let arrow_ends: Vec<usize> =
            depth0_arrow_ends(inner).into_iter().map(|off| off + block_start + 1).collect();
        if arrow_ends.is_empty() {
            return None;
        }
        for (idx, &arm_start) in arrow_ends.iter().enumerate() {
            let arm_end = arrow_ends.get(idx + 1).copied().unwrap_or(block_end - 1);
            if arm_start <= at && at < arm_end {
                return Some((arm_start, arm_end));
            }
        }
        None
    }

    /// The outermost `match` arm holding `at`. The nearest block is too narrow for a call nested inside its arm
    /// and too wide for a brace-less one. Why: #2609.
    fn guard_search_scope(body: &str, at: usize) -> (usize, usize) {
        let mut containing: Vec<(usize, usize)> = all_brace_block_spans(body)
            .into_iter()
            .filter(|(start, end)| *start <= at && at < *end)
            .collect();
        containing.sort_by_key(|(start, end)| end - start);
        let mut outermost_arm: Option<(usize, usize)> = None;
        for (start, end) in containing {
            if let Some(span) = match_arm_span_within(body, start, end, at) {
                outermost_arm = Some(span);
            }
        }
        outermost_arm.unwrap_or_else(|| nearest_enclosing_block(body, at))
    }

    /// A nested `match`'s other arms never run with the call, so a guard in one must not vouch for it.
    /// Why: #2609.
    fn nested_match_sibling_exclusions(
        body: &str,
        scope_start: usize,
        scope_end: usize,
        at: usize,
    ) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for (block_start, block_end) in all_brace_block_spans(body) {
            // Skips the ancestor `match` the scope came from.
            if block_start < scope_start || block_end > scope_end {
                continue;
            }
            if !(block_start <= at && at < block_end) {
                continue;
            }
            if let Some((arm_start, arm_end)) = match_arm_span_within(body, block_start, block_end, at) {
                if arm_start > block_start {
                    out.push((block_start, arm_start));
                }
                if arm_end < block_end {
                    out.push((arm_end, block_end));
                }
            }
        }
        out
    }

    /// Operator messages wrap with a trailing backslash, so a raw search for a phrase would miss it.
    fn collapse_str_continuations(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let cs: Vec<char> = s.chars().collect();
        let mut i = 0usize;
        while i < cs.len() {
            if cs[i] == '\\' && cs.get(i + 1) == Some(&'\n') {
                i += 2;
                while i < cs.len() && matches!(cs[i], ' ' | '\t' | '\r' | '\n') {
                    i += 1;
                }
                continue;
            }
            out.push(cs[i]);
            i += 1;
        }
        out
    }

    /// Every guard against a remote resume must state this promise.
    const RESUME_FROM_GUARD_ANCHOR: &str =
        "darkmux never silently starts a dispatch fresh under a name that looked like a resume";

    /// `body` must already be scoped by `guard_search_scope`: over the whole function, one arm's guard would
    /// vouch for the other arm's call. Why: #2609.
    fn resume_from_guard_precedes(
        body: &str,
        call_at_in_body: usize,
        excluded: &[(usize, usize)],
    ) -> bool {
        for (cond_start, block_start, block_end) in find_if_blocks(body) {
            if block_end > call_at_in_body {
                continue;
            }
            if excluded.iter().any(|(ex_start, ex_end)| cond_start >= *ex_start && cond_start < *ex_end) {
                continue;
            }
            let cond_text = &body[cond_start..block_start];
            if !cond_text.contains("resume_from") {
                continue;
            }
            let block_text = collapse_str_continuations(&body[block_start..block_end]);
            let diverges = block_text.contains("bail!")
                || block_text.contains("return Err")
                || block_text.contains("panic!");
            if diverges && block_text.contains(RESUME_FROM_GUARD_ANCHOR) {
                return true;
            }
        }
        false
    }

    /// Code positions only: this test's own text sits in the file it scans.
    fn find_code_substring_occurrences(src: &str, needle: &str) -> Vec<usize> {
        let cs: Vec<char> = src.chars().collect();
        let byte_offsets: Vec<usize> = src.char_indices().map(|(b, _)| b).collect();
        let needle_chars: Vec<char> = needle.chars().collect();
        let mut hits = Vec::new();
        let mut i = 0usize;
        while i < cs.len() {
            if let Some(skip_to) = skip_non_code_span(&cs, i) {
                i = skip_to;
                continue;
            }
            let end = i + needle_chars.len();
            if end <= cs.len() && cs[i..end] == needle_chars[..] {
                hits.push(byte_offsets[i]);
            }
            i += 1;
        }
        hits
    }

    #[test]
    fn every_dispatch_via_submission_call_site_is_guarded_against_resume_from() {
        const DEFINITION_MARKER: &str = "fn dispatch_via_submission(";

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routing.rs");
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {} for resume_from conformance: {e}", path.display()));

        let functions = top_level_function_spans(&src);
        // Slack on purpose: a legitimate move out of this file should not read as a broken extractor.
        assert!(
            functions.len() > 3,
            "found only {} top-level fns in routing.rs (expected more: this file \
             currently declares 5, after #2916 removed the Redis wait path). Two different things produce this: (a) the extractor \
             regressed on a shape it should recognize (`fn_decl_prefix_len`: plain `fn`, \
             `pub fn`, or a restricted-visibility `pub(...) fn`), or (b) a function that used \
             to live at top-level in this file was genuinely moved or deleted, which means \
             this whole conformance scan's premise (everything relevant lives in THIS file) \
             may no longer hold. Check git blame on the delta before assuming either.",
            functions.len()
        );

        let definitions = find_code_substring_occurrences(&src, DEFINITION_MARKER);
        assert_eq!(
            definitions.len(),
            1,
            "expected exactly one code-position `{DEFINITION_MARKER}` declaration — found {}",
            definitions.len()
        );
        let def_at = definitions[0];
        let line_prefix = src[..def_at].rsplit('\n').next().unwrap_or("");
        assert_eq!(
            line_prefix, "",
            "`dispatch_via_submission` must stay module-PRIVATE for this scan's premise to hold: \
             found `{line_prefix}fn dispatch_via_submission(`, which reads as widened visibility. \
             If it genuinely needs wider visibility, this scan's premise is gone and it needs a \
             real redesign (a crate-or-workspace-wide scan), not a bigger pin."
        );

        let mod_decls = top_level_mod_declarations(&src);
        assert_eq!(
            mod_decls,
            vec!["mod tests {".to_string()],
            "this scan's premise requires this file to declare NO descendant module other than \
             its own `#[cfg(test)] mod tests`: found: {mod_decls:?}. A new `mod` here is a \
             place a call to `dispatch_via_submission(` could live that this scan cannot see."
        );

        let call_offsets = find_calls(&src, "dispatch_via_submission");
        assert!(
            !call_offsets.is_empty(),
            "found zero calls to `dispatch_via_submission(`: either the extractor regressed or the \
             function was deleted; either way this test's premise no longer holds"
        );
        // On a drop, do not just lower this: a function-pointer alias hides a real call. Why: #2609.
        assert_eq!(
            call_offsets.len(),
            2,
            "expected exactly the two known call sites (both Remote arms of \
             `dispatch_routed_via`'s match): found {}. If this went UP: a new call site needs \
             the same guard this test enforces on the existing two before you bump this \
             constant. If this went DOWN: do not just lower the constant: find out where the \
             missing call went first (a function-pointer alias is the known way a real call to \
             `dispatch_via_submission` can go invisible to this text scan).",
            call_offsets.len()
        );

        for call_at in call_offsets {
            let (fn_name, fn_start, fn_end) = functions
                .iter()
                .find(|(_, start, end)| *start <= call_at && call_at < *end)
                .unwrap_or_else(|| {
                    panic!(
                        "a `dispatch_via_submission(` call at byte offset {call_at} is not inside any \
                         top-level (column-0 `fn`/`pub fn`) function this scan indexes: extend \
                         `top_level_function_spans` before this test can vouch for it."
                    )
                });
            let body = &src[*fn_start..*fn_end];
            let call_at_in_body = call_at - fn_start;

            let (scope_start, scope_end) = guard_search_scope(body, call_at_in_body);
            let scoped_body = &body[scope_start..scope_end];
            let call_at_in_scoped = call_at_in_body - scope_start;
            let excluded_in_body =
                nested_match_sibling_exclusions(body, scope_start, scope_end, call_at_in_body);
            let excluded_in_scoped: Vec<(usize, usize)> = excluded_in_body
                .into_iter()
                .map(|(ex_start, ex_end)| (ex_start - scope_start, ex_end - scope_start))
                .collect();

            assert!(
                resume_from_guard_precedes(scoped_body, call_at_in_scoped, &excluded_in_scoped),
                "`{fn_name}` calls `dispatch_via_submission(` at file offset {call_at} without a \
                 `resume_from`-conditioned guard preceding it IN ITS OWN ENCLOSING SCOPE: the \
                 same match arm when the call sits in one, its own enclosing block otherwise. \
                 This is the #2561/#2580/#2584 bypass class: a caller can silently spend real \
                 tokens on a PEER machine under a --resume-from flag that was never honored. The \
                 guard must sit inside an `if` whose condition mentions `resume_from`, closes \
                 before the call, and contains both {RESUME_FROM_GUARD_ANCHOR:?} and a diverging \
                 bail!/return Err/panic!: all within that scope, not a sibling arm's or an \
                 unrelated block's. If this assertion is RED but the runtime tests \
                 (`dispatch_routed_via_refuses_resume_from_before_anything_is_sent` and \
                 `resume_from_local_unknown_arm.rs`) are GREEN: the runtime tests are ground \
                 truth (they run the real function against a real fake peer), this scan is a \
                 cheap proxy for them: investigate before assuming this scan is wrong, but a \
                 disagreement does not by itself mean this finding is a false positive."
            );
        }
    }
}
