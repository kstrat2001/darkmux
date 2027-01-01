//! Runs a submitted job the listener has already admitted and scope-checked: #2916.

use crate::WorkJob;
use anyhow::{Context, Result};
use darkmux_crew::dispatch::DispatchResult;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The daemon's shutdown waits on this, so an interrupted run's container is stopped before it exits: #2476.
/// A count, not a flag: several jobs can be in flight (#2916).
static RUNNER_DISPATCH_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

pub fn dispatch_in_flight() -> bool {
    RUNNER_DISPATCH_IN_FLIGHT.load(Ordering::SeqCst) > 0
}

struct DispatchInFlightGuard;

impl DispatchInFlightGuard {
    fn new() -> Self {
        RUNNER_DISPATCH_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for DispatchInFlightGuard {
    fn drop(&mut self) {
        RUNNER_DISPATCH_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `profile` is the one the scope check approved. The canonical `workdir` is what gets mounted, so a path
/// swapped after its check cannot be. Why: #840.
pub fn execute_job(job: WorkJob, profile: String, origin: String) -> Result<DispatchResult> {
    // Not the raw primitive: its residency lease keeps concurrent jobs from evicting each other's model.
    // Why: #2628, #2663.
    let primitive = match job.single_shot {
        Some(_) => darkmux_crew::dispatch_reconciled::dispatch_reconciled_single_shot,
        None => darkmux_crew::dispatch_reconciled::dispatch_reconciled,
    };
    execute_job_with(job, profile, origin, primitive)
}

/// The dispatch is injected, so tests need no container.
pub fn execute_job_with(
    mut job: WorkJob,
    profile: String,
    origin: String,
    dispatch: impl FnOnce(darkmux_crew::dispatch::DispatchOpts) -> Result<DispatchResult>,
) -> Result<DispatchResult> {
    job.validate().context("the job failed its shape check")?;
    if let Some(workdir_str) = &job.workdir {
        let canonical = darkmux_types::workdir::validate_remote_workdir(std::path::Path::new(workdir_str))
            .context("workdir validation failed")?;
        job.workdir = Some(canonical.to_string_lossy().into_owned());
    }
    assert_boundary_still_holds(&job, &profile)?;
    let single_shot = job.single_shot;
    let mut opts = job.into_dispatch_opts();
    opts.profile_name = Some(profile);
    opts.remote_origin = Some(origin);
    if let Some(single_shot) = single_shot {
        apply_single_shot(&mut opts, single_shot)?;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _in_flight = DispatchInFlightGuard::new();
        dispatch(opts)
    }));
    match result {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!("the dispatch panicked; the listener survived it")),
    }
}

/// Dispatch resolves the profile by name again after the scope check, so this asks again. A further edit
/// within a few milliseconds still wins, an accepted limit. Why: #3009.
fn assert_boundary_still_holds(job: &WorkJob, profile: &str) -> Result<()> {
    let holds = match job.boundary {
        None => true,
        Some(crate::Boundary::ManagedOnly) => {
            !darkmux_crew::dispatch::dispatch_leaves_this_machine(&job.role_id, Some(profile), None)
        }
        Some(crate::Boundary::Unknown) => false,
    };
    if holds {
        return Ok(());
    }
    Err(anyhow::anyhow!(
        "the job's boundary no longer holds: profile {profile} no longer resolves to a managed endpoint here \
         (or the boundary is one this darkmux does not know); nothing was sent"
    ))
}

/// The persona comes from this machine's own template; the budget is the smaller of the ask and its cap: #3005.
fn apply_single_shot(opts: &mut darkmux_crew::dispatch::DispatchOpts, single_shot: crate::SingleShotJob) -> Result<()> {
    use darkmux_crew::radio_persona::{answering_system_prompt, peer_token_cap};
    opts.system_prompt_override = Some(answering_system_prompt(single_shot.humor, single_shot.surface)?);
    opts.max_completion_tokens = Some(peer_token_cap(single_shot.max_completion_tokens));
    Ok(())
}

impl WorkJob {
    pub fn into_dispatch_opts(self) -> darkmux_crew::dispatch::DispatchOpts {
        use darkmux_crew::dispatch::DispatchOpts;
        DispatchOpts {
            declared_runtimes: Default::default(),
            model_endpoint_only: false,
            workdir_git_writable: false,
            finding_sites: None,
            // Work never runs on the utility model: #2914.
            allow_utility_model: false,
            remote_origin: None,
            live_channel: true,
            // The brief's text is in `message`; its keys are the sender's provenance and do not cross: #2265.
            brief_refs: Vec::new(),
            workspace_read_only: false,
            record_context: None,
            resume_from: None,
            host_out: None,
            max_turns_override: None,
            // The sender's `--timeout` does not cross; this machine's own inactivity budget applies. Why: #2480.
            timeout_override_seconds: None,
            role_id: self.role_id,
            message: self.message,
            session: self.session_id,
            timeout_seconds: self.timeout_seconds,
            skip_preflight: false,
            // The sender's `--json` does not cross.
            json: false,
            workdir: self.workdir.map(PathBuf::from),
            phase_id: None,
            // Never forwarded, so a job cannot bounce between machines.
            machine: None,
            wait: true,
            // The sender's compaction settings do not cross; this machine's defaults apply.
            compaction: darkmux_crew::dispatch::CompactionDispatchArgs::default(),
            // `execute_job` replaces it with the profile the scope check resolved.
            profile_name: self.profile,
            // This machine's own registry.
            config_path: None,
            force_container: false,
            max_completion_tokens: None,
            image: self.image,
            sandbox: None,
            model_base_url_override: None,
            step_id: None, // (#1483) set on the graph-step path only
            project_role_commit: None,
            system_prompt_override: None,
            lab_inputs: None,
        }
    }
}

#[cfg(test)]
mod tests {
    // The in-flight count is process-wide, so every test that runs a job is `#[serial_test::serial]`.
    use super::*;

