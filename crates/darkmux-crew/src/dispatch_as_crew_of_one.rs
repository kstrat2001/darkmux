//! (#1509, #1508) `darkmux dispatch` as a crew of one: one dispatch through the same graph and residency lease as a
//! mission, with the full `DispatchResult` packed into the step output so the CLI contract holds.

use crate::dispatch::{DispatchOpts, DispatchResult};
use darkmux_types::session_id::{RunId, SessionId};
use crate::envelope::{MissionEnvelope, MissionOutcomeStatus, RunTally};
use darkmux_flow::payload::ResultClass;
use crate::lifecycle;
use crate::step_kinds::{FixedEstimator, RawDispatchOutcome, StepKindRegistry};
use crate::types::{Mission, MissionSpec, MissionStatus, NodeStatus, Phase, PhaseStatus, Step, Task};
use anyhow::{anyhow, bail, Context, Result};
use darkmux_gestalt::ModelHost;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const STEP_KIND: &str = "dispatch.internal";

pub fn dispatch_as_crew_of_one(opts: DispatchOpts) -> Result<DispatchResult> {
    dispatch_as_crew_of_one_with(
        opts,
        &StepKindRegistry::with_builtins(),
        &crate::concurrent_dispatch::lms_host_factory,
    )
}

/// (#3158) A step an operator's stop ended reports as a failure, as `Error` does; the run's envelope names the stop.
fn outcome_status(step: &crate::types::Step) -> NodeStatus {
    if step.ended_as_failure() { NodeStatus::Error } else { step.status }
}

/// Injectable core of [`dispatch_as_crew_of_one`]: tests pass a fake `dispatch.internal` kind and a mock host.
pub(crate) fn dispatch_as_crew_of_one_with(
    opts: DispatchOpts,
    registry: &StepKindRegistry,
    host_factory: &(dyn Fn() -> Box<dyn ModelHost> + Sync),
) -> Result<DispatchResult> {
    // (#2947, #2902) Bad enum or budget config, in the registry this dispatch uses, refuses before minting.
    crate::user_files::preflight_with(darkmux_types::config_enum::Scope::Dispatch, opts.config_path.as_deref())?;
    // (#2585, #2614) The `--resume-from` check is `StepKind::resume_precheck`, run by `run_step_graph` before any wave
    // loads; repeating it here would make a second authority.

    // (#2614) A mistyped `--workdir` refuses here, before a wave loads. On this path it is always the operator's flag,
    // never a directory an earlier step creates, so the check is safe.
    if let Some(workdir) = opts.workdir.as_deref() {
        darkmux_types::workdir::validate_workdir(workdir)?;
    }

    let mission_id = unminted_mission_id(&opts.session)?;

    let (mission, phase, task, step) = build_graph(&opts, &mission_id);
    let phase_id = phase.id.clone();
    let task_id = task.id.clone();
    let step_id = step.id.clone();

    let _launch_lock = launch_lock(&mission_id);
    mint(&mission, &phase, &task, &opts.role_id)?;

    let mut steps: BTreeMap<String, Step> = BTreeMap::new();
    steps.insert(step_id.clone(), step);
    let mut tasks: BTreeMap<String, Task> = BTreeMap::new();
    tasks.insert(task_id, task);

    let facts = crate::concurrent_dispatch::standing_facts(opts.config_path.as_deref());
    let est = FixedEstimator::default();

    let graph_result = crate::scheduler::run_step_graph(
        opts.session.run_id(),
        &mut steps,
        &tasks,
        registry,
        &facts,
        &est,
        host_factory,
        &mut |record| {
            let _ = darkmux_flow::record(record);
        },
        &mut |step| {
            if let Err(e) = lifecycle::save_step(&mission_id, &phase_id, step) {
                eprintln!("darkmux dispatch: step persist warning: {e:#}");
            }
        },
        None,
        None,
        &[],
    );

    // (#3505) The step hands a refused dispatch's error back as text; its
    // refusal code rides beside it, keyed by this dispatch's session.
    let refused = crate::engine_dispatch::take_refusal(&opts.session);
    if let Err(e) = graph_result {
        reconcile_on_error(&mission_id, &phase_id, &format!("{e:#}"));
        return Err(e);
    }

    let step = steps
        .get(&step_id)
        .ok_or_else(|| anyhow!("dispatch: step `{step_id}` vanished from the run graph"))?;

    end_run(&mission_id, &phase_id, step, refused)
}

/// Persists the run and starts it.
fn mint(mission: &Mission, phase: &Phase, task: &Task, role_id: &str) -> Result<()> {
    lifecycle::save_mission(mission).context("persisting mission.json for the dispatch run")?;

    // (#1504) `mission.json` exists now, so every failure before `run_step_graph` starts goes through
    // `reconcile_mint_failure` rather than stranding an Active mission.
    let setup: Result<()> = (|| {
        lifecycle::save_phase(phase).context("persisting phase.json for the dispatch run")?;
        lifecycle::mission_start_with_reasoning(&mission.id, Some(&format!("darkmux dispatch {role_id}")))
            .context("starting the newly-minted dispatch run")?;
        lifecycle::phase_start(&phase.id).context("starting the dispatch run's phase")?;
        lifecycle::save_task(&mission.id, task).context("persisting task.json for the dispatch run")?;
        Ok(())
    })();
    setup.inspect_err(|e| lifecycle::reconcile_mint_failure(&mission.id, &format!("dispatch run errored during setup: {e:#}")))
}

/// Closes the run as its one step ended; `refused` is the refusal code of a dispatch its engine turned away.
fn end_run(mission_id: &str, phase_id: &str, step: &Step, refused: Option<&'static str>) -> Result<DispatchResult> {
    match outcome_status(step) {
        NodeStatus::Complete => end_replied(mission_id, phase_id, step),
        NodeStatus::Error => {
            // (#1509) `dispatch()` itself failed, the one case `preserve_dispatch_result` does not catch: a hard failure, so
            // `Error` (phase Abandoned), never a success-shaped `Degraded`.
            let reason = step.output.clone().unwrap_or_default();
            finalize(mission_id, phase_id, MissionOutcomeStatus::Error, Some(reason.clone()), step.stop_reason.clone());
            Err(step_error(reason, refused))
        }
        other => {
            let reason = format!("dispatch: crew-of-one step ended in unexpected status {other:?}");
            finalize(mission_id, phase_id, MissionOutcomeStatus::Error, Some(reason.clone()), None);
            bail!(reason);
        }
    }
}

/// The dispatch's own result, or the abort that ended its run first.
fn end_replied(mission_id: &str, phase_id: &str, step: &Step) -> Result<DispatchResult> {
    let raw: RawDispatchOutcome = serde_json::from_str(step.output.as_deref().unwrap_or_default())
        .context("dispatch: could not parse the crew-of-one step's packed DispatchResult")?;
    let result = DispatchResult {
        exit_code: raw.exit_code,
        stdout: raw.stdout,
        stderr: raw.stderr,
        session_id: raw.session_id,
        runtimes: Default::default(),
        execution: raw.execution_id,
        out_dir: raw.out_dir,
        // The packed step output carries the envelope, not the fold.
        trajectory: None,
        recorded: None,
    };
    // (#3158) The run ends as its one execution did: a non-zero exit is an errored step, as in `mission launch`, so its
    // row and a flow-only view agree. The exit code stays data on the result.
    let errored = ResultClass::of_exit(result.exit_code) == ResultClass::Error;
    if let Some(stop) = aborted_before_its_end(mission_id, phase_id, errored) {
        let reason = format!("interrupted by `{stop}`: the dispatch ended after the abort, so its result is not used");
        finalize(mission_id, phase_id, MissionOutcomeStatus::Error, Some(reason.clone()), Some(stop.to_string()));
        bail!(reason);
    }
    let status = MissionOutcomeStatus::decide(&RunTally {
        completed: usize::from(!errored),
        errored: usize::from(errored),
        ..Default::default()
    });
    finalize(mission_id, phase_id, status, step_result_reason(result.exit_code), None);
    Ok(result)
}

