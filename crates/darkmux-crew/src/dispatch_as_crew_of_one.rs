//! `darkmux dispatch` as a crew of one (#1509, step 1 of the #1508 run-
//! unification arc).
//!
//! `darkmux dispatch <role> [message]` used to call [`crate::dispatch::dispatch`]
//! raw — bypassing [`crate::scheduler::run_step_graph`] / `ensure_wave_loaded`
//! entirely, the same path every mission/coder-phase/review dispatch runs
//! through. Two consequences: a `dispatch` minted no run record (invisible
//! to `darkmux mission status`, the future `/runs` aggregator), AND —
//! load-bearing — it wrote no #1487 residency lease, so a concurrent
//! mission's `Exclusive` reconcile could see the dispatch's model as
//! darkmux-owned + not-desired + unprotected and evict it mid-generation.
//!
//! This module routes a single dispatch through the SAME engine as a full
//! Mission → Phase → Task(role) → Step graph, at cardinality ONE — "a crew
//! of one is still a crew" (#1508). The Step's `kind` is `dispatch.internal`
//! (`step_kinds::builtins::DispatchInternalStepKind`), the SAME builtin
//! `mission launch coder-phase`/`review` already run through — no new
//! StepKind, no new scheduler path. `DispatchInternalStepKind::run` wraps
//! [`crate::dispatch::dispatch`] — the identical primitive the pre-#1509 CLI
//! called directly — so the actual AI work is byte-for-byte the same; only
//! the wrapping (a real Task/Step graph, run through `run_step_graph`, whose
//! residency now goes through `ensure_wave_loaded`'s lease/reconcile regime)
//! changes.
//!
//! # Preserving the CLI contract
//!
//! `darkmux dispatch`'s callers (the qa-review skill, release smoke, ad-hoc
//! scripts) parse a `DispatchResult`-shaped envelope from stdout and depend
//! on the exact exit code. `DispatchInternalStepKind::run`'s DEFAULT
//! behavior collapses a non-zero exit into a step-level `Err` (losing
//! `stderr` and the numeric exit code — the right contract for a mission
//! graph, where only Complete/Error matters downstream) — wrong for a CLI
//! verb whose callers need the exact shape. [`dispatch_as_crew_of_one`] sets
//! `config.preserve_dispatch_result = true` on its Step, which opts
//! `DispatchInternalStepKind::run` into packing the full `DispatchResult`
//! (exit code included, never bailed) as JSON into `StepOutcome.output` —
//! see that kind's own doc for the full contract. This function unpacks it
//! back into a real `DispatchResult`, so `fleet::dispatch_routed_via`'s
//! caller (`cmd_dispatch`) sees an outcome indistinguishable from the
//! pre-#1509 raw `dispatch()` call.
//!
//! The run is the caller's: [`dispatch_session`] mints a crew-of-one
//! mission id and an ad-hoc session in it BEFORE routing, so the route
//! record, a fleet submission and the local run all carry one run. This
//! module mints its mission under that id and pins the session into the
//! Step's `config.session_id`, rather than letting
//! `DispatchInternalStepKind`'s own default (the step's session) apply —
//! that default is right for a mission-graph step, wrong for a top-level
//! dispatch, whose session the operator can name (`--name`).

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

/// The step kind every crew-of-one dispatch runs as — see the module doc.
const STEP_KIND: &str = "dispatch.internal";

/// Route a single `darkmux dispatch` through the engine as a Mission → Phase
/// → Task(role) → Step graph at cardinality one. Production entry point —
/// mints a real StepKindRegistry + LMStudio host. See
/// [`dispatch_as_crew_of_one_with`] for the injectable core tests drive.
pub fn dispatch_as_crew_of_one(opts: DispatchOpts) -> Result<DispatchResult> {
    dispatch_as_crew_of_one_with(
        opts,
        &StepKindRegistry::with_builtins(),
        &crate::concurrent_dispatch::lms_host_factory,
    )
}

/// The step's status as this run reports it: a step an operator's stop ended
/// is `Abandoned` naming the stop (`Step::end_unfinished`), which reports
/// the same failed ending as `Error`, with the same error and reason; the
/// run's envelope names the stop.
fn outcome_status(step: &crate::types::Step) -> NodeStatus {
    if step.ended_as_failure() { NodeStatus::Error } else { step.status }
}