    fn job() -> WorkJob {
        WorkJob {
            target_machine: "studio".into(),
            target_machine_uid: None,
            role_id: "coder".into(),
            message: "m".into(),
            session_id: crate::test_session("s"),
            profile: Some("host".into()),
            workdir: None,
            image: Some("rust:slim".into()),
            timeout_seconds: 60,
            published_at_unix_ms: 1,
            published_by_machine: None,
            single_shot: None,
            boundary: None,
            mode: crate::SubmissionMode::Run,
        }
    }

    #[test]
    fn into_dispatch_opts_carries_the_job_and_never_reroutes() {
        let o = job().into_dispatch_opts();
        assert_eq!(o.role_id, "coder");
        assert_eq!(o.profile_name.as_deref(), Some("host"));
        assert_eq!(o.session, crate::test_session("s"));
        assert!(o.phase_id.is_none(), "a received job carries no phase (#2954)");
        assert_eq!(o.image.as_deref(), Some("rust:slim"));
        assert!(o.machine.is_none(), "a received job runs here; it is never forwarded");
        assert!(!o.allow_utility_model);
    }

    #[test]
    #[serial_test::serial]
    fn execute_job_refuses_a_malformed_job_before_dispatch() {
        let mut j = job();
        j.role_id = "../x".into();
        let err = execute_job_with(j, "host".into(), "laptop".into(), |_| panic!("never dispatched")).unwrap_err();
        assert!(format!("{err:#}").contains("shape check"), "{err:#}");
        assert!(!dispatch_in_flight());
    }

    #[test]
    #[serial_test::serial]
    fn execute_job_refuses_an_unknown_boundary() {
        let mut j = job();
        j.boundary = Some(crate::Boundary::Unknown);
        let err = execute_job_with(j, "host".into(), "laptop".into(), |_| panic!("never dispatched")).unwrap_err();
        assert!(format!("{err:#}").contains("boundary no longer holds"), "{err:#}");
        assert!(!dispatch_in_flight());
    }

    /// Why: #840.
    #[test]
    #[serial_test::serial]
    fn execute_job_refuses_a_workdir_outside_the_worktrees_base() {
        let mut j = job();
        j.workdir = Some("/etc".into());
        let err = execute_job_with(j, "host".into(), "laptop".into(), |_| panic!("never dispatched")).unwrap_err();
        assert!(format!("{err:#}").contains("workdir"), "{err:#}");
    }

    /// Why: #2916.
    #[test]
    #[serial_test::serial]
    fn execute_job_hands_dispatch_the_resolved_profile_and_the_origin() {
        let mut seen = None;
        let r = execute_job_with(job(), "resolved-host".into(), "laptop".into(), |o| {
            seen = Some((o.profile_name.clone(), o.remote_origin.clone(), o.machine.clone()));
            Ok(DispatchResult { exit_code: 0, stdout: String::new(), stderr: String::new(), session_id: crate::test_session("s"), runtimes: Default::default(), execution: None, out_dir: None, trajectory: None, recorded: None })
        });
        assert!(r.is_ok());
        assert_eq!(seen, Some((Some("resolved-host".into()), Some("laptop".into()), None)));
    }