/// Ends the phase as its dispatch did, so an abort from now on is refused; the abort that ended the phase or mission
/// first, when there is one. Why: #3763.
fn aborted_before_its_end(mission_id: &str, phase_id: &str, errored: bool) -> Option<&'static str> {
    let abort = || crate::step_stop::aborted(Some(mission_id), Some(phase_id));
    let end = if errored { lifecycle::phase_abandon } else { lifecycle::phase_complete };
    abort().or_else(|| end(phase_id).err().and_then(|_| abort()))
}

/// An abort waits for the process that holds it, and leaves the envelope to it. Why: #3763.
fn launch_lock(mission_id: &str) -> Option<darkmux_types::flock::FlockGuard> {
    lifecycle::hold_launch_lock(mission_id).unwrap_or_else(|e| {
        eprintln!("darkmux dispatch: could not take the launch lock: {e:#}");
        None
    })
}

/// The run's error for its errored step's `reason`: (#3505) carrying the
/// refusal code its dispatch stashed, when it was refused.
fn step_error(reason: String, refused: Option<&'static str>) -> anyhow::Error {
    match refused {
        Some(code) => crate::engine_dispatch::RefusedRun { code, text: reason }.into(),
        None => anyhow!("{reason}"),
    }
}

fn step_result_reason(exit_code: i32) -> Option<String> {
    if exit_code == 0 {
        None
    } else {
        Some(format!("dispatch exited {exit_code}"))
    }
}

/// (#1877) Builds via `MissionEnvelope::new`, never `from_outcome`: one step with a binary result has no docket, so
/// `outcome` stays `None`.
fn finalize(mission_id: &str, phase_id: &str, status: MissionOutcomeStatus, reason: Option<String>, stop: Option<String>) {
    let mut envelope = MissionEnvelope::new(mission_id, status, &[phase_id]);
    envelope.reason = reason;
    envelope.stop_reason = stop;
    crate::envelope::finalize_mission(&envelope);
}

/// Best-effort reconcile if `run_step_graph` errs, as `mission_launch::reconcile_and_finalize_on_error` does (#1504).
fn reconcile_on_error(mission_id: &str, phase_id: &str, reason: &str) {
    let _ = lifecycle::phase_abandon(phase_id);
    let stopped = darkmux_types::interrupt::stop_reason().is_some();
    let terminal = if stopped { MissionStatus::Aborted } else { MissionStatus::Finalized };
    let _ = lifecycle::mission_terminal_with_reasoning(mission_id, terminal, Some(&format!("dispatch run errored: {reason}")));
}

/// The mission id of `session`'s run: refused outside a mission run, or when that mission already exists.
fn unminted_mission_id(session: &SessionId) -> Result<String> {
    let mission_id = session
        .mission_id()
        .ok_or_else(|| anyhow!("dispatch: a crew-of-one dispatch runs in a mission's own run, not in `{session}`"))?;
    if lifecycle::mission_path(mission_id).exists() {
        bail!(
            "dispatch: run id `{mission_id}` already exists on disk: this should be \
             impossible (ids are minted uniquely per dispatch); if you're hitting this, it's \
             either a genuine id collision or a re-run against a copied/restored `.darkmux` \
             directory."
        );
    }
    Ok(mission_id.to_string())
}

/// The unsaved Mission/Phase/Task/Step for one crew-of-one run; `mission_id` is the run of `opts.session`.
fn build_graph(opts: &DispatchOpts, mission_id: &str) -> (Mission, Phase, Task, Step) {
    let now = now_unix();
    let phase_id = format!("{mission_id}-phase");
    let task_id = format!("{mission_id}-task");
    let step_id = format!("{mission_id}-step");

    let mission = Mission {
        id: mission_id.to_string(),
        description: format!("dispatch: {}", opts.role_id),
        status: MissionStatus::Active,
        phase_ids: vec![phase_id.clone()],
        created_ts: now,
        started_ts: None,
        finalized_ts: None,
        source_input: None,
        ticket: None,
        spec: Some(MissionSpec {
            config_id: "dispatch".to_string(),
            inputs_fingerprint: spec_fingerprint(opts),
            // (#1562) The crew-of-one dispatch config is shipped, never
    // operator-authored — always a run instance on the board.
    origin: Some(crate::types::MissionSpecOrigin::Builtin),
        }),
        // (#1810) Stamped at mint so `/runs` keeps a machine after the mission ages out of the flow scan window.
        machine: darkmux_flow::resolve_machine_id(),
    };

    let phase = Phase {
        id: phase_id.clone(),
        mission_id: mission_id.to_string(),
        description: format!("dispatch `{}`", opts.role_id),
        display_name: Some(opts.role_id.clone()),
        status: PhaseStatus::Planned,
        created_ts: now,
        started_ts: None,
        completed_ts: None,
        abandoned_ts: None,
        task_ids: vec![task_id.clone()],
    };

    let task = Task {
        repo_root: None,
        branch: None,
        run_on: crate::types::default_run_on(),
        id: task_id.clone(),
        phase_id: phase_id.clone(),
        description: format!("dispatch `{}`", opts.role_id),
        display_name: Some(opts.role_id.clone()),
        step_ids: vec![step_id.clone()],
        depends_on: Vec::new(),
        reads: Vec::new(),
        role_id: Some(opts.role_id.clone()),
        profile_name: opts.profile_name.clone(),
        workdir: opts.workdir.clone(),
        image: opts.image.clone(),
    };

    let config = step_config(opts);

    let step = Step {
        id: step_id,
        task_id,
        gate: None,
        kind: STEP_KIND.to_string(),
        status: NodeStatus::Planned,
        config,
        started_ts: None,
        completed_ts: None,
        output: None,
        stop_reason: None,
    };

    (mission, phase, task, step)
}

/// (#3074) The destructure names every `DispatchOpts` field with no `..`, so a new field fails to compile until it is
/// carried or listed as not carried; a hand copy once dropped `workspace_read_only`.
fn step_config(opts: &DispatchOpts) -> serde_json::Value {
    let DispatchOpts {
        message,
        timeout_seconds,
        session,
        skip_preflight,
        json,
        max_completion_tokens,
        brief_refs,
        resume_from,
        timeout_override_seconds,
        workspace_read_only,
        workdir_git_writable,
        // Carried on the Task, not the step config.
        role_id: _,
        profile_name: _,
        workdir: _,
        image: _,
        // Not set by `darkmux dispatch`, which builds each as a constant.
        finding_sites: _,
        allow_utility_model: _,
        remote_origin: _,
        live_channel: _,
        record_context: _,
        phase_id: _,
        machine: _,
        wait: _,
        compaction: _,
        config_path: _,
        force_container: _,
        model_base_url_override: _,
        step_id: _,
        system_prompt_override: _,
        // (#3363) Only a lab run sets it; `darkmux dispatch` never does.
        lab_inputs: _,
        project_role_commit,
        // (#3831) Only a lab run declares runtimes; `darkmux dispatch` never does.
        declared_runtimes: _,
        // (#3312) Only an eval's run sets it; `darkmux dispatch` never does.
        model_endpoint_only: _,
        // The step resolves the backend itself, once, when it renders the
        // message (`step_kinds::builtins::dispatch_opts_for`).
        sandbox: _,
        host_out: _,
        max_turns_override: _,
    } = opts;
    let mut config = serde_json::json!({
        "message": message,
        "timeout_seconds": timeout_seconds,
        "session_id": session,
        "skip_preflight": skip_preflight,
        "json": json,
        "preserve_dispatch_result": true,
    });
    if let Some(max_tokens) = max_completion_tokens {
        config["max_completion_tokens"] = serde_json::Value::from(*max_tokens);
    }
    // (#2295) The step config is the brief refs' home; the verb flags are how the crew-of-one graph gets there (#2265).
    if !brief_refs.is_empty() {
        config["brief_refs"] = crate::brief_refs::to_json(brief_refs);
    }
    if let Some(resume_from) = resume_from {
        config["resume_from"] = serde_json::Value::String(resume_from.display().to_string());
    }
    // (#2480) Only set when present, so no override reads back `None` and the standing `env > config > 600` resolution
    // stands. Read back by `step_kinds::builtins::dispatch_opts_for`.
    if let Some(secs) = timeout_override_seconds {
        config["timeout_override_seconds"] = serde_json::Value::from(*secs);
    }
    // (#3074) `--workspace-read-only`. Only set when asked, so the step kind
    // reads a missing key as the read-write default every other caller has.
    if *workspace_read_only {
        config["workspace_read_only"] = serde_json::Value::Bool(true);
    }
    // (#3461) `--workdir-git-writable`, the same way.
    if *workdir_git_writable {
        config["workdir_git_writable"] = serde_json::Value::Bool(true);
    }
    if let Some(commit) = project_role_commit {
        config["project_role_commit"] = serde_json::Value::String(commit.clone());
    }
    config
}