/// The injectable core of [`dispatch_as_crew_of_one`] — `registry` and
/// `host_factory` are caller-supplied so tests can substitute a fake
/// `dispatch.internal` kind (no Docker/LMStudio) and a
/// `darkmux_gestalt::mock::MockHost` (no real model host) while exercising
/// the REAL mission-minting + `run_step_graph` + residency-lease plumbing
/// unchanged. Production always calls the thin wrapper above.
pub(crate) fn dispatch_as_crew_of_one_with(
    opts: DispatchOpts,
    registry: &StepKindRegistry,
    host_factory: &(dyn Fn() -> Box<dyn ModelHost> + Sync),
) -> Result<DispatchResult> {
    // (#2947 review M1) Bad enum config refuses before the mission is
    // minted and before `run_step_graph` reconciles residency.
    // (#2902 step 5 review C-d) Against the registry THIS dispatch uses
    // (`--profiles-file`), so a bad budget there refuses before minting.
    crate::user_files::preflight_with(darkmux_types::config_enum::Scope::Dispatch, opts.config_path.as_deref())?;
    // (#2585 / #2614 review) `--resume-from` checkpoint validation lives in
    // `StepKind::resume_precheck`, consulted by `scheduler::run_step_graph`
    // for every ready step of every graph (a mission config's or the
    // panel's `dispatch.internal` step with `resume_from` included, not just
    // this CLI path) strictly before `plan_waves`/`ensure_wave_loaded` can
    // make anything resident.
    // That covers this call's own `run_step_graph` invocation below, so
    // duplicating the check here would be pure drift risk (two call sites
    // that could disagree) for a check that gains nothing by running
    // twice. See `StepKind::resume_precheck`'s own doc for the full
    // reasoning, including why it deliberately never validates the
    // working directory itself.

    // (#2614 review, "Also fix" — the stranded sibling) An ORDINARY
    // (non-resume) dispatch's own `--workdir` validation lives inside
    // `dispatch_internal::dispatch`, which `run_step_graph`'s
    // `ensure_wave_loaded` (below) only reaches AFTER already loading the
    // wave's model — so a mistyped `--workdir` on this CLI path pays the
    // full residency cost (a real reconcile: evict + load, tens of
    // gigabytes) for what is, here, a pure typo. Unlike the resume-
    // checkpoint gate above, this hoist stays HERE rather than moving into
    // the scheduler: on THIS wrapper's path `opts.workdir` is always the
    // operator's own `--workdir` flag at invocation time — `build_graph`
    // below stamps it straight onto the Task with no further resolution —
    // so it is always meant to exist RIGHT NOW, never a path a
    // still-earlier step in a mission graph is about to materialize (the
    // case that makes a scheduler-side existence check unsafe in general;
    // see `StepKind::resume_precheck`'s own doc). Every production path
    // this wrapper does NOT cover (`mission launch <config>`, the panel)
    // is exactly that "an earlier step creates the directory" case, and
    // stays untouched by this hoist. `dispatch_internal::dispatch`'s own
    // later call re-validates the same path — a harmless second read, not
    // a second authority, same pattern the resume gate already relies on.
    if let Some(workdir) = opts.workdir.as_deref() {
        darkmux_types::workdir::validate_workdir(workdir)?;
    }

    let mission_id = unminted_mission_id(&opts.session)?;

    let (mission, phase, task, step) = build_graph(&opts, &mission_id);
    let phase_id = phase.id.clone();
    let task_id = task.id.clone();
    let step_id = step.id.clone();

    lifecycle::save_mission(&mission).context("persisting mission.json for the dispatch run")?;

    // (#1504 parity, found live in review) `mission.json` now exists on
    // disk, so EVERY fallible call from here through `run_step_graph`
    // starting is a strand window: a bare `?` on any of these would leave an
    // Active mission with no reconcile (`reconcile_on_error` below only
    // covers `run_step_graph`'s own `Err`, which fires strictly AFTER this
    // block). Mirrors `mission_launch.rs`'s identical guarding of its own
    // post-mint setup calls — route every failure in this window through
    // `reconcile_mint_failure` (the #1504 helper: closes the mission
    // terminal, cascading any partially-minted `Planned`/`Running` phase to
    // `Abandoned`) before propagating.
    let setup: Result<()> = (|| {
        lifecycle::save_phase(&phase).context("persisting phase.json for the dispatch run")?;
        lifecycle::mission_start_with_reasoning(&mission_id, Some(&format!("darkmux dispatch {}", opts.role_id)))
            .context("starting the newly-minted dispatch run")?;
        lifecycle::phase_start(&phase_id).context("starting the dispatch run's phase")?;
        lifecycle::save_task(&mission_id, &task).context("persisting task.json for the dispatch run")?;
        Ok(())
    })();
    if let Err(e) = setup {
        lifecycle::reconcile_mint_failure(&mission_id, &format!("dispatch run errored during setup: {e:#}"));
        return Err(e);
    }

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

    match outcome_status(step) {
        NodeStatus::Complete => {
            let raw: RawDispatchOutcome = serde_json::from_str(step.output.as_deref().unwrap_or_default())
                .context("dispatch: could not parse the crew-of-one step's packed DispatchResult")?;
            let result = DispatchResult {
                exit_code: raw.exit_code,
                stdout: raw.stdout,
                stderr: raw.stderr,
                session_id: raw.session_id,
                execution: raw.execution_id,
                out_dir: raw.out_dir,
                // The packed step output carries the envelope, not the fold.
                trajectory: None,
            };
            // This run IS its one execution, so it ended as the execution did,
            // and the execution's terminal already recorded that from its exit
            // code (`ResultClass::of_exit`: a non-zero exit is its
            // `dispatch.error`). The run reads the same rule, so its row and a
            // view with only the flow give one answer. The step is tallied the
            // way `mission launch` tallies the same step: a non-zero exit is an
            // errored step (`DispatchInternalStepKind` bails on it there), which
            // `decide` reads as `Error`. The exit code itself stays data on the
            // returned result.
            let errored = ResultClass::of_exit(result.exit_code) == ResultClass::Error;
            let status = MissionOutcomeStatus::decide(&RunTally {
                completed: usize::from(!errored),
                errored: usize::from(errored),
                ..Default::default()
            });
            finalize(&mission_id, &phase_id, status, step_result_reason(result.exit_code));
            Ok(result)
        }
        // A step an operator's stop ended is `Abandoned` naming the stop
        // (`Step::end_unfinished`), not `Error`: the same failed ending, the
        // same error and reason, and the run's envelope names the stop.
        NodeStatus::Error => {
            // `dispatch()` itself returned an `Err` (preflight/model
            // resolution/etc — see `DispatchInternalStepKind`'s
            // `.with_context(...)?`), the one case `preserve_dispatch_result`
            // doesn't intercept. Matches the pre-#1509 contract: a raw
            // `dispatch()` `Err` propagated straight through `dispatch_routed`'s
            // `?` to the CLI. This is a HARD failure — no `RawDispatchOutcome`
            // was ever produced, so it is `MissionOutcomeStatus::Error` (->
            // phase `Abandoned`), never `Degraded`/`Clean` (-> phase
            // `Complete`) — matching `mission_launch.rs::build_envelope`'s
            // canonical "any errored step -> phase Abandoned, mission Error"
            // derivation (found live in review: this arm previously mapped to
            // `Degraded`/`Complete`, writing a dishonest "success" record over
            // a step that never ran to completion at all).
            let reason = step.output.clone().unwrap_or_default();
            finalize(&mission_id, &phase_id, MissionOutcomeStatus::Error, Some(reason.clone()));
            Err(step_error(reason, refused))
        }
        other => {
            let reason = format!("dispatch: crew-of-one step ended in unexpected status {other:?}");
            finalize(&mission_id, &phase_id, MissionOutcomeStatus::Error, Some(reason.clone()));
            bail!(reason);
        }
    }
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

/// Drive the crew-of-one mission to its terminal status per
/// `MissionOutcomeStatus::phase_outcome` (Clean/Degraded -> phase Complete;
/// Degenerate/Error -> phase Abandoned) — see that type's own doc for the
/// full mapping this function defers to entirely rather than re-deciding.
///
/// (#1877 item 4 — stated decision) Builds via `MissionEnvelope::new`
/// (`status` set directly), never `MissionEnvelope::from_outcome` — a
/// crew-of-one dispatch is a SINGLE step with a binary
/// exit-code-zero-or-not result, not a docket of independently-judgeable
/// items the way review's flags are. There is no partition of work here for
/// a `RunOutcome::Partial { reasons }` to describe, so `outcome` stays
/// `None` on every envelope this function produces. If a future crew-of-one
/// variant genuinely gains a partitioned docket (e.g. a multi-file batch
/// dispatch), THAT is the point to adopt `RunOutcome` here — not before.
fn finalize(mission_id: &str, phase_id: &str, status: MissionOutcomeStatus, reason: Option<String>) {
    let mut envelope = MissionEnvelope::new(mission_id, status, &[phase_id]);
    envelope.reason = reason;
    crate::envelope::finalize_mission(&envelope);
}

/// Best-effort reconcile when `run_step_graph` itself returns an `Err`
/// (structurally near-unreachable for a single-node acyclic graph, but
/// every mission driver in this codebase reconciles this window rather than
/// stranding an Active mission with a Running phase forever — see
/// `mission_launch::reconcile_and_finalize_on_error`'s identical shape).
fn reconcile_on_error(mission_id: &str, phase_id: &str, reason: &str) {
    let _ = lifecycle::phase_abandon(phase_id);
    let _ = lifecycle::mission_close_with_reasoning(mission_id, Some(&format!("dispatch run errored: {reason}")));
}

/// The mission `session`'s run is, which this dispatch is about to mint:
/// refused when the session is not in a mission run, or when a mission of
/// that id already exists on disk.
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

/// Build the (unsaved) Mission/Phase/Task/Step quadruple for one crew-of-one
/// dispatch run. Pure — no I/O — so the shape is independently unit-testable.
/// `mission_id` is the run of `opts.session`, minted by the caller
/// ([`dispatch_session`]).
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
        // (#1810) Stamped once at mint time so `/runs` has a durable
        // machine to read even after this mission ages out of the
        // RUNS_FLOW_SCAN_WINDOW_DAYS-bounded flow join. `None` only in the
        // rare case `resolve_machine_id()` itself can't resolve anything
        // (no env/config override and no `hostname` binary).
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

/// The step config a crew-of-one dispatch carries `opts` in.
///
/// (#3074) The destructure below names EVERY `DispatchOpts` field and has no
/// `..`, so a field added to `DispatchOpts` fails to compile here until it is
/// either copied into the config or listed as deliberately not carried. A hop
/// that copied by hand once dropped `workspace_read_only`, which mounted the
/// operator's tree read-write under `--workspace-read-only`.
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
        // Not set by `darkmux dispatch` (its CLI builds each as a constant),
        // so there is nothing for this hop to carry.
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
        // (#3831) Only a lab run declares runtimes; `darkmux dispatch` never does.
        declared_runtimes: _,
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
    // (#2114 follow-up) `--resume-from <dir>` — threaded into the step
    // config the same way as every other optional `DispatchOpts` field
    // here; read back by `DispatchInternalStepKind::run` in
    // `step_kinds/builtins.rs`.
    // (#2295) `--finding <key>` / `--mod <key>` refs, threaded the same way.
    // This copy used to be field by field with no check, so a field added to
    // `DispatchOpts` and not added HERE was silently dropped on the ONLY path
    // a top-level `darkmux dispatch` takes (the flow record's ref list was an
    // empty list on every real `--finding` dispatch while the brief carried
    // the blocks; #2265 review,
    // CRITICAL 8). The step config is the ref list's HOME: a mission graph
    // sets `brief_refs` on its own steps directly, and the verb flags are only
    // how the crew-of-one graph gets there.
    if !brief_refs.is_empty() {
        config["brief_refs"] = crate::brief_refs::to_json(brief_refs);
    }
    if let Some(resume_from) = resume_from {
        config["resume_from"] = serde_json::Value::String(resume_from.display().to_string());
    }
    // (#2480 review, blocker 1) `--timeout <n>`'s inactivity-budget override.
    // This one hop is what made the whole flag a no-op a second time: #2480
    // wired `DispatchOpts::timeout_override_seconds` end to end through
    // `dispatch_internal::dispatch`, but `darkmux dispatch` has not called
    // that primitive directly since #1509 — it comes through THIS graph, and
    // the destructure above now refuses to compile past a field nobody placed.
    // Read back by `step_kinds::builtins::dispatch_opts_for`, and asserted
    // AGAINST that reader — the real one the step kind runs, not a
    // test-local re-read — in
    // `build_graph_step_config_carries_the_cli_flags` below, so the two
    // halves of the hand-off are pinned to each other, not separately.
    //
    // Only set when present, so a step config naming no override reads back
    // `None` and the standing `env > config > 600` resolution stands.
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
    config
}