    fn with_profiles<T>(json: &str, f: impl FnOnce() -> T) -> T {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("profiles.json");
        std::fs::write(&file, json).unwrap();
        let prev = std::env::var("DARKMUX_PROFILES").ok();
        unsafe { std::env::set_var("DARKMUX_PROFILES", &file) };
        let out = f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_PROFILES", v),
                None => std::env::remove_var("DARKMUX_PROFILES"),
            }
        }
        out
    }

    const MANAGED_HOST: &str = r#"{"profiles":{"host":{"models":[{"id":"m","n_ctx":8000}]}}}"#;
    const HOSTED_HOST: &str = r#"{"profiles":{"host":{"models":[{"id":"h","n_ctx":8000,"endpoint":"az"}]}},
        "endpoints":{"az":{"url":"https://example.invalid/v1"}}}"#;

    /// Why: #3009.
    #[test]
    #[serial_test::serial]
    fn a_managed_only_job_is_refused_when_its_profile_was_repointed_at_a_hosted_endpoint() {
        let mut j = job();
        j.role_id = "radio-host".into();
        j.boundary = Some(crate::Boundary::ManagedOnly);
        j.image = None;
        let dispatched = std::cell::Cell::new(false);
        let run = |registry: &str, j: &WorkJob| {
            with_profiles(registry, || {
                execute_job_with(j.clone(), "host".into(), "laptop".into(), |_| {
                    dispatched.set(true);
                    ok_result()
                })
            })
        };
        assert!(run(MANAGED_HOST, &j).is_ok(), "the profile as it was checked still runs");
        assert!(dispatched.replace(false));
        let err = run(HOSTED_HOST, &j).unwrap_err();
        assert!(format!("{err:#}").contains("no longer resolves to a managed endpoint"), "{err:#}");
        assert!(!dispatched.get(), "a hosted endpoint never saw the job");
        // A job with no boundary is the sender's own choice: it still runs.
        j.boundary = None;
        assert!(run(HOSTED_HOST, &j).is_ok());
    }

    fn ok_result() -> Result<DispatchResult> {
        Ok(DispatchResult { exit_code: 0, stdout: String::new(), stderr: String::new(), session_id: crate::test_session("s"), runtimes: Default::default(), execution: None, out_dir: None, trajectory: None, recorded: None })
    }

    fn answering_job(max_completion_tokens: u32) -> WorkJob {
        WorkJob {
            role_id: "radio-host".into(),
            image: None,
            single_shot: Some(crate::SingleShotJob {
                humor: 37,
                surface: darkmux_flow::payload::RadioSurface::Panel,
                max_completion_tokens,
            }),
            ..job()
        }
    }

    /// Why: #3005.
    #[test]
    #[serial_test::serial]
    fn a_single_shot_job_gets_the_receivers_own_persona_and_the_requested_budget() {
        let mut seen = None;
        execute_job_with(answering_job(5_000), "deep".into(), "laptop".into(), |o| {
            seen = Some((o.system_prompt_override.clone(), o.max_completion_tokens));
            ok_result()
        })
        .unwrap();
        let (prompt, cap) = seen.unwrap();
        let prompt = prompt.expect("the receiver built a system prompt");
        assert!(!prompt.contains("{{"), "no placeholder reaches the model: {prompt}");
        assert!(prompt.contains("37%"), "the sender's humor: {prompt}");
        assert!(prompt.contains("/mission launch <id>"), "the panel surface's wording: {prompt}");
        assert!(!prompt.contains("Autonomous dispatch context"), "no specialist preamble: {prompt}");
        assert_eq!(cap, Some(5_000));
    }

    #[test]
    #[serial_test::serial]
    fn a_single_shot_budget_is_bounded_by_the_receivers_own_cap() {
        let mut seen = None;
        execute_job_with(answering_job(u32::MAX), "deep".into(), "laptop".into(), |o| {
            seen = o.max_completion_tokens;
            ok_result()
        })
        .unwrap();
        assert_eq!(seen, Some(darkmux_crew::radio_persona::answer_token_cap()));
    }

    #[test]
    #[serial_test::serial]
    fn an_ordinary_job_carries_no_persona_and_no_budget() {
        let mut seen = None;
        execute_job_with(job(), "host".into(), "laptop".into(), |o| {
            seen = Some((o.system_prompt_override.clone(), o.max_completion_tokens));
            ok_result()
        })
        .unwrap();
        assert_eq!(seen, Some((None, None)));
    }

    #[test]
    #[serial_test::serial]
    fn a_single_shot_job_for_another_role_is_refused_before_dispatch() {
        let mut j = answering_job(1_000);
        j.role_id = "coder".into();
        let err = execute_job_with(j, "host".into(), "laptop".into(), |_| panic!("never dispatched")).unwrap_err();
        assert!(format!("{err:#}").contains("only role `radio-host` has it"), "{err:#}");
    }

    /// Why: #2916.
    #[test]
    #[serial_test::serial]
    fn in_flight_counts_every_running_job() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let long = std::thread::spawn(move || {
            execute_job_with(job(), "host".into(), "laptop".into(), |_| {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                Ok(DispatchResult { exit_code: 0, stdout: String::new(), stderr: String::new(), session_id: crate::test_session("s"), runtimes: Default::default(), execution: None, out_dir: None, trajectory: None, recorded: None })
            })
        });
        started_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let short = execute_job_with(job(), "host".into(), "laptop".into(), |_| {
            Ok(DispatchResult { exit_code: 0, stdout: String::new(), stderr: String::new(), session_id: crate::test_session("s"), runtimes: Default::default(), execution: None, out_dir: None, trajectory: None, recorded: None })
        });
        assert!(short.is_ok());
        assert!(dispatch_in_flight(), "the first job is still running");
        release_tx.send(()).unwrap();
        long.join().unwrap().unwrap();
        assert!(!dispatch_in_flight());
    }

    #[test]
    #[serial_test::serial]
    fn execute_job_survives_a_panicking_dispatch() {
        let err = execute_job_with(job(), "host".into(), "laptop".into(), |_| panic!("boom")).unwrap_err();
        assert!(format!("{err:#}").contains("panicked"));
        assert!(!dispatch_in_flight());
    }
}