/// (#1509) A non-cryptographic `Mission.spec` grouping key, so `std`'s `DefaultHasher` avoids a `blake3` dependency.
fn spec_fingerprint(opts: &DispatchOpts) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    opts.role_id.hash(&mut hasher);
    opts.message.hash(&mut hasher);
    opts.profile_name.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// `nonce` is the CLI's `--name`; `None` mints a fresh one ([`crate::dispatch::fresh_nonce`]).
pub fn dispatch_session(role_id: &str, nonce: Option<String>) -> SessionId {
    let run = RunId::mission(mint_dispatch_run_id(role_id)).expect("a minted run id is never empty");
    SessionId::adhoc(run, role_id, nonce.unwrap_or_else(crate::dispatch::fresh_nonce))
}

/// (#1509) Unique per dispatch, never derived from the message: two dispatches of one message are two runs. A
/// `(nanos, pid, counter)` triple is unique without hashing.
fn mint_dispatch_run_id(role_id: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let pid = std::process::id();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let secs = nanos / 1_000_000_000;
    let slug = sanitize_role_slug(role_id);
    // (#1509) The `-` between pid and counter avoids digit-boundary aliasing (`1` + `a23` vs `1a` + `23`).
    format!("dispatch-{slug}-{secs}-{pid:x}-{n:x}")
}