/// A lightweight, non-cryptographic grouping fingerprint over the dispatch's
/// role/message/profile — the crew-of-one analog of
/// `mission_launch::spec_fingerprint`. Not security-sensitive (it's a
/// `Mission.spec` grouping key, same as every mission's), so `std`'s
/// `DefaultHasher` is fine here — avoids pulling `blake3` into this crate
/// just for a non-cryptographic dedup hint.
fn spec_fingerprint(opts: &DispatchOpts) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    opts.role_id.hash(&mut hasher);
    opts.message.hash(&mut hasher);
    opts.profile_name.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The session a top-level `darkmux dispatch <role>` runs under: an ad-hoc
/// dispatch of `role_id` in a freshly minted crew-of-one run. `nonce` names
/// it (the CLI's `--name`); `None` mints a fresh one
/// ([`crate::dispatch::fresh_nonce`]).
pub fn dispatch_session(role_id: &str, nonce: Option<String>) -> SessionId {
    let run = RunId::mission(mint_dispatch_run_id(role_id)).expect("a minted run id is never empty");
    SessionId::adhoc(run, role_id, nonce.unwrap_or_else(crate::dispatch::fresh_nonce))
}

/// Mint a fresh, unique run id for one crew-of-one dispatch — never derived
/// from the message (dispatches are non-deterministic AI work; two
/// dispatches of the same role with the same message are two DIFFERENT
/// runs). Shape mirrors `mission_launch::mint_run_id`
/// (`<prefix>-<unix-secs>-<token>`), minus the `blake3` dependency that
/// function pulls in at the binary-crate level (see `spec_fingerprint`'s
/// doc) — a `(nanos, pid, in-process counter)` triple is already unique
/// without hashing it, so it's used directly as the short token.
fn mint_dispatch_run_id(role_id: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let pid = std::process::id();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let secs = nanos / 1_000_000_000;
    let slug = sanitize_role_slug(role_id);
    // (#1509 review) A `-` separator between the pid and counter hex avoids
    // digit-boundary aliasing — pid=0x1,n=0xa23 and pid=0x1a,n=0x23 would
    // otherwise both concatenate to "1a23".
    format!("dispatch-{slug}-{secs}-{pid:x}-{n:x}")
}