/// (#1509) Reduces `role_id` to the `[a-z0-9_-]` id charset; a defensive sanitize, not a validation gate.
fn sanitize_role_slug(role_id: &str) -> String {
    let slug: String = role_id
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    if slug.is_empty() {
        "role".to_string()
    } else {
        slug
    }
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step_kinds::{Placement, StepOutcome};
    use darkmux_gestalt::mock::MockHost;
    use darkmux_gestalt::{CatalogFact, Deadline, HostError, LoadReport, OwnedTarget, ResidentFact};
    use std::env;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;


    #[test]
    fn a_step_the_operator_stopped_reports_as_a_failure() {
        let (_, _, _, base) = build_graph(&test_opts("coder", "hi"), "dispatch-coder-1-abc");
        let step = |status: NodeStatus, stop: Option<&str>| Step { status, stop_reason: stop.map(str::to_string), ..base.clone() };
        assert_eq!(outcome_status(&step(NodeStatus::Abandoned, Some("SIGTERM"))), NodeStatus::Error);
        assert_eq!(outcome_status(&step(NodeStatus::Error, None)), NodeStatus::Error);
        assert_eq!(outcome_status(&step(NodeStatus::Abandoned, None)), NodeStatus::Abandoned);
        assert_eq!(outcome_status(&step(NodeStatus::Complete, None)), NodeStatus::Complete);
    }

    fn test_opts(role: &str, message: &str) -> DispatchOpts {
        DispatchOpts {
            declared_runtimes: Default::default(),
            model_endpoint_only: false,
            workdir_git_writable: false,
            finding_sites: None,
            // (#2914) Work never runs on the utility model.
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
            session: dispatch_session(role, None),
            role_id: role.to_string(),
            message: message.to_string(),
            timeout_seconds: 3600,
            skip_preflight: false,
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

    /// (#1487) Isolates `DARKMUX_HOME` (state and the residency-lease registry) and `DARKMUX_FLOWS_DIR` to tempdirs.
    struct RunGuard {
        _flows: TempDir,
        _home: TempDir,
        prev_flows: Option<String>,
        prev_home: Option<String>,
    }

    impl RunGuard {
        fn new() -> Self {
            let flows = TempDir::new().unwrap();
            let home = TempDir::new().unwrap();
            let prev_flows = env::var("DARKMUX_FLOWS_DIR").ok();
            let prev_home = env::var("DARKMUX_HOME").ok();
            // SAFETY: every test using this guard is `#[serial_test::serial]`.
            unsafe {
                env::set_var("DARKMUX_FLOWS_DIR", flows.path());
                env::set_var("DARKMUX_HOME", home.path());
            }
            Self { _flows: flows, _home: home, prev_flows, prev_home }
        }

        fn home_path(&self) -> std::path::PathBuf {
            self._home.path().to_path_buf()
        }
    }

    impl Drop for RunGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev_flows {
                    Some(v) => env::set_var("DARKMUX_FLOWS_DIR", v),
                    None => env::remove_var("DARKMUX_FLOWS_DIR"),
                }
                match &self.prev_home {
                    Some(v) => env::set_var("DARKMUX_HOME", v),
                    None => env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    /// `run_step_graph` calls `host_factory` fresh per wave, so tests that inspect `.ops` afterward share one `MockHost`.
    #[derive(Clone)]
    struct SharedMockHost(Arc<Mutex<MockHost>>);

    impl darkmux_gestalt::ModelHost for SharedMockHost {
        fn list_resident(&mut self) -> Result<Vec<ResidentFact>, HostError> {
            self.0.lock().unwrap().list_resident()
        }
        fn list_catalog(&mut self) -> Result<Vec<CatalogFact>, HostError> {
            self.0.lock().unwrap().list_catalog()
        }
        fn load(
            &mut self,
            model_key: &str,
            identifier: &str,
            min_ctx: u32,
            deadline: Deadline,
        ) -> Result<LoadReport, HostError> {
            self.0.lock().unwrap().load(model_key, identifier, min_ctx, deadline)
        }
        fn unload(&mut self, target: &OwnedTarget, deadline: Deadline) -> Result<(), HostError> {
            self.0.lock().unwrap().unload(target, deadline)
        }
    }

    type CallLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

    /// Its reply lands after `darkmux mission abort` recorded an end of its phase.
    struct AbortedDispatchKind;

    impl crate::step_kinds::StepKind for AbortedDispatchKind {
        fn id(&self) -> &'static str {
            STEP_KIND
        }
        fn run(&self, _s: &Step, t: &Task, _i: &BTreeMap<String, String>, _c: &crate::step_kinds::StepRunCtx) -> Result<StepOutcome> {
            lifecycle::phase_abort(&t.phase_id)?;
            Ok(StepOutcome { output: "too late".to_string(), flow_records: Vec::new(), degraded: None })
        }
        fn seat(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _c: &crate::step_kinds::StepRunCtx) -> crate::step_kinds::SeatClaim {
            crate::step_kinds::SeatClaim::NoModel
        }
    }

    /// Why: #3158.
    #[test]
    #[serial_test::serial]
    fn a_dispatch_whose_phase_was_aborted_ends_its_run_aborted() {
        let _g = RunGuard::new();
        let registry = StepKindRegistry::new();
        registry.register(Arc::new(AbortedDispatchKind)).unwrap();
        let opts = test_opts("coder", "hi");
        let mission_id = opts.session.mission_id().unwrap().to_string();
        let err = dispatch_as_crew_of_one_with(opts, &registry, &|| Box::new(MockHost::new())).unwrap_err().to_string();
        assert!(err.contains("darkmux mission abort --phase"), "{err}");
        let envelope = lifecycle::load_envelope(&mission_id).unwrap().unwrap();
        assert_eq!((envelope.status, envelope.stop_reason.as_deref()), (MissionOutcomeStatus::Error, Some("darkmux mission abort --phase")));
    }

    /// Runs `during` as its work, then replies; its result is taken whatever landed meanwhile, as when an abort lands
    /// just after the step's last look for one.
    struct RepliesAnyway {
        during: fn(&Task),
        exit_code: i32,
    }

    impl crate::step_kinds::StepKind for RepliesAnyway {
        fn id(&self) -> &'static str {
            STEP_KIND
        }
        fn run(&self, _s: &Step, t: &Task, _i: &BTreeMap<String, String>, c: &crate::step_kinds::StepRunCtx) -> Result<StepOutcome> {
            (self.during)(t);
            let raw = RawDispatchOutcome {
                exit_code: self.exit_code,
                stdout: "reply".to_string(),
                stderr: String::new(),
                session_id: SessionId::run(c.run_id().clone()),
                execution_id: None,
                out_dir: None,
            };
            Ok(StepOutcome { output: serde_json::to_string(&raw)?, flow_records: Vec::new(), degraded: None })
        }
        fn seat(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _c: &crate::step_kinds::StepRunCtx) -> crate::step_kinds::SeatClaim {
            crate::step_kinds::SeatClaim::NoModel
        }
        fn result_outlives_abort(&self) -> bool {
            true
        }
    }

    fn dispatched(kind: RepliesAnyway) -> (Result<DispatchResult>, MissionEnvelope, PhaseStatus) {
        let registry = StepKindRegistry::new();
        registry.register(Arc::new(kind)).unwrap();
        let opts = test_opts("coder", "hi");
        let mission_id = opts.session.mission_id().unwrap().to_string();
        let result = dispatch_as_crew_of_one_with(opts, &registry, &|| Box::new(MockHost::new()));
        let phase = lifecycle::load_phase(&mission_id, &format!("{mission_id}-phase")).unwrap();
        (result, lifecycle::load_envelope(&mission_id).unwrap().unwrap(), phase.status)
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_dispatch_aborted_just_after_its_step_ended_still_ends_its_run_aborted() {
        let _g = RunGuard::new();
        let abort_phase: fn(&Task) = |t| drop(lifecycle::phase_abort(&t.phase_id).unwrap());
        for exit_code in [0, 1] {
            let (result, envelope, phase) = dispatched(RepliesAnyway { during: abort_phase, exit_code });
            let said = result.expect_err("the run was aborted").to_string();
            assert!(said.contains("interrupted by `darkmux mission abort --phase`"), "{said}");
            assert_eq!((envelope.status, envelope.stop_reason.as_deref()), (MissionOutcomeStatus::Error, Some("darkmux mission abort --phase")));
            assert_eq!(phase, PhaseStatus::Abandoned);
        }
        for (exit_code, phase_ends) in [(0, PhaseStatus::Complete), (1, PhaseStatus::Abandoned)] {
            let (result, envelope, phase) = dispatched(RepliesAnyway { during: |_| {}, exit_code });
            assert_eq!((result.unwrap().exit_code, envelope.stop_reason, phase), (exit_code, None, phase_ends));
        }
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_dispatch_and_an_abort_always_agree_on_which_of_them_ended_the_phase() {
        let _g = RunGuard::new();
        for n in 0..60 {
            let (mission_id, errored) = (format!("m-{n}"), n % 2 == 0);
            let opts = test_opts("coder", "hi");
            let (mission, phase, _, _) = build_graph(&opts, &mission_id);
            lifecycle::save_mission(&mission).unwrap();
            lifecycle::save_phase(&Phase { status: PhaseStatus::Running, ..phase.clone() }).unwrap();
            let both = std::sync::Barrier::new(2);
            let (aborted, stop) = std::thread::scope(|s| {
                let abort = s.spawn(|| {
                    both.wait();
                    lifecycle::phase_abort(&phase.id).is_ok()
                });
                both.wait();
                let stop = aborted_before_its_end(&mission_id, &phase.id, errored);
                (abort.join().unwrap(), stop)
            });
            assert_eq!(stop.is_some(), aborted, "run {n}: the abort took the phase: {aborted}, the dispatch saw {stop:?}");
        }
    }

    /// So that an abort waits for it, and leaves the envelope to it. Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_dispatch_holds_its_launch_lock_until_its_run_has_closed() {
        let _g = RunGuard::new();
        let state = |t: &Task| {
            let mission_id = t.phase_id.strip_suffix("-phase").unwrap();
            assert_eq!(lifecycle::launch_state(mission_id), lifecycle::LaunchState::Running);
        };
        let (result, envelope, _) = dispatched(RepliesAnyway { during: state, exit_code: 0 });
        assert_eq!(result.unwrap().stdout, "reply");
        assert_eq!(lifecycle::launch_state(&envelope.mission_id), lifecycle::LaunchState::Ended);
    }

    /// Stands in for `DispatchInternalStepKind` with no Docker or LM Studio: records each `(message, session_id)` and
    /// echoes a scripted outcome as if `preserve_dispatch_result` were set.
    struct FakeDispatchKind {
        exit_code: i32,
        stdout: String,
        stderr: String,
        should_err: bool,
        placement: Placement,
        calls: CallLog,
    }

    impl crate::step_kinds::StepKind for FakeDispatchKind {
        fn id(&self) -> &'static str {
            "dispatch.internal"
        }

        fn run(
            &self,
            step: &crate::types::Step,
            task: &crate::types::Task,
            _input: &BTreeMap<String, String>,
            _ctx: &crate::step_kinds::StepRunCtx,
        ) -> Result<StepOutcome> {
            let session_id =
                step.config.get("session_id").and_then(|v| v.as_str()).map(String::from);
            let message =
                step.config.get("message").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            self.calls.lock().unwrap().push((message.clone(), session_id.clone()));
            // (#2614) A second `resume_from` check, as the real `dispatch()` has, so a broken early gate still refuses but only
            // after the wave loads, and the ordering assertions go red.
            if let Some(resume_from) =
                step.config.get("resume_from").and_then(|v| v.as_str()).map(std::path::PathBuf::from)
            {
                let role_id = task.role_id.clone().or_else(|| {
                    step.config.get("role_id").and_then(|v| v.as_str()).map(String::from)
                });
                let role_id = role_id.ok_or_else(|| {
                    anyhow!(
                        "step `{}`: `dispatch.internal` requires task.role_id or config.role_id",
                        step.id
                    )
                })?;
                crate::dispatch_internal::validate_resume_checkpoint_content(&resume_from, &role_id)
                    .context("darkmux dispatch --resume-from")?;
            }
            if self.should_err && message == "refuse busy" {
                // As the real kind does with a refused dispatch (#3505).
                let refused = anyhow::Error::from(crate::engine_dispatch::EngineRefusal {
                    code: "busy",
                    message: "endpoint `tf` is serving `a` for a running dispatch; retry when it finishes".into(),
                    waiting_on: None,
                });
                crate::engine_dispatch::stash_refusal(&SessionId::parse(session_id.as_deref().unwrap_or_default())?, &refused);
                return Err(refused.context(format!("step `{}` dispatch.internal", step.id)));
            }
            if self.should_err {
                bail!("fake dispatch() failure — preflight/model resolution");
            }
            let payload = RawDispatchOutcome {
                exit_code: self.exit_code,
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
                session_id: SessionId::parse(&session_id.unwrap_or_default())?,
                execution_id: None,
                out_dir: None,
            };
            let output = serde_json::to_string(&payload).unwrap();
            Ok(StepOutcome { output, flow_records: Vec::new(), degraded: None })
        }

        /// (#2394) A local model seat, so this fixture is wave-planned like a real `dispatch.internal`.
        fn seat(
            &self,
            _step: &crate::types::Step,
            _task: &crate::types::Task,
            _input: &BTreeMap<String, String>,
            _ctx: &crate::step_kinds::StepRunCtx,
        ) -> crate::step_kinds::SeatClaim {
            crate::step_kinds::SeatClaim::LocalModel(self.placement.clone())
        }

        /// (#2614) Mirrors the real kind's `resume_precheck`; the trait default would no-op and prove nothing about order.
        fn resume_precheck(
            &self,
            step: &crate::types::Step,
            task: &crate::types::Task,
            _input: &BTreeMap<String, String>,
            _ctx: &crate::step_kinds::StepRunCtx,
        ) -> Result<()> {
            let Some(resume_from) =
                step.config.get("resume_from").and_then(|v| v.as_str()).map(std::path::PathBuf::from)
            else {
                return Ok(());
            };
            let role_id = task.role_id.clone().or_else(|| {
                step.config.get("role_id").and_then(|v| v.as_str()).map(String::from)
            });
            let role_id = role_id.ok_or_else(|| {
                anyhow!("step `{}`: `dispatch.internal` requires task.role_id or config.role_id", step.id)
            })?;
            crate::dispatch_internal::validate_resume_checkpoint_content(&resume_from, &role_id)
                .context("darkmux dispatch --resume-from")?;
            Ok(())
        }
    }

    fn placement() -> Placement {
        Placement {
            model_key: "test-model".to_string(),
            identifier: "darkmux:test-model".to_string(),
            min_ctx: 8192,
            seat: "dispatch".to_string(),
        }
    }

    fn test_registry(kind: FakeDispatchKind) -> StepKindRegistry {
        let registry = StepKindRegistry::new();
        registry.register(std::sync::Arc::new(kind)).unwrap();
        registry
    }

    // Not pure: `build_graph` shells out to `hostname(1)` once per process (#1810). These need no container or model.

    #[serial_test::serial]
    #[test]
    fn build_graph_is_one_phase_one_task_one_step() {
        let opts = test_opts("coder", "do the thing");
        let (mission, phase, task, step) = build_graph(&opts, "dispatch-coder-1-abc");

        assert_eq!(mission.phase_ids, vec![phase.id.clone()]);
        assert_eq!(phase.task_ids, vec![task.id.clone()]);
        assert_eq!(task.step_ids, vec![step.id.clone()]);
        assert!(task.depends_on.is_empty(), "a crew of one has no cross-task dependency");
        assert_eq!(mission.status, MissionStatus::Active);
        assert_eq!(phase.status, PhaseStatus::Planned);
        assert_eq!(step.status, NodeStatus::Planned);
        assert_eq!(step.kind, "dispatch.internal");
    }

    #[serial_test::serial]
    #[test]
    fn build_graph_sources_role_profile_workdir_image_from_the_task() {
        let mut opts = test_opts("coder", "hi");
        opts.profile_name = Some("balanced".to_string());
        opts.workdir = Some(std::path::PathBuf::from("/tmp/wt"));
        opts.image = Some("rust:slim".to_string());
        let (_, _, task, _) = build_graph(&opts, "dispatch-coder-1-abc");

        assert_eq!(task.role_id.as_deref(), Some("coder"));
        assert_eq!(task.profile_name.as_deref(), Some("balanced"));
        assert_eq!(task.workdir, Some(std::path::PathBuf::from("/tmp/wt")));
        assert_eq!(task.image.as_deref(), Some("rust:slim"));
    }

    /// (#2480) Rebuilds opts through the real `dispatch.internal` reconstruction, so a test-local re-read cannot satisfy it.
    fn rebuilt_opts(task: &crate::types::Task, step: &crate::types::Step) -> DispatchOpts {
        crate::step_kinds::builtins::dispatch_opts_for(step, task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .expect("reconstructing DispatchOpts from the crew-of-one step")
    }

    /// Why: #4045.
    #[serial_test::serial]
    #[test]
    fn a_run_whose_graph_failed_reads_aborted_only_when_a_signal_had_stopped_it() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        darkmux_types::interrupt::reset_for_test();
        let ended = |id: &str| {
            let (mission, phase, task, _) = build_graph(&test_opts("coder", "hi"), id);
            mint(&mission, &phase, &task, "coder").unwrap();
            reconcile_on_error(id, &phase.id, "no such step kind");
            (lifecycle::load_mission_by_id(id).unwrap().status, lifecycle::load_phase_by_id(&phase.id).unwrap().status)
        };
        assert_eq!(ended("dispatch-coder-1-failed"), (MissionStatus::Finalized, PhaseStatus::Abandoned));
        darkmux_types::interrupt::simulate_sigint_for_test();
        let stopped = ended("dispatch-coder-1-stopped");
        darkmux_types::interrupt::reset_for_test();
        assert_eq!(stopped, (MissionStatus::Aborted, PhaseStatus::Abandoned));
    }

    #[serial_test::serial]
    #[test]
    fn build_graph_step_config_carries_the_cli_flags() {
        // (#2718) Pins every darkmux write destination; without it a crew test run wrote into the operator's real tree.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let mut opts = test_opts("coder", "hello there");
        opts.timeout_seconds = 120;
        opts.skip_preflight = true;
        opts.json = false;
        opts.max_completion_tokens = Some(2048);
        let (_, _, task, step) = build_graph(&opts, "dispatch-coder-1-abc");

        assert_eq!(step.config["message"], "hello there");
        assert_eq!(step.config["timeout_seconds"], 120);
        assert_eq!(step.config["session_id"], opts.session.wire(), "the dispatch's own session, pinned");
        assert_eq!(step.config["skip_preflight"], true);
        assert_eq!(step.config["json"], false);
        assert_eq!(step.config["max_completion_tokens"], 2048);
        // (#1509) The load-bearing knob: only the crew-of-one graph sets it.
        assert_eq!(step.config["preserve_dispatch_result"], true);
        // (#2480) An omitted `--timeout` writes no key, so the standing inactivity budget survives.
        assert!(
            step.config.get("timeout_override_seconds").is_none(),
            "no key at all, not a null, when `--timeout` wasn't given: {:?}",
            step.config
        );
        assert_eq!(
            rebuilt_opts(&task, &step).timeout_override_seconds,
            None,
            "and the step kind's own reconstruction must agree it is absent — \
             an omitted flag must not become a 600s clamp"
        );
        opts.timeout_override_seconds = Some(45);
        let (_, _, task, step) = build_graph(&opts, "dispatch-coder-1-abc");
        assert_eq!(step.config["timeout_override_seconds"], 45);
        assert_eq!(
            rebuilt_opts(&task, &step).timeout_override_seconds,
            opts.timeout_override_seconds,
            "`--timeout` must survive the crew-of-one graph round trip — \
             the exact hop that made #2480's fix inert"
        );
        assert!(
            step.config.get("brief_refs").is_none(),
            "no key at all when no record was named: {:?}",
            step.config
        );
        opts.brief_refs = vec![
            crate::brief_refs::BriefRef::finding("sess-a/1"),
            crate::brief_refs::BriefRef::mod_("mod-1-aaa"),
        ];
        let (_, _, _, step) = build_graph(&opts, "dispatch-coder-1-abc");
        assert_eq!(
            step.config["brief_refs"],
            serde_json::json!([
                {"kind": "finding", "key": "sess-a/1"},
                {"kind": "mod", "key": "mod-1-aaa"},
            ]),
            "both kinds, in the order given"
        );
        let read: crate::step_config::DispatchInternalConfig =
            crate::step_config::load(&step, crate::step_config::ConfigKind::DispatchInternal).unwrap();
        assert_eq!(read.brief_refs.unwrap_or_default(), opts.brief_refs);
    }

    #[serial_test::serial]
    #[test]
    fn build_graph_carries_workspace_read_only_to_the_step_kind() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let mut opts = test_opts("coder", "hi");
        let (_, _, task, step) = build_graph(&opts, "dispatch-coder-1-abc");
        assert!(!rebuilt_opts(&task, &step).workspace_read_only, "off by default");

        opts.workspace_read_only = true;
        let (_, _, task, step) = build_graph(&opts, "dispatch-coder-1-abc");
        assert!(
            rebuilt_opts(&task, &step).workspace_read_only,
            "the flag must reach the DispatchOpts the step kind dispatches with"
        );
    }

    #[serial_test::serial]
    #[test]
    fn build_graph_carries_workdir_git_writable_to_the_step_kind() {
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let mut opts = test_opts("coder", "hi");
        let (_, _, task, step) = build_graph(&opts, "dispatch-coder-1-abc");
        let off = rebuilt_opts(&task, &step).workdir_git_writable;
        assert!(!off, "off by default");
        opts.workdir_git_writable = true;
        let (_, _, task, step) = build_graph(&opts, "dispatch-coder-1-abc");
        let on = rebuilt_opts(&task, &step).workdir_git_writable;
        assert!(on, "the opt-in reaches the step kind");
    }

    #[serial_test::serial]
    #[test]
    fn build_graph_omits_resume_from_by_default() {
        let opts = test_opts("coder", "hi");
        let (_, _, _, step) = build_graph(&opts, "dispatch-coder-1-abc");
        assert!(
            step.config.get("resume_from").is_none(),
            "no key at all, not a null, when `--resume-from` wasn't given: {:?}",
            step.config
        );
    }

    #[serial_test::serial]
    #[test]
    fn build_graph_step_config_carries_resume_from() {
        let mut opts = test_opts("coder", "hi");
        opts.resume_from = Some(std::path::PathBuf::from("/tmp/darkmux-out-coder-123456"));
        let (_, _, _, step) = build_graph(&opts, "dispatch-coder-1-abc");

        assert_eq!(step.config["resume_from"], "/tmp/darkmux-out-coder-123456");
    }

    /// (#2614) Through the real graph builder and the real registry, so a drift in the real kind's `resume_from` key or
    /// role resolution fails here while the raw-value test stays green.
    #[serial_test::serial]
    #[test]
    fn resume_precheck_refuses_through_the_real_graph_builder_and_the_real_registry() {
        // (#2718) Pins every darkmux write destination; without it a crew test run wrote into the operator's real tree.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let resume_from = tempfile::TempDir::new().unwrap(); // no checkpoint.json written
        let mut opts = test_opts("coder", "resume please");
        opts.resume_from = Some(resume_from.path().to_path_buf());
        let (_, _, task, step) = build_graph(&opts, "dispatch-coder-2-abc");

        let registry = StepKindRegistry::with_builtins();
        let kind = registry.get("dispatch.internal").expect("dispatch.internal is a Tier 1 builtin");
        let ctx = crate::step_kinds::StepRunCtx::new(
            crate::test_run(),
            None,
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );

        let err = kind
            .resume_precheck(&step, &task, &BTreeMap::new(), &ctx)
            .expect_err("a --resume-from with no checkpoint, wired through the real graph \
                         builder and resolved through the real registry, must refuse");
        let msg = format!("{err:#}");
        assert!(msg.contains("RESUME CHECKPOINT NOT FOUND"), "{msg}");
    }

    #[serial_test::serial]
    #[test]
    fn build_graph_carries_no_phase_id_key() {
        let opts = test_opts("coder", "hi");
        let (_, _, _, step) = build_graph(&opts, "dispatch-coder-1-abc");
        assert!(step.config.get("phase_id").is_none());
    }

    #[test]
    fn mint_dispatch_run_id_is_unique_and_charset_safe() {
        let a = mint_dispatch_run_id("coder");
        let b = mint_dispatch_run_id("coder");
        assert_ne!(a, b, "two mints must never collide");
        assert!(a.starts_with("dispatch-coder-"));
        assert!(
            a.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'),
            "minted id must satisfy the [a-z0-9_-] charset every persisted id uses: {a}"
        );
    }

    #[test]
    fn sanitize_role_slug_replaces_unsafe_chars() {
        assert_eq!(sanitize_role_slug("pr-reviewer"), "pr-reviewer");
        assert_eq!(sanitize_role_slug("Weird Role!"), "-eird--ole-");
        assert_eq!(sanitize_role_slug(""), "role");
    }

    // Fake `dispatch.internal`, so no Docker or LM Studio; `mock_dispatch_proof.rs` covers the real liveness bookends.

    #[test]
    #[serial_test::serial]
    fn unminted_mission_id_refuses_a_non_mission_run_and_an_existing_mission() {
        let _guard = RunGuard::new();
        let lab = SessionId::adhoc(RunId::lab("lab-1").unwrap(), "coder", "n1");
        let err = unminted_mission_id(&lab).expect_err("a lab run is not a mission to mint");
        assert!(format!("{err}").contains("runs in a mission's own run"), "{err}");

        let session = dispatch_session("coder", None);
        let mid = unminted_mission_id(&session).expect("a freshly minted run has no mission on disk");
        assert_eq!(Some(mid.as_str()), session.mission_id());

        let path = lifecycle::mission_path(&mid);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}").unwrap();
        let err = unminted_mission_id(&session).expect_err("an existing mission is never re-minted");
        assert!(format!("{err}").contains("already exists on disk"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn a_bad_enum_value_refuses_before_minting_or_touching_the_host() {
        let _guard = RunGuard::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: calls.clone(),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };
        let prev = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        unsafe { std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "seroius") };
        let result = dispatch_as_crew_of_one_with(test_opts("coder", "x"), &registry, &host_factory);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
        }
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("dispatch: refusing to start: bad config"), "{msg}");
        assert!(host.lock().unwrap().ops.is_empty(), "host touched before the refusal");
        assert!(calls.lock().unwrap().is_empty(), "the step ran");
        let missions_dir = crate::loader::missions_dir();
        let minted = std::fs::read_dir(&missions_dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(minted, 0, "a mission was minted before the refusal");
    }

    #[test]
    #[serial_test::serial]
    fn a_bad_budget_in_the_commands_profiles_file_refuses_before_minting() {
        let _guard = RunGuard::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: calls.clone(),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };
        let dir = tempfile::TempDir::new().unwrap();
        let pf = dir.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":4096}]}},
                "endpoints":{"azure":{"url":"https://h.example/v1",
                    "limits":{"policy":"wait","window":{"period":"1d","tokns":10}}}}}"#,
        )
        .unwrap();
        let mut opts = test_opts("coder", "x");
        opts.config_path = Some(pf.to_string_lossy().to_string());
        let result = dispatch_as_crew_of_one_with(opts, &registry, &host_factory);
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("dispatch: refusing to start: bad config"), "{msg}");
        assert!(msg.contains("endpoints.azure.limits") && msg.contains("tokns"), "{msg}");
        assert!(host.lock().unwrap().ops.is_empty(), "host touched before the refusal");
        assert!(calls.lock().unwrap().is_empty(), "the step ran");
        let minted = std::fs::read_dir(crate::loader::missions_dir()).map(|d| d.count()).unwrap_or(0);
        assert_eq!(minted, 0, "a mission was minted before the refusal");
    }

    #[test]
    #[serial_test::serial]
    fn a_crew_of_one_dispatch_holds_the_registrys_standing_utility_resident() {
        use darkmux_gestalt::mock::HostOp;
        let _guard = RunGuard::new();
        let dir = tempfile::TempDir::new().unwrap();
        let mut unloads = Vec::new();
        for (name, internal) in [
            ("with", r#","internal":{"utility":{"id":"util-4b","n_ctx":32000}}"#),
            ("without", ""),
        ] {
            let pf = dir.path().join(format!("{name}.json"));
            std::fs::write(&pf, format!(r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":4096}}]}}}}{internal}}}"#)).unwrap();
            let kind = FakeDispatchKind {
                exit_code: 0,
                stdout: "ok".to_string(),
                stderr: String::new(),
                should_err: false,
                placement: placement(),
                calls: Arc::new(Mutex::new(Vec::new())),
            };
            let registry = test_registry(kind);
            let host = Arc::new(Mutex::new(
                MockHost::new()
                    .resident("darkmux:util-4b", "util-4b", 32_000, Some(1_000))
                    .cataloged("test-model", 5_000_000_000),
            ));
            let host_for_factory = host.clone();
            let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
                Box::new(SharedMockHost(host_for_factory.clone()))
            };
            let mut opts = test_opts("coder", "x");
            opts.config_path = Some(pf.to_string_lossy().to_string());
            dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap();
            let evicted = host
                .lock()
                .unwrap()
                .ops
                .iter()
                .any(|op| matches!(op, HostOp::Unload { identifier } if identifier == "darkmux:util-4b"));
            unloads.push((name, evicted));
        }
        assert_eq!(unloads, vec![("with", false), ("without", true)]);
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_mints_a_first_class_run_with_one_phase_task_step() {
        let _guard = RunGuard::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: r#"{"result":"stop"}"#.to_string(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: calls.clone(),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        let opts = test_opts("coder", "build the thing");
        let result = dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap();

        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, r#"{"result":"stop"}"#);

        let missions_dir = crate::loader::missions_dir();
        let entries: Vec<_> = std::fs::read_dir(&missions_dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "exactly one mission dir minted");
        let mission_id = entries[0].as_ref().unwrap().file_name().to_string_lossy().to_string();
        assert_eq!(result.session_id.mission_id(), Some(mission_id.as_str()), "the session names the crew-of-one run");

        let mission = crate::lifecycle::load_mission_by_id(&mission_id).unwrap();
        assert_eq!(mission.phase_ids.len(), 1);
        assert_eq!(mission.status, MissionStatus::Finalized);

        let phase_id = &mission.phase_ids[0];
        let tasks = crate::lifecycle::load_tasks_for_phase(&mission_id, phase_id).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].step_ids.len(), 1);

        let steps = crate::lifecycle::load_steps_for_phase(&mission_id, phase_id).unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].status, NodeStatus::Complete);

        assert_eq!(calls.lock().unwrap().len(), 1, "the fake kind ran exactly once");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_writes_a_residency_lease_via_ensure_wave_loaded() {
        let guard = RunGuard::new();
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: "ok".to_string(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        let opts = test_opts("coder", "build the thing");
        dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap();

        // (#1487) The lease drops before this returns; one `Load` op proves `ensure_wave_loaded` ran, and it always writes
        // the lease first.
        let ops = host.lock().unwrap().ops.clone();
        let loads: Vec<_> = ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::Load { .. }))
            .collect();
        assert_eq!(loads.len(), 1, "exactly one load — ensure_wave_loaded ran, and only once: {ops:?}");
        match &loads[0] {
            darkmux_gestalt::mock::HostOp::Load { model_key, identifier, min_ctx } => {
                assert_eq!(model_key, "test-model");
                assert_eq!(identifier, "darkmux:test-model");
                assert_eq!(*min_ctx, 8192);
            }
            _ => unreachable!(),
        }
        let _ = guard.home_path(); // keep the tempdir alive through the assertions above
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_preserves_nonzero_exit_as_data_not_a_rust_error() {
        let _guard = RunGuard::new();
        let kind = FakeDispatchKind {
            exit_code: 2,
            stdout: "partial output".to_string(),
            stderr: "some warning on stderr".to_string(),
            should_err: false,
            placement: placement(),
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        let opts = test_opts("coder", "build the thing");
        let result = dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap();
        assert_eq!(result.exit_code, 2);
        assert_eq!(result.stdout, "partial output");
        assert_eq!(result.stderr, "some warning on stderr");
    }

    #[test]
    #[serial_test::serial]
    fn a_dispatch_runs_envelope_carries_the_outcome_its_executions_terminal_records() {
        fn envelope_after(exit_code: i32) -> MissionOutcomeStatus {
            let _guard = RunGuard::new();
            let kind = FakeDispatchKind {
                exit_code,
                stdout: "partial output".to_string(),
                stderr: String::new(),
                should_err: false,
                placement: placement(),
                calls: Arc::new(Mutex::new(Vec::new())),
            };
            let registry = test_registry(kind);
            let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
            let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> { Box::new(SharedMockHost(host.clone())) };
            let result = dispatch_as_crew_of_one_with(test_opts("coder", "build the thing"), &registry, &host_factory).unwrap();
            assert_eq!(result.exit_code, exit_code, "a non-zero exit stays data on the result");
            let mission_id = std::fs::read_dir(crate::loader::missions_dir()).unwrap().next().unwrap().unwrap().file_name();
            crate::lifecycle::load_envelope(&mission_id.to_string_lossy()).unwrap().expect("envelope persisted").status
        }
        use darkmux_flow::payload::ResultClass;
        assert_eq!(ResultClass::of_exit(2), ResultClass::Error);
        assert_eq!(
            envelope_after(2),
            MissionOutcomeStatus::Error,
            "the run's envelope reads the outcome its execution's terminal records, not a second decision"
        );
        assert_eq!(ResultClass::of_exit(0), ResultClass::Ok);
        assert_eq!(envelope_after(0), MissionOutcomeStatus::Clean);
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_propagates_a_hard_dispatch_error() {
        let _guard = RunGuard::new();
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            should_err: true,
            placement: placement(),
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        let opts = test_opts("coder", "build the thing");
        let err = dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap_err();
        assert!(err.to_string().contains("fake dispatch() failure"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn a_refused_crew_of_one_dispatch_carries_its_refusal_code() {
        let _guard = RunGuard::new();
        let run = |message: &str| {
            let kind = FakeDispatchKind {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
                should_err: true,
                placement: placement(),
                calls: Arc::new(Mutex::new(Vec::new())),
            };
            let registry = test_registry(kind);
            let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
            let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> { Box::new(SharedMockHost(host.clone())) };
            let opts = test_opts("coder", message);
            let session = opts.session.clone();
            (dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap_err(), session)
        };
        let (err, session) = run("refuse busy");
        assert_eq!(crate::engine_dispatch::refusal_code(&err), Some("busy"), "{err:#}");
        assert!(format!("{err:#}").contains("retry when it finishes [busy]"), "{err:#}");
        assert_eq!(crate::engine_dispatch::take_refusal(&session), None, "the run took its code");
        let (plain, _) = run("build the thing");
        assert_eq!(crate::engine_dispatch::refusal_code(&plain), None, "{plain:#}");
    }

    #[test]
    #[serial_test::serial]
    fn a_refused_wave_reaches_the_crew_of_one_run_with_its_code() {
        let _guard = RunGuard::new();
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let calls = kind.calls.clone();
        let registry = test_registry(kind);
        let host_factory = || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(MockHost::new().resident("darkmux:test-model", "test-model", 1_000, Some(1_000)))
        };
        let other = darkmux_types::residency_lease::LeaseGuard::acquire();
        other.write(&["darkmux:test-model".to_string()]).unwrap();
        other.mark_loaded(&["darkmux:test-model".to_string()]).unwrap();
        let opts = test_opts("coder", "build the thing");
        let session = opts.session.clone();
        let err = dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap_err();
        drop(other);
        assert_eq!(crate::engine_dispatch::refusal_code(&err), Some("busy"), "{err:#}");
        assert!(calls.lock().unwrap().is_empty(), "the step never ran");
        assert_eq!(crate::engine_dispatch::take_refusal(&session), None, "the run took its code");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_hard_error_writes_an_honest_terminal_record() {
        let _guard = RunGuard::new();
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            should_err: true,
            placement: placement(),
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        let opts = test_opts("coder", "build the thing");
        assert!(dispatch_as_crew_of_one_with(opts, &registry, &host_factory).is_err());

        let missions_dir = crate::loader::missions_dir();
        let entries: Vec<_> = std::fs::read_dir(&missions_dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "exactly one mission dir minted");
        let mission_id = entries[0].as_ref().unwrap().file_name().to_string_lossy().to_string();

        let mission = crate::lifecycle::load_mission_by_id(&mission_id).unwrap();
        assert_eq!(
            mission.status,
            MissionStatus::Finalized,
            "a hard dispatch error still reaches a terminal mission status, never left Active"
        );

        let phase_id = &mission.phase_ids[0];
        let phase = crate::lifecycle::load_phase_by_id(phase_id).unwrap();
        assert_eq!(
            phase.status,
            PhaseStatus::Abandoned,
            "a hard dispatch error must Abandon the phase, never Complete it — a Complete phase \
             over an Error step reads as success to mission status/debrief/the /runs aggregator"
        );

        let envelope = crate::lifecycle::load_envelope(&mission_id).unwrap().expect("envelope persisted");
        assert_eq!(
            envelope.status,
            MissionOutcomeStatus::Error,
            "the envelope must record Error, not Degraded/Clean, for a hard dispatch() failure"
        );
        assert!(
            envelope.outcome.is_none(),
            "crew-of-one has no RunOutcome producer yet; a non-None outcome here would be unintentional"
        );
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_honors_an_explicit_session_id() {
        let _guard = RunGuard::new();
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: "ok".to_string(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        let mut opts = test_opts("coder", "build the thing");
        opts.session = dispatch_session("coder", Some("operator-pinned-session".to_string()));
        let pinned = opts.session.clone();
        let result = dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap();
        assert_eq!(result.session_id, pinned);
    }


    /// Mirrors `dispatch_internal_tests::sample_checkpoint_json_for_role`; a three-field literal is not worth sharing.
    fn valid_checkpoint_json(role_id: &str) -> String {
        serde_json::json!({
            "schema_version": 3,
            "role_id": role_id,
            "messages": [],
        })
        .to_string()
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_refuses_a_bad_resume_from_before_the_wave_loads_anything() {
        let _guard = RunGuard::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: r#"{"result":"stop"}"#.to_string(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: calls.clone(),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        // Canonicalized so `validate_workdir`'s symlink check has nothing to
        // object to (macOS puts TempDirs under /var, a firmlink).
        let workdir = TempDir::new().unwrap();
        let workdir_path = workdir.path().canonicalize().unwrap();
        let resume_from = TempDir::new().unwrap(); // no checkpoint.json written

        let mut opts = test_opts("coder", "probe");
        opts.resume_from = Some(resume_from.path().to_path_buf());
        opts.workdir = Some(workdir_path);

        let err = dispatch_as_crew_of_one_with(opts, &registry, &host_factory)
            .expect_err("a --resume-from with no checkpoint must refuse");
        let msg = format!("{err:#}");

        assert!(msg.contains("RESUME CHECKPOINT NOT FOUND"), "{msg}");
        assert!(msg.contains("darkmux dispatch --resume-from"), "{msg}");
        assert!(!msg.contains("could not load"), "must not read as a model-load failure: {msg}");
        assert!(!msg.contains("for this wave"), "must not read as a model-load failure: {msg}");

        // (#2585) Ordering, not just refusal: zero host ops, and the step never ran.
        let ops = host.lock().unwrap().ops.clone();
        assert!(ops.is_empty(), "no residency action of any kind before the refusal: {ops:?}");
        assert!(calls.lock().unwrap().is_empty(), "the step's own run() must never be reached");

        // (#2614) Decided: a refused resume is visible, a minted mission Abandoned naming the checkpoint failure.
        let missions_dir = crate::loader::missions_dir();
        let entries: Vec<_> = std::fs::read_dir(&missions_dir)
            .map(|rd| rd.collect::<Result<Vec<_>, _>>().unwrap())
            .unwrap_or_default();
        assert_eq!(entries.len(), 1, "the refused resume's mission IS minted (visible), unlike #2585's original hoist");
        let mission_id = entries[0].file_name().to_string_lossy().to_string();
        let mission = crate::lifecycle::load_mission_by_id(&mission_id)
            .expect("the minted mission.json must still be readable");
        // `finalize` always drives the mission to `Finalized`; `Active` would mean the run never reached a terminal.
        assert_eq!(
            mission.status,
            MissionStatus::Finalized,
            "a resume refused by the scheduler's precheck must reach a terminal status, not linger Active"
        );
        let phase = crate::lifecycle::load_phase_by_id(&mission.phase_ids[0])
            .expect("the minted phase.json must still be readable");
        assert_eq!(
            phase.status,
            PhaseStatus::Abandoned,
            "the refused step's phase must read as Abandoned (failed), not Complete"
        );
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_resumes_normally_when_the_checkpoint_is_valid() {
        let _guard = RunGuard::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: r#"{"result":"stop"}"#.to_string(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: calls.clone(),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        let workdir = TempDir::new().unwrap();
        let workdir_path = workdir.path().canonicalize().unwrap();
        let resume_from = TempDir::new().unwrap();
        std::fs::write(
            resume_from.path().join(crate::dispatch_internal::CHECKPOINT_FILENAME),
            valid_checkpoint_json("coder"),
        )
        .unwrap();
        crate::dispatch_internal::write_resume_origin_meta(resume_from.path(), &workdir_path, false, None, &darkmux_types::execution_id::ExecutionId::mint(), Some(darkmux_sandbox::BackendKind::Docker));

        let mut opts = test_opts("coder", "resume please");
        opts.resume_from = Some(resume_from.path().to_path_buf());
        opts.workdir = Some(workdir_path);

        let result = dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(calls.lock().unwrap().len(), 1, "the step ran exactly once");

        let ops = host.lock().unwrap().ops.clone();
        let loads: Vec<_> = ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::Load { .. }))
            .collect();
        assert_eq!(loads.len(), 1, "the legitimate resume still loads the model exactly once: {ops:?}");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_as_crew_of_one_refuses_a_bad_workdir_before_the_wave_loads_anything() {
        let _guard = RunGuard::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let kind = FakeDispatchKind {
            exit_code: 0,
            stdout: r#"{"result":"stop"}"#.to_string(),
            stderr: String::new(),
            should_err: false,
            placement: placement(),
            calls: calls.clone(),
        };
        let registry = test_registry(kind);
        let host = Arc::new(Mutex::new(MockHost::new().cataloged("test-model", 5_000_000_000)));
        let host_for_factory = host.clone();
        let host_factory = move || -> Box<dyn darkmux_gestalt::ModelHost> {
            Box::new(SharedMockHost(host_for_factory.clone()))
        };

        let missing = TempDir::new().unwrap();
        let workdir_path = missing.path().join("does-not-exist");

        let mut opts = test_opts("coder", "probe");
        opts.workdir = Some(workdir_path);

        let err = dispatch_as_crew_of_one_with(opts, &registry, &host_factory)
            .expect_err("a --workdir that does not exist must refuse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("workdir path does not exist or cannot be resolved"),
            "must name the real `validate_workdir` failure: {msg}"
        );

        let ops = host.lock().unwrap().ops.clone();
        assert!(ops.is_empty(), "no residency action of any kind before the refusal: {ops:?}");
        assert!(calls.lock().unwrap().is_empty(), "the step's own run() must never be reached");

        // (#2614) Unlike the checkpoint gate, a bad `--workdir` mints nothing at all.
        let missions_dir = crate::loader::missions_dir();
        let entries: Vec<_> =
            std::fs::read_dir(&missions_dir).map(|rd| rd.collect::<Vec<_>>()).unwrap_or_default();
        assert!(entries.is_empty(), "a pre-mint hoist refusal must mint nothing");
    }
}