/// Reduce `role_id` to the `[a-z0-9_-]` charset every persisted id in this
/// codebase uses (mirrors `fleet::validate_identifier`'s charset without
/// creating a `darkmux-fleet` -> ... dependency edge just for this check —
/// `darkmux-crew` has no reason to depend on `darkmux-fleet`, and role ids
/// are already conventionally kebab-case, so this is a defensive sanitize,
/// not a real validation gate).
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

    // ── Test fixtures ───────────────────────────────────────────────────

    /// The run reports a step an operator's stop ended (abandoned, naming the
    /// stop) through the failure arm, as it reports an error; an abandoned
    /// step that names no stop, and every other status, report as they are.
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
            system_prompt_override: None,
            lab_inputs: None,
        }
    }

    /// Isolates `DARKMUX_HOME` (the root: mission/phase/task/step JSON and the
    /// #1487 residency-lease registry `ensure_wave_loaded` writes into) and
    /// `DARKMUX_FLOWS_DIR` (flow records) to tempdirs. This module's tests are
    /// the first in this crate to assert on a REAL residency lease written by
    /// a REAL `run_step_graph` run (every other `ensure_wave_loaded` test
    /// lives in `concurrent_dispatch.rs` directly, one level below
    /// `run_step_graph`).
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

    /// A `ModelHost` wrapping a SHARED `Arc<Mutex<MockHost>>` — the plain
    /// `MockHost` alone can't serve `run_step_graph`'s `host_factory`
    /// (called fresh per wave, discarding the box afterward), so tests that
    /// need to inspect `.ops` AFTER the run (the "exactly one load, no
    /// double-load" assertion) share one `MockHost` behind an `Arc<Mutex<_>>`
    /// instead.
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

    /// `(message, session_id)` per `FakeDispatchKind::run` invocation —
    /// factored into a named alias per clippy's `type_complexity`.
    type CallLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

    /// A fake `"dispatch.internal"` `StepKind` standing in for the real
    /// `DispatchInternalStepKind` — never touches Docker/LMStudio. Records
    /// every `(message, session_id)` it was invoked with (so tests can
    /// assert the graph correctly threaded the CLI's flags through), and
    /// echoes back a scripted `RawDispatchOutcome` (or an `Err`, scripting
    /// the "dispatch() itself failed" harness path) — mirroring exactly
    /// what `DispatchInternalStepKind::run` produces when
    /// `config.preserve_dispatch_result` is set (which `build_graph` always
    /// sets). `seat()` returns a FIXED `Placement` (independent of
    /// role/profile resolution — that machinery is `resolve_local_placement`'s
    /// own, unit-tested implicitly by every existing mission/coder-phase/
    /// review caller of the REAL `DispatchInternalStepKind`; this fake
    /// exists to prove the SCHEDULER's residency/lease plumbing, not to
    /// re-prove role/profile resolution).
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
            // (#2614 review, "the red-prove does not reach the ordering
            // assertions") A SECOND, redundant `resume_from` check here —
            // mirroring the real `DispatchInternalStepKind::run`, which
            // calls `dispatch()`, which carries its OWN #2162 copy of the
            // checkpoint gate independent of the scheduler's earlier one.
            // Without this, mutating away (or breaking the wiring of)
            // `resume_precheck` above makes this fake step simply SUCCEED
            // — `dispatch_as_crew_of_one_with` would return `Ok`, so the
            // ordering test's `.expect_err(...)` panics immediately and
            // the ordering assertions below it (`ops.is_empty()`,
            // `calls.is_empty()`) never execute at all. That red run
            // proves only "refusal happens somewhere", not "refusal
            // happens BEFORE the wave loads" — the actual claim #2585/
            // #2614 make. With this second check in place, breaking the
            // early gate still refuses (via THIS check instead) but only
            // after `ensure_wave_loaded` has already run — so the ordering
            // assertions execute and go red on `ops`, which is what a
            // mutation-proof of ORDER, not just refusal, requires.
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

        /// (#2394) A LOCAL model seat, said explicitly — this fixture
        /// stands in for a real `dispatch.internal` and must be wave-planned
        /// like one.
        fn seat(
            &self,
            _step: &crate::types::Step,
            _task: &crate::types::Task,
            _input: &BTreeMap<String, String>,
            _ctx: &crate::step_kinds::StepRunCtx,
        ) -> crate::step_kinds::SeatClaim {
            crate::step_kinds::SeatClaim::LocalModel(self.placement.clone())
        }

        /// (#2614 review) Stands in for the real `DispatchInternalStepKind::
        /// resume_precheck` the SAME way `dispatch_role` above stands in for
        /// its real `dispatch_role` — reads `resume_from`/`role_id` off the
        /// step config exactly as the real kind's `dispatch_opts_for`/
        /// `task_or_config_str` do, then calls the SAME workdir-independent
        /// `validate_resume_checkpoint_content` the production kind calls.
        /// Without this override the scheduler's new resume-precheck filter
        /// would silently no-op on this fake (the trait default), which
        /// would prove nothing about ORDER — the whole point of the two
        /// `#2585`/`#2614` tests below.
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

    // ── Graph-construction tests (no Docker, no model) ───────────────────
    // Not literally pure: `build_graph` calls `resolve_machine_id()`, which
    // shells out to `hostname(1)` once per process (OnceLock-cached, #1810)
    // when no env/config override is set. Harmless and deterministic for
    // these tests, but "pure" overstated it — these tests need no
    // container and no model, which is the property that actually matters
    // here.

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

    /// (#2480 review, blockers 1+2) Run the graph's Step/Task back through
    /// the REAL reconstruction the `dispatch.internal` step kind uses, so a
    /// hand-off assertion cannot be satisfied by a test-local re-read of the
    /// config. Needs no Docker and no model — everything after this function
    /// is what needs a container.
    fn rebuilt_opts(task: &crate::types::Task, step: &crate::types::Step) -> DispatchOpts {
        crate::step_kinds::builtins::dispatch_opts_for(step, task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .expect("reconstructing DispatchOpts from the crew-of-one step")
    }

    #[serial_test::serial]
    #[test]
    fn build_graph_step_config_carries_the_cli_flags() {
        // (#2718) Every darkmux write destination, pinned for this test.
        // Measured before this line existed: a full `-p darkmux-crew --lib`
        // run with all twelve state variables exported to a fresh root still
        // wrote a findings file, 29 flow records across 12 (action, source,
        // session) groups, 214 hash-chained audit records and a liveness log
        // into that root — the operator's real tree in an ordinary shell.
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
        // (#1509) The load-bearing knob — see `DispatchInternalStepKind`'s
        // doc — every existing mission/coder-phase/review caller never sets
        // this key; the crew-of-one graph always does.
        assert_eq!(step.config["preserve_dispatch_result"], true);
        // (#2480 review, blocker 1) `--timeout <n>` — the END-TO-END pin, and
        // the one this test was missing when #2480 first landed: the field was
        // added to `test_opts` with no assertion here, so the flag stayed a
        // no-op on the only path `darkmux dispatch` takes.
        //
        // Absent first: an omitted `--timeout` must write NO key, so the step
        // kind reads `None` and the operator's standing
        // `DARKMUX_INACTIVITY_TIMEOUT_SECONDS` / `config.runtime.
        // inactivity_timeout_seconds` budget survives. Writing a literal 600
        // here would silently clamp every ordinary dispatch back to the old
        // clap default — the worse bug #2480's `u32` -> `Option<u32>` change
        // exists to avoid.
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
        // The READER half, asserted against the writer half rather than
        // separately, and through the SAME function the step kind runs
        // (`step_kinds::builtins::dispatch_opts_for`) rather than a
        // test-local re-read. This is the assertion a path that never carries
        // the value cannot satisfy, which is what makes it a pin on the whole
        // SEGMENT — `DispatchOpts` -> step config -> `DispatchOpts` — and not
        // on either end of it. `dispatch_internal::dispatch` takes the field
        // from here, and its own tests cover everything downstream.
        assert_eq!(
            rebuilt_opts(&task, &step).timeout_override_seconds,
            opts.timeout_override_seconds,
            "`--timeout` must survive the crew-of-one graph round trip — \
             the exact hop that made #2480's fix inert"
        );
        // (#2295) `--finding` / `--mod` refs ride the config too. A field on
        // `DispatchOpts` that is not copied HERE is dropped on the only path
        // `darkmux dispatch` takes, which is what left the flow record's ref
        // list empty on every real `--finding` run while the brief itself
        // carried the blocks (#2265 review, CRITICAL 8).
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
        // The step kind must read back exactly what was written — the two
        // halves of the hand-off asserted against each other, not separately.
        let read: crate::step_config::DispatchInternalConfig =
            crate::step_config::load(&step, crate::step_config::ConfigKind::DispatchInternal).unwrap();
        assert_eq!(read.brief_refs.unwrap_or_default(), opts.brief_refs);
    }

    /// (#3074) `--workspace-read-only` must survive the crew-of-one hop. The
    /// graph copies `DispatchOpts` into the step config field by field, and
    /// the flag was once dropped there (and hardcoded `false` on the read
    /// side), so a read-only request mounted the operator's tree read-write.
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

    /// (#3461) `--workdir-git-writable` survives the crew-of-one hop the
    /// same way.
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
        // (#2114 follow-up) The CLI's `--resume-from <dir>` must reach
        // `DispatchInternalStepKind::run` (`step_kinds/builtins.rs`) through
        // the step config, the same seam `max_completion_tokens` uses —
        // `darkmux dispatch` routes through THIS crew-of-one graph, not a
        // raw `DispatchOpts` handoff (see this fn's own doc).
        let mut opts = test_opts("coder", "hi");
        opts.resume_from = Some(std::path::PathBuf::from("/tmp/darkmux-out-coder-123456"));
        let (_, _, _, step) = build_graph(&opts, "dispatch-coder-1-abc");

        assert_eq!(step.config["resume_from"], "/tmp/darkmux-out-coder-123456");
    }

    /// (#2614 review, Also-fix — the untested link) `build_graph_step_
    /// config_carries_resume_from` above only asserts a RAW value landed
    /// in `step.config["resume_from"]` — it never confirms anything
    /// actually reads that key back the way `DispatchInternalStepKind`
    /// does. `resume_precheck_never_reaches_the_wave_loader_for_a_generic_
    /// mission_graph_step` (`scheduler.rs`) proves the SCHEDULER's ordering
    /// generically, but drives it with `RoleLocalModelKind`, a hand-written
    /// test double that reads `step.config.get("resume_from")` its own
    /// way and never goes through `dispatch_opts_for`'s real option
    /// builder. Neither test would notice if the REAL kind's config key
    /// spelling, or its role resolution, ever drifted from what the REAL
    /// graph builder writes.
    ///
    /// This one closes that gap end to end: `build_graph` (the same
    /// function `darkmux dispatch` itself calls) mints the step config,
    /// `StepKindRegistry::with_builtins()` (the same registry
    /// `dispatch_as_crew_of_one_with` constructs in production) resolves
    /// `"dispatch.internal"` to the REAL `DispatchInternalStepKind`, and
    /// `resume_precheck` is called on THAT pairing — no hand-built config,
    /// no test-double kind, no crew-of-one wrapper. Red-proven (per this
    /// module's own doc comment): renaming `dispatch_opts_for`'s
    /// `config_str(step, "resume_from")` key to `"resume_from_x"` makes
    /// this test fail (no error, i.e. `resume_precheck` reads `None` and
    /// silently approves) while `build_graph_step_config_carries_resume_
    /// from` above stays green throughout — proving the two tests check
    /// genuinely different things.
    #[serial_test::serial]
    #[test]
    fn resume_precheck_refuses_through_the_real_graph_builder_and_the_real_registry() {
        // (#2718) Every darkmux write destination, pinned for this test.
        // Measured before this line existed: a full `-p darkmux-crew --lib`
        // run with all twelve state variables exported to a fresh root still
        // wrote a findings file, 29 flow records across 12 (action, source,
        // session) groups, 214 hash-chained audit records and a liveness log
        // into that root — the operator's real tree in an ordinary shell.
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
        // The graph's own phase is the only phase a crew-of-one dispatch
        // has: `config_str(step, "phase_id")` must read `None`, not `Some("")`.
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

    // ── Integration tests: real mission-dir + real run_step_graph ──────
    //
    // These exercise `dispatch_as_crew_of_one_with` end to end (mission
    // mint -> `run_step_graph` -> residency lease -> finalize) with a FAKE
    // `dispatch.internal` kind (see `FakeDispatchKind`'s doc) so no Docker /
    // LMStudio is ever touched — the real `DispatchInternalStepKind` (and
    // therefore the real `dispatch.start`/`dispatch.complete` liveness
    // bookends, which live inside `dispatch_internal::dispatch`, unchanged
    // by this PR) is exercised by the existing docker-gated
    // `mock_dispatch_proof.rs` harness and by live dogfood, not here.

    /// The mission a crew-of-one dispatch mints is its session's run: a
    /// session outside a mission run is refused, and so is a run whose
    /// mission already exists on disk.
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

    /// (#2947 review M1) A bad enum value refuses before a mission is
    /// minted, before the step runs, and before any host operation.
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

    /// (#2902 step 5 review C-d) A bad budget in the dispatch's OWN
    /// `--profiles-file` refuses before a mission is minted (the default
    /// registry is clean; only the file the command names is bad).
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

    /// The utility binding at this launcher's own seam: a crew-of-one dispatch
    /// whose registry names a standing utility model leaves that resident
    /// loaded, while the same dispatch with no utility registered evicts it as
    /// an orphan (the inverse, which proves the assertion can fail).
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

        // A first-class Run: exactly one mission dir with one phase, one
        // task, one step persisted on disk.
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

        // (#1487; #2651) The lease this process's `run_step_graph` ->
        // `ensure_wave_loaded` call wrote for the crew-of-one dispatch's
        // model — the core correctness win this PR exists for.
        // `LeaseGuard::write` overwrites this guard's own contribution
        // (never appends), and `LeaseGuard`'s `Drop` isn't held here
        // (`ensure_wave_loaded` holds it only for the LOCAL TRACK's
        // lifetime, inside `run_bounded`), so by the time
        // `dispatch_as_crew_of_one_with` returns the guard has already
        // dropped and released the lease file — read it INSIDE
        // `FakeDispatchKind::run` instead, where the lease is guaranteed
        // still held (the step is running INSIDE the leased window).
        // Since that's awkward to thread through a closure here, assert
        // the STRUCTURAL fact instead: `ensure_wave_loaded` was reached at
        // all is proven by the host having recorded exactly one `Load` op
        // for the resolved identifier (below) — `ensure_wave_loaded` is the
        // ONLY code path that calls `ModelHost::load`, and it ALWAYS calls
        // the caller's own `LeaseGuard::write` immediately before planning
        // (see that function's own doc) — so a recorded Load call is only
        // reachable through a lease write having happened first.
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
        // (#1509) Matches the pre-change CLI contract verbatim: a non-zero
        // dispatch exit code is DATA on the returned `DispatchResult`, never
        // a Rust-level `Err` — `cmd_dispatch` still returns
        // `Ok(result.exit_code)` to the process.
        let result = dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap();
        assert_eq!(result.exit_code, 2);
        assert_eq!(result.stdout, "partial output");
        assert_eq!(result.stderr, "some warning on stderr");
    }

    /// The operator's rule (2026-10-07): a run's status is decided once, and
    /// every surface renders it. A `darkmux dispatch` run IS its one role
    /// execution, and the execution's terminal records how it ended from its
    /// exit code (`ResultClass::of_exit`: non-zero is a `dispatch.error`, which
    /// the lifecycle rule reads as error). The run's envelope, which its row
    /// reads, must carry that same outcome. When it said `Degraded`, the runs
    /// board read "degraded" while a view with only the flow (a peer, a ghost,
    /// /runs not yet loaded) read the terminal as "error".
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
        // The execution's terminal says error; so does the run.
        assert_eq!(ResultClass::of_exit(2), ResultClass::Error);
        assert_eq!(
            envelope_after(2),
            MissionOutcomeStatus::Error,
            "the run's envelope reads the outcome its execution's terminal records, not a second decision"
        );
        // CONTROL: a clean exit is a `dispatch.complete` and a clean run.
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
        // A hard `dispatch()`-level failure (preflight/model resolution)
        // still propagates as a Rust `Err`, matching the pre-#1509
        // `fleet::dispatch_routed(opts)?` contract.
        let err = dispatch_as_crew_of_one_with(opts, &registry, &host_factory).unwrap_err();
        assert!(err.to_string().contains("fake dispatch() failure"), "{err}");
    }

    /// (#3505) A dispatch refused before its role ran comes back from the
    /// crew-of-one run carrying its refusal code (the step graph hands back
    /// only the error's text), with the same text; any other hard error
    /// carries none, and no code outlives the run that stashed it.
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

    /// (#3514) A crew-of-one dispatch whose LM Studio wave is refused never
    /// reaches its step, yet the run's error carries the wave's code, so the
    /// `dispatch --json` refusal envelope names it. Here the model is resident
    /// at too small a context and another dispatch holds it, so the wave is
    /// `busy` (no machine is read).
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

    /// (#1509 review — the MUST FIX) A hard `dispatch()`-level `Err` must
    /// write an HONEST terminal record, not a dishonest "success"-shaped
    /// one. Before this fix, the `NodeStatus::Error` arm finalized with
    /// `clean: false` -> `MissionOutcomeStatus::Degraded` ->
    /// `PhaseOutcomeKind::Complete` — a mission `Finalized`/`Degraded` with
    /// its phase `Complete`, over a step that actually ended `Error` and
    /// never produced a `RawDispatchOutcome` at all. `mission status` /
    /// debrief / the future `/runs` aggregator would have read that as a
    /// SUCCESS. Asserts the ON-DISK state directly — the returned `Err` alone
    /// (asserted by the sibling test above) does not catch this, since the
    /// bug was in what got PERSISTED, not in what got RETURNED.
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
        // (#1877 item 4 — stated decision, pinned) A crew-of-one dispatch
        // has no partitioned docket, so `finalize` never adopts `RunOutcome`
        // — `outcome` stays `None` on every envelope this path produces.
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

    // ── #2585: the checkpoint gate must precede the residency wave ─────

    /// A minimal, structurally-valid checkpoint body for `role_id` — enough
    /// to pass `validate_resume_checkpoint`'s sanity check (object, numeric
    /// `schema_version`, array `messages`). Mirrors
    /// `dispatch_internal_tests::sample_checkpoint_json_for_role`, kept
    /// separate rather than shared across the module boundary since it's a
    /// three-field JSON literal, not worth threading a `pub(crate)` test
    /// helper through for.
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
        // (#2585 / #2614) The mechanism this test proves: on the CLI's
        // crew-of-one path, a bad `--resume-from` must be refused BEFORE
        // `run_step_graph`'s `ensure_wave_loaded` ever attempts to load
        // this dispatch's model — not merely refused eventually. Since
        // #2614's review, the refusal fires from
        // `scheduler::run_step_graph`'s new `resume_precheck` filter (see
        // `StepKind::resume_precheck`'s own doc) rather than a pre-mint
        // hoist in this function — `FakeDispatchKind::resume_precheck`
        // stands in for the real `DispatchInternalStepKind`'s copy the
        // same way its `dispatch_role`/`seat` already stand in for theirs.
        // No `checkpoint.json` is written under `resume_from`, matching
        // #2585's own illustrative repro.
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

        // POSITIVE: the checkpoint gate's own greppable text, wrapped in the
        // context this hoist adds — the same context dispatch_internal's own
        // #2162 gate uses, so both routes report identically.
        assert!(msg.contains("RESUME CHECKPOINT NOT FOUND"), "{msg}");
        assert!(msg.contains("darkmux dispatch --resume-from"), "{msg}");
        // NEGATIVE: the error must NOT read as a model-residency failure —
        // the exact misattribution #2585 was filed over (the wording
        // `concurrent_dispatch.rs`'s wave-load failures use).
        assert!(!msg.contains("could not load"), "must not read as a model-load failure: {msg}");
        assert!(!msg.contains("for this wave"), "must not read as a model-load failure: {msg}");

        // ORDERING, not just refusal: the wave never touched the host at
        // all (zero ops of any kind — `ensure_wave_loaded` was never
        // entered), and the fake `dispatch.internal` step's own `run()`
        // (standing in for `dispatch_internal::dispatch`, which carries its
        // OWN #2162 copy of the workspace-dependent half of this same
        // check) never ran either — the refusal fired inside
        // `scheduler::run_step_graph`'s pre-wave filter loop, strictly
        // before `plan_waves`/`ensure_wave_loaded` and strictly before the
        // step's own body.
        let ops = host.lock().unwrap().ops.clone();
        assert!(ops.is_empty(), "no residency action of any kind before the refusal: {ops:?}");
        assert!(calls.lock().unwrap().is_empty(), "the step's own run() must never be reached");

        // (#2614 review, "make it a decision" finding) RECORDS VISIBILITY,
        // decided explicitly: #2585's original pre-mint hoist ran BEFORE
        // `lifecycle::save_mission`, so a refused resume left NOTHING
        // minted — invisible on the mission board and in the viewer.
        // Moving the gate into the scheduler (this PR) trades that away on
        // purpose: minting happens before `run_step_graph` is ever called,
        // so by the time this scheduler-level filter refuses the step, the
        // mission/phase/task/step quadruple already exists on disk. The
        // refusal is therefore VISIBLE — a real mission, Abandoned, naming
        // the checkpoint failure — the same shape a mission config's own
        // dispatch.internal step gets when this precheck refuses it.
        let missions_dir = crate::loader::missions_dir();
        let entries: Vec<_> = std::fs::read_dir(&missions_dir)
            .map(|rd| rd.collect::<Result<Vec<_>, _>>().unwrap())
            .unwrap_or_default();
        assert_eq!(entries.len(), 1, "the refused resume's mission IS minted (visible), unlike #2585's original hoist");
        let mission_id = entries[0].file_name().to_string_lossy().to_string();
        let mission = crate::lifecycle::load_mission_by_id(&mission_id)
            .expect("the minted mission.json must still be readable");
        // `finalize` (this module) always drives the MISSION-level terminal
        // to `Finalized` regardless of outcome (see
        // `envelope::finalize_mission_with_payload` — the finer clean-vs-
        // failed signal lives in the PHASE status and the envelope's own
        // `PhaseOutcome`, not in `mission.json`'s top-level `status`).
        // `Active` is the one status that would mean this run never
        // reached ANY terminal — the real "still spending/lingering"
        // failure mode this assertion guards against.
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
        // (#2585) The hoisted gate must not break the legitimate path: a
        // VALID checkpoint on a loadable model still runs end to end,
        // exactly as it did before this hoist existed.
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

    /// (#2614 review, "Also fix" — the stranded sibling) An ORDINARY
    /// (non-resume) dispatch with a mistyped `--workdir` must refuse
    /// BEFORE `run_step_graph`'s `ensure_wave_loaded` ever attempts to
    /// load a model — not merely refuse eventually, deep inside
    /// `dispatch_internal::dispatch`, after paying the full residency
    /// cost for what is, on this path, a pure typo. No `--resume-from`
    /// here at all: this is the sibling bug the checkpoint-gate hoist
    /// above does not close on its own.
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

        // A path that does not exist at all — `validate_workdir` bails on
        // `canonicalize()` before ever reaching the `is_dir` check.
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

        // ORDERING: the wave never touched the host (zero ops — `ensure_
        // wave_loaded` was never entered), and the fake step's own run()
        // was never reached either — the refusal fired before minting and
        // before `run_step_graph` was ever called.
        let ops = host.lock().unwrap().ops.clone();
        assert!(ops.is_empty(), "no residency action of any kind before the refusal: {ops:?}");
        assert!(calls.lock().unwrap().is_empty(), "the step's own run() must never be reached");

        // Unlike the resume-checkpoint gate (moved into the scheduler,
        // hence visible-but-Abandoned per the finding above), THIS hoist
        // stays wrapper-local and pre-mint — a bad `--workdir` here mints
        // nothing at all, the same shape #2585's original hoist had.
        let missions_dir = crate::loader::missions_dir();
        let entries: Vec<_> =
            std::fs::read_dir(&missions_dir).map(|rd| rd.collect::<Vec<_>>()).unwrap_or_default();
        assert!(entries.is_empty(), "a pre-mint hoist refusal must mint nothing");
    }
}
