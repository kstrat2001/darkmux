//! Dependency-graph scheduler: Tasks carry every dependency, Steps run in `step_ids` order, and each
//! ready set runs as one `run_bounded` wave on the track its kind's `seat` claims. Why: #1341, #2394.

use crate::run_record::StepRecord;
use crate::step_kinds::StepKindRegistry;
use crate::types::{NodeStatus, Step, Task};
use anyhow::{anyhow, Result};
use darkmux_flow::{Category, FlowRecord, Level, Stage};
use darkmux_gestalt::{Facts, FootprintEstimator, ModelHost};
use darkmux_types::session_id::{RunId, SessionId};
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};


/// Rejects a `Task.depends_on` cycle up front, naming it, so `run_step_graph` cannot wait forever (#1341).
pub fn detect_cycles(tasks: &BTreeMap<String, Task>) -> Result<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Color {
        White,
        Gray,
        Black,
    }

    fn visit(
        id: &str,
        tasks: &BTreeMap<String, Task>,
        colors: &mut BTreeMap<String, Color>,
        path: &mut Vec<String>,
    ) -> Result<()> {
        match colors.get(id).copied() {
            Some(Color::Black) | None => return Ok(()),
            Some(Color::Gray) => {
                path.push(id.to_string());
                let cycle_start = path.iter().position(|p| p == id).unwrap_or(0);
                let cycle = path[cycle_start..].join(" -> ");
                anyhow::bail!("cycle detected in task graph: {cycle}");
            }
            Some(Color::White) => {}
        }
        colors.insert(id.to_string(), Color::Gray);
        path.push(id.to_string());
        if let Some(task) = tasks.get(id) {
            // (#1619) `reads` orders like `depends_on`, so the cycle walk covers the union.
            for dep in task.depends_on.iter().chain(task.reads.iter()) {
                visit(dep, tasks, colors, path)?;
            }
        }
        path.pop();
        colors.insert(id.to_string(), Color::Black);
        Ok(())
    }

    let mut colors: BTreeMap<String, Color> =
        tasks.keys().map(|k| (k.clone(), Color::White)).collect();
    for id in tasks.keys() {
        let mut path = Vec::new();
        visit(id, tasks, &mut colors, &mut path)?;
    }
    Ok(())
}


/// Warns, never rejects, when two Tasks share a `workdir` and no dependency orders them, so they
/// could run concurrently against one workspace (#1341).
pub fn shared_workdir_warnings(tasks: &BTreeMap<String, Task>) -> Vec<String> {
    let mut warnings = Vec::new();
    let ids: Vec<&String> = tasks.keys().collect();
    for i in 0..ids.len() {
        for other in &ids[i + 1..] {
            let a = &tasks[ids[i]];
            let b = &tasks[*other];
            let (Some(wa), Some(wb)) = (&a.workdir, &b.workdir) else { continue };
            if wa != wb {
                continue;
            }
            if task_depends_transitively(a, &b.id, tasks) || task_depends_transitively(b, &a.id, tasks) {
                continue; // one depends on the other — ordered, never concurrent
            }
            warnings.push(format!(
                "task `{}` and task `{}` share workdir `{}` and have no dependency relationship \
                 between them — they could run concurrently against the same workspace",
                a.id,
                b.id,
                wa.display()
            ));
        }
    }
    warnings
}

fn task_depends_transitively(from: &Task, target: &str, tasks: &BTreeMap<String, Task>) -> bool {
    let mut stack: Vec<&str> =
        from.depends_on.iter().chain(from.reads.iter()).map(String::as_str).collect();
    let mut seen: HashSet<&str> = HashSet::new();
    while let Some(id) = stack.pop() {
        if id == target {
            return true;
        }
        if !seen.insert(id) {
            continue;
        }
        if let Some(t) = tasks.get(id) {
            // (#1619) reads orders like depends_on — same union as the
            // cycle walk above.
            stack.extend(t.depends_on.iter().chain(t.reads.iter()).map(String::as_str));
        }
    }
    false
}


/// A Task's status is derived from its steps, never stored, so it never goes stale.
fn task_status(task: &Task, steps: &BTreeMap<String, Step>) -> NodeStatus {
    let statuses: Vec<NodeStatus> =
        task.step_ids.iter().filter_map(|id| steps.get(id)).map(|s| s.status).collect();
    if statuses.contains(&NodeStatus::Error) {
        NodeStatus::Error
    } else if statuses.contains(&NodeStatus::Abandoned) {
        NodeStatus::Abandoned
    } else if statuses.contains(&NodeStatus::Unknown) {
        // (#3035) An unknown step status: the task is neither complete nor runnable, and satisfies no dependent.
        NodeStatus::Unknown
    } else if !statuses.is_empty() && statuses.iter().all(|s| *s == NodeStatus::Complete) {
        NodeStatus::Complete
    } else if statuses.contains(&NodeStatus::Running) {
        NodeStatus::Running
    } else {
        NodeStatus::Planned
    }
}

/// (#3073) Gate prompts block this thread, so a gated ready step waits one pass behind ungated
/// siblings; one pass only, so a long independent chain cannot starve it.
fn ungated_first(ready_ids: Vec<String>, steps: &BTreeMap<String, Step>, deferred: &mut HashSet<String>) -> Vec<String> {
    let is_ungated = |id: &String| steps.get(id).is_some_and(|s| s.gate.is_none());
    if !ready_ids.iter().any(is_ungated) {
        return ready_ids;
    }
    ready_ids.into_iter().filter(|id| is_ungated(id) || !deferred.insert(id.clone())).collect()
}

/// A first step waits on every `depends_on`/`reads` Task satisfying `run_on` (#1619, #2310); a later
/// step waits on its predecessor. A dead ancestor leaves the steps `Planned` forever.
fn step_is_ready(
    step: &Step,
    task: &Task,
    tasks: &BTreeMap<String, Task>,
    steps: &BTreeMap<String, Step>,
) -> bool {
    if step.status != NodeStatus::Planned {
        return false;
    }
    match task.step_ids.iter().position(|id| id == &step.id) {
        Some(i) if i > 0 => steps
            .get(&task.step_ids[i - 1])
            .map(|s| s.status == NodeStatus::Complete)
            .unwrap_or(false),
        // (#1619) A task cannot start before an output it reads exists; ordering is enforced here.
        _ => task
            .depends_on
            .iter()
            .chain(task.reads.iter())
            .all(|dep_id| {
                tasks
                    .get(dep_id)
                    .map(|t| dependency_satisfies_run_on(task_status(t, steps), &task.run_on))
                    .unwrap_or(false)
            }),
    }
}

/// (#2310) `"error"` accepts `Error` and `Abandoned` alike: an abandon is always an ancestor's error
/// cascading. Non-terminal statuses satisfy nothing.
fn dependency_satisfies_run_on(dep_status: NodeStatus, run_on: &[String]) -> bool {
    match dep_status {
        NodeStatus::Complete => run_on.iter().any(|s| s == "complete"),
        NodeStatus::Error | NodeStatus::Abandoned => run_on.iter().any(|s| s == "error"),
        // (#3035) A status this build does not know satisfies nothing.
        NodeStatus::Planned | NodeStatus::Running | NodeStatus::Unknown => false,
    }
}

/// (#2310, #2352) The step whose outcome made the task's status: the last for `Complete`, the first
/// errored for `Error`, the first abandoned with output for `Abandoned`.
fn terminal_source_step<'a>(
    task: &Task,
    status: NodeStatus,
    steps: &'a BTreeMap<String, Step>,
) -> Option<&'a Step> {
    let of = |id: &String| steps.get(id);
    match status {
        NodeStatus::Complete => task.step_ids.last().and_then(of),
        NodeStatus::Error => {
            task.step_ids.iter().filter_map(of).find(|s| s.status == NodeStatus::Error)
        }
        NodeStatus::Abandoned => task
            .step_ids
            .iter()
            .filter_map(of)
            .find(|s| s.status == NodeStatus::Abandoned && s.output.is_some())
            .or_else(|| {
                task.step_ids.iter().filter_map(of).find(|s| s.status == NodeStatus::Abandoned)
            }),
        NodeStatus::Planned | NodeStatus::Running | NodeStatus::Unknown => None,
    }
}


/// Every step gets its Task's `depends_on`/`reads` outputs keyed by task id (#1619, #2310); a later
/// step also its predecessor's output keyed by step id. A dependency with no output is omitted.
pub fn gather_inputs(
    step: &Step,
    task: &Task,
    tasks: &BTreeMap<String, Task>,
    steps: &BTreeMap<String, Step>,
) -> BTreeMap<String, String> {
    // (#2310) A dependency's output forwards when its terminal status satisfies this task's `run_on`,
    // so an `error` dependent receives the failure's reason.
    let mut inputs: BTreeMap<String, String> = task
        .depends_on
        .iter()
        .chain(task.reads.iter())
        .filter_map(|dep_task_id| {
            let dep_task = tasks.get(dep_task_id)?;
            // (#2352) Keyed on the step that made the dependency terminal, not `step_ids.last()`, which stays
            // `Planned` after a first-step error.
            let dep_status = task_status(dep_task, steps);
            if !dependency_satisfies_run_on(dep_status, &task.run_on) {
                return None;
            }
            let src = terminal_source_step(dep_task, dep_status, steps)?;
            src.output.clone().map(|output| (dep_task_id.clone(), output))
        })
        .collect();

    if let Some(i) = task.step_ids.iter().position(|id| id == &step.id) {
        if i > 0 {
            let prev_id = &task.step_ids[i - 1];
            if let Some(output) = steps
                .get(prev_id)
                .filter(|s| s.status == NodeStatus::Complete)
                .and_then(|s| s.output.clone())
            {
                inputs.insert(prev_id.clone(), output);
            }
        }
    }

    inputs
}


/// A step that completed but whose own work partly failed: see
/// [`StepOutcome::degraded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DegradedStep {
    pub step_id: String,
    pub reason: String,
}

/// Summary of one `run_step_graph` call. Steps left `Planned` (a dead ancestor) appear in neither
/// `completed` nor `errored`; `warnings` never block (#1341).
#[derive(Debug, Default, Clone)]
pub struct SchedulerReport {
    pub completed: Vec<String>,
    /// Steps that completed with part of their work failed: also in `completed`, but never read as Clean.
    pub degraded: Vec<DegradedStep>,
    pub errored: Vec<String>,
    pub iterations: usize,
    pub warnings: Vec<String>,
    /// (#1877) One record per step that streamed a live terminal, timed around its own `run_streaming`; a
    /// panicked or never-dispatched step has none. In completion order, and also streamed as flow records.
    pub step_records: Vec<StepRecord>,
}

/// (#3074) After a signal, or an abort of the mission or phase, only `runs_after_interrupt` kinds are ready.
fn next_wave_ready_ids(
    run: &RunId,
    steps: &BTreeMap<String, Step>,
    tasks: &BTreeMap<String, Task>,
    kinds: &StepKindRegistry,
) -> Vec<String> {
    steps
        .values()
        .filter(|s| {
            let task = tasks.get(&s.task_id).cloned().unwrap_or_else(|| synthetic_task(s));
            step_is_ready(s, &task, tasks, steps)
        })
        .filter(|s| {
            kinds.get(&s.kind).is_ok_and(|k| k.runs_after_interrupt())
                || !(darkmux_types::interrupt::is_set() || step_abort(run, s, tasks).is_some())
        })
        .map(|s| s.id.clone())
        .collect()
}

/// The abort `darkmux mission abort` recorded for this step's mission or phase, or for a phase it needs. Why: #3763.
fn step_abort(run: &RunId, step: &Step, tasks: &BTreeMap<String, Task>) -> Option<&'static str> {
    match tasks.get(&step.task_id) {
        Some(task) => crate::step_stop::aborted_for(run.mission_id(), &task.phase_id, &needed_phases(task, tasks)),
        None => crate::step_stop::aborted(run.mission_id(), None),
    }
}

/// The dependencies of `task` that belong to another phase.
fn dependencies_elsewhere<'a>(task: &'a Task, tasks: &'a BTreeMap<String, Task>) -> impl Iterator<Item = &'a Task> {
    let named = task.depends_on.iter().chain(task.reads.iter());
    named.filter_map(|id| tasks.get(id)).filter(|dep| dep.phase_id != task.phase_id)
}

/// The other phases whose completed work `task` waits for; none when it also runs after a failure. Why: #3763.
fn needed_phases(task: &Task, tasks: &BTreeMap<String, Task>) -> Vec<String> {
    if accepts_error(task) {
        return Vec::new();
    }
    let phases: std::collections::BTreeSet<&str> = dependencies_elsewhere(task, tasks).map(|dep| dep.phase_id.as_str()).collect();
    phases.into_iter().map(str::to_string).collect()
}

fn accepts_error(task: &Task) -> bool {
    task.run_on.iter().any(|s| s == "error")
}

fn in_aborted_phase(run: &RunId, task: &Task) -> bool {
    run.mission_id().is_some_and(|mission_id| crate::step_stop::phase_abandoned(mission_id, &task.phase_id))
}

/// How a later phase must read a producer that ended `ended`: completed work of an aborted phase is not used. Why: #3763.
pub fn read_from_a_later_phase(run: &RunId, producer: &Task, ended: NodeStatus) -> NodeStatus {
    if ended == NodeStatus::Complete && in_aborted_phase(run, producer) { NodeStatus::Abandoned } else { ended }
}

/// Why nothing that needs `task` runs, although `task` itself completed. Why: #3763.
fn aborted_phase_reason(task: &Task) -> String {
    format!("the operator aborted the phase of `{}` (`{}`), so its work is not used", task.id, crate::step_stop::PHASE_ABORT)
}

/// [`gather_inputs`], with what an aborted phase completed replaced by the abort. Why: #3763.
fn step_inputs(
    run: &RunId,
    step: &Step,
    task: &Task,
    tasks: &BTreeMap<String, Task>,
    steps: &BTreeMap<String, Step>,
) -> BTreeMap<String, String> {
    let mut inputs = gather_inputs(step, task, tasks, steps);
    for dep in dependencies_elsewhere(task, tasks).filter(|dep| task_status(dep, steps) == NodeStatus::Complete) {
        if let Some(input) = inputs.get_mut(&dep.id).filter(|_| in_aborted_phase(run, dep)) {
            *input = aborted_phase_reason(dep);
        }
    }
    inputs
}

/// What a step works for; a step with no Task still ends with its mission.
fn step_works_for(step: &Step, tasks: &BTreeMap<String, Task>) -> crate::step_stop::WorksFor {
    let of_task = |t: &Task| crate::step_stop::WorksFor { phase_id: t.phase_id.clone(), needs: needed_phases(t, tasks) };
    tasks.get(&step.task_id).map(of_task).unwrap_or_default()
}

/// What the steps of a wave work for, each once.
fn wave_works_for(ready_ids: &[String], steps: &BTreeMap<String, Step>, tasks: &BTreeMap<String, Task>) -> Vec<crate::step_stop::WorksFor> {
    let mut works_for = Vec::new();
    for step in ready_ids.iter().filter_map(|id| steps.get(id)) {
        let one = step_works_for(step, tasks);
        if !works_for.contains(&one) {
            works_for.push(one);
        }
    }
    works_for
}

/// Walk `steps` to completion, one `run_bounded` wave per ready set, until nothing is ready. A step with
/// no Task gets a synthetic one; `persist` is called at each transition, right after its emit (#1397).
#[allow(clippy::too_many_arguments)]
pub fn run_step_graph(
    // The run this graph is: every record the scheduler emits, and every
    // session a step dispatches under, is minted in it.
    run: &RunId,
    steps: &mut BTreeMap<String, Step>,
    tasks: &BTreeMap<String, Task>,
    kinds: &StepKindRegistry,
    facts: &Facts,
    est: &(dyn FootprintEstimator + Sync),
    host_factory: &(dyn Fn() -> Box<dyn ModelHost> + Sync),
    // `Send`: a sign-off holds this thread, so its heartbeats are written from another. Why: #3762.
    emit: &mut (dyn FnMut(FlowRecord) + Send),
    persist: &mut dyn FnMut(&Step),
    // (#1684) The operator sign-off handler, resolved serially on this thread before a wave's jobs are
    // built, so a gated step holds its wave's siblings; `None` fails closed.
    mut gate: Option<&mut crate::gate::GateHandler<'_>>,
    // (#1442) Test-only dispatch interceptor for `dispatch.map` items on the worker thread; `None` in production.
    dispatch_override: Option<crate::step_kinds::MapDispatchOverride>,
    // (#1530) Caller seeds onto the `ArtifactBus`, applied over the `provides()` defaults; a seed always wins.
    seed_artifacts: &[(&'static str, std::sync::Arc<dyn std::any::Any + Send + Sync>)],
) -> Result<SchedulerReport> {
    detect_cycles(tasks)?;

    let mut report = SchedulerReport {
        warnings: shared_workdir_warnings(tasks),
        ..Default::default()
    };

    // (#1530) Built once on this thread before any worker spawns, from only the kinds this graph uses.
    let mut bus = crate::step_kinds::ArtifactBus::new();
    {
        let mut seen_kind_ids: HashSet<&str> = HashSet::new();
        for step in steps.values() {
            if !seen_kind_ids.insert(step.kind.as_str()) {
                continue;
            }
            // An unregistered kind contributes no ports; the wave loop raises it with the step id.
            if let Ok(kind) = kinds.get(&step.kind) {
                for port in kind.provides() {
                    if let crate::step_kinds::PortKind::Artifact(factory) = port.kind {
                        bus.materialize(port.name, factory);
                    }
                }
            }
        }
    }
    for (name, value) in seed_artifacts {
        bus.seed(name, value.clone());
    }

    // (#1530) Every `requires()` Artifact port must be on the bus before any step runs, or a kind's
    // `.expect` would panic mid-run.
    {
        let mut unmet: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
        let mut unregistered: Vec<String> = Vec::new();
        let mut seen_kind_ids: HashSet<&str> = HashSet::new();
        for step in steps.values() {
            if !seen_kind_ids.insert(step.kind.as_str()) {
                continue;
            }
            match kinds.get(&step.kind) {
                Ok(kind) => {
                    for port in kind.requires() {
                        if matches!(port.kind, crate::step_kinds::PortKind::Artifact(_))
                            && !bus.has(port.name)
                        {
                            unmet.entry(port.name).or_default().push(step.kind.clone());
                        }
                    }
                }
                // (#1530) Track unregistered kinds so the message names the real cause, not a missing port.
                Err(_) => unregistered.push(step.kind.clone()),
            }
        }
        if !unmet.is_empty() {
            let detail = unmet
                .iter()
                .map(|(artifact, kinds)| format!("`{artifact}` (required by {})", kinds.join(", ")))
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::bail!(
                "darkmux: this graph declares step kind(s) that require run-scoped artifact(s) \
                 nothing in the graph provides or seeds: {detail}. An artifact reaches the bus \
                 either from a step kind that declares it in `provides()` — so adding that kind's \
                 step to the graph supplies it — or from the launcher's `seed_artifacts`. Add the \
                 providing step, or launch this config through the launcher that seeds it.{}",
                if unregistered.is_empty() {
                    String::new()
                } else {
                    format!(
                        " NOTE: this graph also names {} unregistered step kind(s) ({}) — an \
                         unregistered kind contributes no `provides()`, so fixing those may \
                         resolve the requirement(s) above.",
                        unregistered.len(),
                        unregistered.join(", ")
                    )
                }
            );
        }
    }

    let bus = std::sync::Arc::new(bus);
    let mut gate_deferred: HashSet<String> = HashSet::new();

    loop {
        let ready_ids = next_wave_ready_ids(run, steps, tasks, kinds);

        if ready_ids.is_empty() {
            break;
        }

        // (#1684) Gate every ready step before it flips `Running`; a decline ends it through `apply_step_terminal`
        // like any failed step. (#3073) A gated step waits one pass behind an ungated ready sibling.
        let ready_ids = ungated_first(ready_ids, steps, &mut gate_deferred);
        let ready_ids: Vec<String> = {
            let mut approved: Vec<String> = Vec::with_capacity(ready_ids.len());
            for id in ready_ids {
                let step_snapshot = steps.get(&id).expect("id came from `steps` itself").clone();
                let task_snapshot = tasks
                    .get(&step_snapshot.task_id)
                    .cloned()
                    .unwrap_or_else(|| synthetic_task(&step_snapshot));
                let facts = step_inputs(run, &step_snapshot, &task_snapshot, tasks, steps);
                // (#1684) Stamped after `resolve_gate` returns, which can block for minutes.
                let needs = needed_phases(&task_snapshot, tasks);
                let decision = crate::step_stop::within_needing(run, &task_snapshot.phase_id, &needs, || {
                    sign_off(run, &step_snapshot, &facts, gate.as_deref_mut(), &mut *emit)
                });
                match decision {
                    None | Some(crate::gate::GateDecision::Approved) => approved.push(id),
                    Some(crate::gate::GateDecision::Declined { reason }) => {
                        apply_step_terminal(
                            run,
                            steps,
                            tasks,
                            &mut report,
                            &mut *emit,
                            &mut *persist,
                            &id,
                            now_unix(),
                            // A declined step never dispatched at all —
                            // nothing to time, so no `StepRecord`.
                            None,
                            Err(reason),
                            Vec::new(),
                            None,
                        );
                    }
                }
            }
            approved
        };

        // (#2614) Refuse a bad `--resume-from` checkpoint before `jobs` is built, so its placement never loads
        // and only the offending step fails.
        let ready_ids: Vec<String> = {
            let mut approved: Vec<String> = Vec::with_capacity(ready_ids.len());
            for id in ready_ids {
                let step_snapshot = steps.get(&id).expect("id came from `steps` itself").clone();
                let task_snapshot = tasks
                    .get(&step_snapshot.task_id)
                    .cloned()
                    .unwrap_or_else(|| synthetic_task(&step_snapshot));
                // An unregistered kind: the job-building loop below owns that error, and nothing loads before it.
                let Ok(kind) = kinds.get(&step_snapshot.kind) else {
                    approved.push(id);
                    continue;
                };
                let input = step_inputs(run, &step_snapshot, &task_snapshot, tasks, steps);
                // The run's `ArtifactBus`, since `mission.coder` resolves its role from it.
                let ctx = crate::step_kinds::StepRunCtx::new(
                    run.clone(),
                    None,
                    dispatch_override.clone(),
                    bus.clone(),
                );

                match kind.resume_precheck(&step_snapshot, &task_snapshot, &input, &ctx) {
                    Ok(()) => approved.push(id),
                    Err(e) => {
                        apply_step_terminal(
                            run,
                            steps,
                            tasks,
                            &mut report,
                            &mut *emit,
                            &mut *persist,
                            &id,
                            now_unix(),
                            None,
                            Err(format!("{e:#}")),
                            Vec::new(),
                            None,
                        );
                    }
                }
            }
            approved
        };

        if ready_ids.is_empty() {
            // Every ready step was declined or refused (#2614): loop back, a later wave may still have work.
            report.iterations += 1;
            continue;
        }

        let mut jobs = Vec::with_capacity(ready_ids.len());
        for id in &ready_ids {
            let step = steps.get_mut(id).expect("id came from `steps` itself");
            step.status = NodeStatus::Running;
            // (#2517) `started_ts` is stamped when each job actually dispatches, not at wave admission.
            // (#2394) The `step start` record and `persist` live in the classification loop, to carry `seat_class`.
        }
        // (#1442, #1483) One unbounded channel per wave, drained live here: per-item records and each step's
        // terminal. Bounded, a stalled producer could deadlock the drain in the same scope (#1451).
        let (tx, rx) = std::sync::mpsc::channel::<crate::step_kinds::WaveSignal>();
        let mut beats = StepBeats::new(run);
        for (idx, id) in ready_ids.iter().enumerate() {
            let step_snapshot = steps.get(id).expect("just set to Running above").clone();
            let task_snapshot = tasks
                .get(&step_snapshot.task_id)
                .cloned()
                .unwrap_or_else(|| synthetic_task(&step_snapshot));
            let input = step_inputs(run, &step_snapshot, &task_snapshot, tasks, steps);
            let kind = kinds
                .get(&step_snapshot.kind)
                .with_context_step(&step_snapshot)?;
            let ctx = crate::step_kinds::StepRunCtx::new(
                run.clone(),
                Some(tx.clone()),
                dispatch_override.clone(),
                bus.clone(),
            );
            // (#2394) Every kind declares what it consumes, with no default. (#1530) `ctx` is built above for the bus.
            let seat = kind.seat(&step_snapshot, &task_snapshot, &input, &ctx);
            // (#2394, #1509) Fail-open, never quietly: no lease, so warn on stderr and in the flow stream.
            if let crate::step_kinds::SeatClaim::LocalModelUnresolved { reason } = &seat {
                eprintln!(
                    "darkmux: step `{}` (kind `{}`) claims a LOCAL model seat but its placement \
                     could not be resolved ({reason}): running it one at a time, with NO \
                     wave load and NO #1487 residency lease. A concurrent darkmux command's \
                     reconcile could evict its model mid-generation.",
                    step_snapshot.id, step_snapshot.kind
                );
                emit(seat_unresolved_record(run, &step_snapshot, reason));
            }
            beats.watch(id, &seat);
            // (#2394) The start bookend, stamped with what the step consumes, paired with `persist`.
            emit(step_start_record(run, &step_snapshot, seat.class()));
            persist(&step_snapshot);
            // (#1483) The wrapper's own sender for this step's terminal; drops with the closure.
            let term_tx = tx.clone();
            let job_run = run.clone();
            let needs = needed_phases(&task_snapshot, tasks);
            let job: crate::concurrent_dispatch::DispatchJob<StepJobResult> =
                Box::new(move || {
                    // (#1877) Per-step duration around `run_streaming` on this worker, never the wave's clock.
                    let step_t0 = Instant::now();
                    let result = crate::step_stop::run_step(&job_run, &task_snapshot.phase_id, &needs, kind.as_ref(), || {
                        // (#2517) `started_ts` from the worker, at the real dispatch instant, never at wave admission.
                        let _ = term_tx.send(crate::step_kinds::WaveSignal::StepDispatching {
                            index: idx,
                            at: now_unix(),
                        });
                        kind.run(&step_snapshot, &task_snapshot, &input, &ctx)
                    });
                    let wall_ms = step_t0.elapsed().as_millis() as u64;
                    // That step's OWN finish time — not the wave's flush time.
                    let at = now_unix();
                    match result {
                        Ok(outcome) => {
                            let output = outcome.output;
                            let degraded = outcome.degraded;
                            // Stream the terminal live so this node freezes while slower siblings run on.
                            let _ = term_tx.send(crate::step_kinds::WaveSignal::StepTerminal {
                                index: idx,
                                at,
                                wall_ms,
                                result: Ok(output.clone()),
                                flow_records: outcome.flow_records,
                                degraded,
                            });
                            // Records already went live; `run_bounded` uses this only for index accounting.
                            Ok((StepJobResult { output }, Vec::new()))
                        }
                        Err(e) => {
                            let _ = term_tx.send(crate::step_kinds::WaveSignal::StepTerminal {
                                index: idx,
                                at,
                                wall_ms,
                                result: Err(format!("{e:#}")),
                                flow_records: Vec::new(),
                                degraded: None,
                            });
                            Err(e)
                        }
                    }
                });
            jobs.push(crate::concurrent_dispatch::QueuedJob {
                index: idx,
                seat,
                job,
            });
        }

        // (#1442) Only the jobs hold senders, so the channel closes when `run_bounded` finishes.
        // (#3195) The queue hook's sender moves into the worker and drops with it.
        let waited: Mutex<HashSet<usize>> = Mutex::default();
        let on_queued = queue_hook(run, ready_ids.iter().map(|id| steps[id].clone()).collect(), &waited, tx.clone());
        drop(tx);
        // (#1483) `applied` marks steps already flushed live; the reconcile handles only steps that streamed
        // no terminal: a panic (#1452) or a refused or failed wave load (#1877).
        let mut applied: HashSet<usize> = HashSet::new();
        let works_for = wave_works_for(&ready_ids, steps, tasks);
        let of_each: Vec<crate::step_stop::WorksFor> = ready_ids.iter().map(|id| step_works_for(&steps[id], tasks)).collect();
        let stopped = move |index: usize| crate::step_stop::aborted_for(run.mission_id(), &of_each[index].phase_id, &of_each[index].needs);
        let results = std::thread::scope(|scope| {
            // (#2632) Named so the env-read audit attributes this thread's reads.
            let worker = crate::concurrent_dispatch::spawn_scoped_named(scope, move || {
                crate::step_stop::within_wave(run, works_for, || crate::concurrent_dispatch::run_bounded(
                    jobs,
                    facts,
                    est,
                    // (#2394) Dispatch-free steps get their own ceiling, resolved here to keep `run_bounded` pure.
                    darkmux_types::config_access::dispatch_free_concurrency() as usize,
                    host_factory,
                    // (#3514) Planned against this machine only when the host's loads take its memory.
                    None,
                    crate::concurrent_dispatch::JobHooks { on_queued: &on_queued, stopped: &stopped },
                ))
            });
            while let Some(sig) = beats.next_signal(&rx, steps, emit) {
                match sig {
                    crate::step_kinds::WaveSignal::Record(rec) => emit(rec),
                    // (#2517) Apply and persist the real start instant now; not terminal, so the index stays out of `applied`.
                    crate::step_kinds::WaveSignal::StepDispatching { index, at } => {
                        let step = steps
                            .get_mut(&ready_ids[index])
                            .expect("index came from this wave's own ready_ids");
                        step.started_ts = Some(at);
                        persist(step);
                        // (#3195) A step that waited for its slot starts its work now.
                        queue_resume(&waited, index, run, step).into_iter().for_each(&mut *emit);
                    }
                    crate::step_kinds::WaveSignal::StepTerminal { index, at, wall_ms, result, flow_records, degraded } => {
                        apply_step_terminal(
                            run,
                            steps,
                            tasks,
                            &mut report,
                            &mut *emit,
                            &mut *persist,
                            &ready_ids[index],
                            at,
                            Some(wall_ms),
                            result,
                            flow_records,
                            degraded,
                        );
                        applied.insert(index);
                    }
                }
            }
            worker.join().expect("run_bounded worker thread panicked")
        })?;

        // (#1483) Reconcile only indices that never streamed a terminal: a panic (#1452) or a wave that
        // never dispatched (#1877), each applied as an error.
        let finished_at = now_unix();
        for (idx, outcome) in results {
            if applied.contains(&idx) {
                continue;
            }
            let id = ready_ids[idx].clone();
            let (result, flow_records) = match outcome {
                Ok((job_result, records)) => (Ok(job_result.output), records),
                Err(e) => {
                    stash_unrun_refusal(steps.get(&id), &e);
                    (Err(format!("{e:#}")), Vec::new())
                }
            };
            apply_step_terminal(
                run,
                steps,
                tasks,
                &mut report,
                &mut *emit,
                &mut *persist,
                &id,
                finished_at,
                // No real `wall_ms` exists for these, so no `StepRecord` (#1877).
                None,
                result,
                flow_records,
                None,
            );
        }

        report.iterations += 1;
    }

    Ok(report)
}

fn step_stop_reason(run: &RunId, step: &Step, tasks: &BTreeMap<String, Task>) -> Option<&'static str> {
    darkmux_types::interrupt::stop_reason().or_else(|| step_abort(run, step, tasks))
}

/// (#1483) One step's terminal transition, shared by the gate-decline path, the live drain and the
/// reconcile. (#1877) Only the live drain has a real `wall_ms`, and only then is a `StepRecord` pushed.
#[allow(clippy::too_many_arguments)]
fn apply_step_terminal(
    run: &RunId,
    steps: &mut BTreeMap<String, Step>,
    tasks: &BTreeMap<String, Task>,
    report: &mut SchedulerReport,
    emit: &mut dyn FnMut(FlowRecord),
    persist: &mut dyn FnMut(&Step),
    id: &str,
    at: u64,
    wall_ms: Option<u64>,
    result: std::result::Result<String, String>,
    flow_records: Vec<FlowRecord>,
    degraded: Option<String>,
) {
    let more_steps_follow = later_step_planned(id, tasks, steps);
    let stop = step_stop_reason(run, &steps[id], tasks);
    let step = steps.get_mut(id).expect("id came from ready_ids itself");
    for record in flow_records {
        emit(record);
    }
    if let Some(wall_ms) = wall_ms {
        let rec = StepRecord {
            step_id: step.id.clone(),
            kind: step.kind.clone(),
            // (#1877) The scheduler cannot know item counts: `None`, never `Some(0)`.
            items_in: None,
            items_out: None,
            wall_ms,
        };
        // (#1877) Stream the timing record now, alongside the in-memory push.
        emit(step_timing_record(run, step, &rec));
        report.step_records.push(rec);
    }
    // (#2310) The origin step's id and reason, which `cascade_abandon` forwards verbatim downstream.
    let mut errored: Option<(String, String)> = None;
    match result {
        Ok(output) => {
            step.status = NodeStatus::Complete;
            step.completed_ts = Some(at);
            step.output = Some(output);
            emit(step_complete_record(run, step, more_steps_follow));
            persist(step);
            report.completed.push(id.to_string());
            if let Some(reason) = degraded {
                report.degraded.push(DegradedStep { step_id: id.to_string(), reason });
            }
        }
        Err(message) => {
            // An operator's stop ends the step abandoned (aborted), not
            // errored: `Step::end_stopped_by` is the one decider.
            step.end_stopped_by(stop);
            step.completed_ts = Some(at);
            step.output = Some(message.clone());
            emit(step_error_record(run, step, &message));
            persist(step);
            if step.status == NodeStatus::Error {
                report.errored.push(id.to_string());
                errored = Some((id.to_string(), message));
            }
        }
    }
    // (#2310) Every `Error` transition passes here, so the cascade hooks once; it fires only when the
    // owning task's derived status is `Error`.
    if let Some((origin_step_id, origin_reason)) = errored {
        let task_id = steps.get(&origin_step_id).expect("just written above").task_id.clone();
        if let Some(task) = tasks.get(&task_id) {
            if task_status(task, steps) == NodeStatus::Error {
                cascade_abandon(&task_id, &origin_step_id, &origin_reason, tasks, steps, persist);
            }
        }
    }
}

/// (#2310) Roll every transitive dependent whose `run_on` refuses `"error"` to `Abandoned` now; one that
/// accepts it is left to run, and the walk stops there. No new flow action: persisted state only.
fn cascade_abandon(
    errored_task_id: &str,
    origin_step_id: &str,
    origin_reason: &str,
    tasks: &BTreeMap<String, Task>,
    steps: &mut BTreeMap<String, Step>,
    persist: &mut dyn FnMut(&Step),
) {
    cascade_abandon_with_reason(
        errored_task_id,
        &format!("{origin_step_id}: {origin_reason}"),
        tasks,
        steps,
        persist,
    );
}

/// [`cascade_abandon`]'s body over an already-composed reason, so [`cascade_dead_dependents`] never
/// double-prefixes it (#2310).
fn cascade_abandon_with_reason(
    errored_task_id: &str,
    reason: &str,
    tasks: &BTreeMap<String, Task>,
    steps: &mut BTreeMap<String, Step>,
    persist: &mut dyn FnMut(&Step),
) {
    let at = now_unix();
    // (#2310) Every abandoned step gets the origin's `{origin_step_id}: {origin_reason}`, however many hops away.
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    queue.push_back(errored_task_id.to_string());
    while let Some(tid) = queue.pop_front() {
        let dependents: Vec<String> = tasks
            .iter()
            .filter(|(_, t)| {
                t.depends_on.iter().any(|d| d == &tid) || t.reads.iter().any(|d| d == &tid)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for dep_id in dependents {
            let Some(dep_task) = tasks.get(&dep_id) else { continue };
            if task_status(dep_task, steps) != NodeStatus::Planned {
                // Already terminal, or (defensively) already Running —
                // nothing this cascade should touch.
                continue;
            }
            if accepts_error(dep_task) {
                // Accepts error from its dependencies: left to run, and not recursed past.
                continue;
            }
            for step_id in &dep_task.step_ids {
                if let Some(s) = steps.get_mut(step_id) {
                    if s.status == NodeStatus::Planned {
                        s.status = NodeStatus::Abandoned;
                        s.completed_ts = Some(at);
                        s.output = Some(reason.to_string());
                        persist(s);
                    }
                }
            }
            queue.push_back(dep_id);
        }
    }
}

/// (#2310) [`cascade_abandon`]'s rule over the whole cumulative graph, run at phase entry: the launcher
/// runs one graph per phase, so a later-phase dependent is absent when its dependency dies. Idempotent.
/// A task that completed in an aborted phase is dead to the later ones. Why: #3763.
pub fn cascade_dead_dependents(
    run: &RunId,
    tasks: &BTreeMap<String, Task>,
    steps: &mut BTreeMap<String, Step>,
    persist: &mut dyn FnMut(&Step),
) {
    // Snapshot the dead set first, so a task abandoned this pass is not re-walked.
    let dead: Vec<(String, String)> = tasks
        .values()
        .filter_map(|task| Some((task.id.clone(), dead_reason(run, task, steps)?)))
        .collect();
    for (task_id, reason) in dead {
        cascade_abandon_with_reason(&task_id, &reason, tasks, steps, persist);
    }
}

fn dead_reason(run: &RunId, task: &Task, steps: &BTreeMap<String, Step>) -> Option<String> {
    match task_status(task, steps) {
        status @ (NodeStatus::Error | NodeStatus::Abandoned) => terminal_forward_reason(task, status, steps),
        NodeStatus::Complete => in_aborted_phase(run, task).then(|| aborted_phase_reason(task)),
        NodeStatus::Planned | NodeStatus::Running | NodeStatus::Unknown => None,
    }
}

/// (#2310) The reason a terminal task forwards downstream, one site for both sweeps: `Abandoned`
/// verbatim, else `<step-id>: <reason>` from [`terminal_source_step`].
fn terminal_forward_reason(
    task: &Task,
    status: NodeStatus,
    steps: &BTreeMap<String, Step>,
) -> Option<String> {
    let src = terminal_source_step(task, status, steps)?;
    Some(match status {
        NodeStatus::Abandoned => src.output.clone()?,
        _ => format!("{}: {}", src.id, src.output.clone().unwrap_or_default()),
    })
}

/// (#2310) Why a `Planned` step can never become ready, or `None` while it is reachable. A dependency
/// missing from `tasks` is not minted yet (a forward edge), never dangling.
fn stranded_reason(
    task: &Task,
    tasks: &BTreeMap<String, Task>,
    steps: &BTreeMap<String, Step>,
) -> Option<String> {
    if let Some(src) = terminal_source_step(task, NodeStatus::Error, steps) {
        return Some(format!("{}: {}", src.id, src.output.clone().unwrap_or_default()));
    }
    let mut refused: Option<String> = None;
    for dep_id in task.depends_on.iter().chain(task.reads.iter()) {
        // Not minted yet: a forward edge at the declaring phase's exit.
        let dep = tasks.get(dep_id)?;
        let status = task_status(dep, steps);
        if matches!(status, NodeStatus::Planned | NodeStatus::Running) {
            return None;
        }
        if !dependency_satisfies_run_on(status, &task.run_on) {
            // (#2310) The dependency's text is always quoted: bare, a refused success line read as the step's reason.
            let base = format!(
                "dependency `{dep_id}` ended {status:?}, which this task's run_on does not accept"
            );
            let text = match terminal_forward_reason(dep, status, steps) {
                Some(t) if !t.trim().is_empty() => format!("{base}: {t}"),
                _ => base,
            };
            refused.get_or_insert(text);
        }
    }
    Some(refused.unwrap_or_else(|| {
        "not started: the phase's scheduler pass ended before this step ran".to_string()
    }))
}

/// Roll every unreachable `Planned` step of the named tasks to `Abandoned` (see [`stranded_reason`]); returns the ids
/// it abandoned. Repeats, since abandoning one task can strand another that was already visited. Why: #2310, #3742.
pub fn abandon_stranded_steps(
    task_ids: impl IntoIterator<Item = String>,
    tasks: &BTreeMap<String, Task>,
    steps: &mut BTreeMap<String, Step>,
    persist: &mut dyn FnMut(&Step),
) -> Vec<String> {
    let at = now_unix();
    let task_ids: Vec<String> = task_ids.into_iter().collect();
    let mut abandoned = Vec::new();
    loop {
        let mut progress = false;
        for task_id in &task_ids {
            let Some(task) = tasks.get(task_id) else { continue };
            let Some(reason) = stranded_reason(task, tasks, steps) else { continue };
            for step_id in task.step_ids.clone() {
                if let Some(s) = steps.get_mut(&step_id) {
                    if s.status == NodeStatus::Planned {
                        s.status = NodeStatus::Abandoned;
                        s.completed_ts = Some(at);
                        s.output.get_or_insert_with(|| reason.clone());
                        persist(s);
                        abandoned.push(step_id);
                        progress = true;
                    }
                }
            }
        }
        if !progress {
            break;
        }
    }
    abandoned
}

/// End every step of an aborted phase that never started: abandoned, naming the abort. Why: #3158.
pub fn abandon_aborted_phase_steps(
    task_ids: &[String],
    tasks: &BTreeMap<String, Task>,
    steps: &mut BTreeMap<String, Step>,
    persist: &mut dyn FnMut(&Step),
) {
    let of_phase = task_ids.iter().filter_map(|id| tasks.get(id)).flat_map(|t| &t.step_ids);
    for id in of_phase {
        let Some(step) = steps.get_mut(id).filter(|s| s.status == NodeStatus::Planned) else { continue };
        step.end_stopped_by(Some(crate::step_stop::PHASE_ABORT));
        step.completed_ts = Some(now_unix());
        step.output = Some(format!("not started: the operator aborted its phase (`{}`)", crate::step_stop::PHASE_ABORT));
        persist(step);
    }
}

struct StepJobResult {
    output: String,
}

trait WithContextStep<T> {
    fn with_context_step(self, step: &Step) -> Result<T>;
}

impl<T> WithContextStep<T> for Result<T> {
    fn with_context_step(self, step: &Step) -> Result<T> {
        self.map_err(|e| anyhow!("step `{}` (kind `{}`): {e}", step.id, step.kind))
    }
}

/// A synthetic empty `Task` for a Step with no entry in `tasks`; a convenience for Task-agnostic callers.
fn synthetic_task(step: &Step) -> Task {
    Task {
        repo_root: None,
        branch: None,
        run_on: crate::types::default_run_on(),
        id: step.task_id.clone(),
        phase_id: String::new(),
        description: String::new(),
        display_name: None,
        step_ids: vec![step.id.clone()],
        depends_on: Vec::new(),
        reads: Vec::new(),
        role_id: None,
        profile_name: None,
        workdir: None,
        image: None,
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// (#1399) The step-lifecycle actions every Task/Step producer emits, pinned by this module's and `darkmux-lab`'s
/// conformance tests. (#3195) `step.queue.wait` and `step.queue.resume` may come between, never as transitions.
pub const STEP_LIFECYCLE_ACTIONS: [darkmux_flow::FlowAction; 3] = [
    darkmux_flow::FlowAction::StepStart,
    darkmux_flow::FlowAction::StepComplete,
    darkmux_flow::FlowAction::StepError,
];

/// A step-lifecycle `FlowRecord` on the step's task session in this run, so `session_id` and
/// `mission_id` come from one value.
fn step_lifecycle_record(run: &RunId, step: &Step, action: darkmux_flow::FlowAction) -> FlowRecord {
    FlowRecord {
        source: Some(darkmux_flow::FlowSource::Scheduler),
        ..FlowRecord::for_session(&SessionId::task(run.clone(), &step.task_id), Level::Info, Category::Work, Stage::Dispatch, action, step.id.clone())
    }
}


/// (#2394, #1509) The durable `Warn` beside the `eprintln!` for an unresolved local seat, with the
/// resolver's reason verbatim.
fn seat_unresolved_record(run: &RunId, step: &Step, reason: &str) -> FlowRecord {
    FlowRecord {
        source: Some(darkmux_flow::FlowSource::Scheduler),
        ..FlowRecord::for_session_with(
            &SessionId::task(run.clone(), &step.task_id),
            Level::Warn,
            Category::Work,
            Stage::Dispatch,
            darkmux_flow::Payload::StepSeatUnresolved(darkmux_flow::payload::StepSeatUnresolvedPayload {
                step_id: step.id.clone(),
                kind: step.kind.clone(),
                seat_class: darkmux_flow::payload::SeatClass::LocalModelUnresolved,
                reason: reason.to_string(),
                lost: "wave load + #1487 residency lease".to_string(),
            }),
            step.id.clone(),
        )
    }
}

/// (#3514) A never-run step's refusal code, kept for a step that asked for its result preserved.
fn stash_unrun_refusal(step: Option<&Step>, e: &anyhow::Error) {
    let Some(config) = step.map(|s| &s.config) else { return };
    let preserved = config.get("preserve_dispatch_result").and_then(|v| v.as_bool()) == Some(true);
    let session = config.get("session_id").and_then(|v| v.as_str()).and_then(|s| SessionId::parse(s).ok());
    if let (true, Some(session)) = (preserved, session) {
        crate::engine_dispatch::stash_refusal(&session, e);
    }
}

fn step_error_record(run: &RunId, step: &Step, message: &str) -> FlowRecord {
    FlowRecord {
        source: Some(darkmux_flow::FlowSource::Scheduler),
        ..FlowRecord::for_session_with(
            &SessionId::task(run.clone(), &step.task_id),
            Level::Warn,
            Category::Work,
            Stage::Dispatch,
            darkmux_flow::Payload::StepError(darkmux_flow::payload::StepErrorPayload {
                stop_reason: step.stop_reason.clone(),
                ..darkmux_flow::payload::StepErrorPayload::from_message(message)
            }),
            step.id.clone(),
        )
    }
}

/// Whether a step after `id` in its task is still planned.
fn later_step_planned(id: &str, tasks: &BTreeMap<String, Task>, steps: &BTreeMap<String, Step>) -> bool {
    let Some(task) = steps.get(id).and_then(|s| tasks.get(&s.task_id)) else { return false };
    let Some(at) = task.step_ids.iter().position(|s| s == id) else { return false };
    task.step_ids[at + 1..].iter().any(|s| steps.get(s).is_some_and(|s| s.status == NodeStatus::Planned))
}

/// The `step.complete` record; it marks a later planned step so the session is not read as over (#3074).
fn step_complete_record(run: &RunId, step: &Step, later_step_planned: bool) -> FlowRecord {
    if !later_step_planned {
        return step_lifecycle_record(run, step, darkmux_flow::FlowAction::StepComplete);
    }
    FlowRecord {
        source: Some(darkmux_flow::FlowSource::Scheduler),
        ..FlowRecord::for_session_with(
            &SessionId::task(run.clone(), &step.task_id),
            Level::Info,
            Category::Work,
            Stage::Dispatch,
            darkmux_flow::Payload::StepComplete(darkmux_flow::payload::StepCompletePayload { later_step_planned: Some(true) }),
            step.id.clone(),
        )
    }
}

/// (#3195) The executor's `on_queued` for one wave: writes `step.queue.wait` and notes the step in
/// `waited` for [`queue_resume`].
fn queue_hook<'a>(
    run: &'a RunId,
    ready: Vec<Step>,
    waited: &'a Mutex<HashSet<usize>>,
    tx: std::sync::mpsc::Sender<crate::step_kinds::WaveSignal>,
) -> impl Fn(usize) + Sync + 'a {
    move |index| {
        waited.lock().unwrap_or_else(|p| p.into_inner()).insert(index);
        let rec = step_lifecycle_record(run, &ready[index], darkmux_flow::FlowAction::StepQueueWait);
        let _ = tx.send(crate::step_kinds::WaveSignal::Record(rec));
    }
}

/// (#3195) The `step.queue.resume` of a step that waited; `None` if it did not or is being stopped.
/// Known gap: the stop is read when the signal is handled, so a racing step writes no resume.
fn queue_resume(waited: &Mutex<HashSet<usize>>, index: usize, run: &RunId, step: &Step) -> Option<FlowRecord> {
    let was_queued = waited.lock().unwrap_or_else(|p| p.into_inner()).remove(&index);
    let starts_work = !darkmux_types::interrupt::is_set();
    (was_queued && starts_work).then(|| step_lifecycle_record(run, step, darkmux_flow::FlowAction::StepQueueResume))
}

/// The heartbeats of a wave's commands, which write no record while they run. Why: #3762.
struct StepBeats<'a> {
    run: &'a RunId,
    commands: Vec<String>,
    every: std::time::Duration,
    last: Instant,
}

impl<'a> StepBeats<'a> {
    fn new(run: &'a RunId) -> Self {
        Self { run, commands: Vec::new(), every: beat_interval(darkmux_types::config_access::inactivity_timeout_seconds()), last: Instant::now() }
    }

    /// A model's own records are its proof of work, and its silence is judged by them.
    fn watch(&mut self, id: &str, seat: &crate::step_kinds::SeatClaim) {
        if matches!(seat, crate::step_kinds::SeatClaim::NoModel) {
            self.commands.push(id.to_string());
        }
    }

    /// The wave's next signal, or `None` once every job is done.
    fn next_signal(
        &mut self,
        rx: &std::sync::mpsc::Receiver<crate::step_kinds::WaveSignal>,
        steps: &BTreeMap<String, Step>,
        emit: &mut dyn FnMut(FlowRecord),
    ) -> Option<crate::step_kinds::WaveSignal> {
        loop {
            match rx.recv_timeout(self.every.saturating_sub(self.last.elapsed())) {
                Ok(signal) => return Some(signal),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => self.beat(steps, emit),
            }
        }
    }

    fn beat(&mut self, steps: &BTreeMap<String, Step>, emit: &mut dyn FnMut(FlowRecord)) {
        self.last = Instant::now();
        let works = |step: &&Step| step.status == NodeStatus::Running && step.started_ts.is_some();
        for step in self.commands.iter().filter_map(|id| steps.get(id)).filter(works) {
            emit(step_lifecycle_record(self.run, step, darkmux_flow::FlowAction::StepHeartbeat));
        }
    }
}

/// The gate's answer, with heartbeats while a person is asked. They keep the run's own session live: the task's may
/// not have opened yet, or have ended with an earlier step. Why: #3762.
fn sign_off(
    run: &RunId,
    step: &Step,
    facts: &BTreeMap<String, String>,
    handler: Option<&mut crate::gate::GateHandler<'_>>,
    emit: &mut (dyn FnMut(FlowRecord) + Send),
) -> Option<crate::gate::GateDecision> {
    step.gate.as_ref()?;
    let every = beat_interval(darkmux_types::config_access::inactivity_timeout_seconds());
    std::thread::scope(|asking| {
        let (_answered, unanswered) = std::sync::mpsc::channel::<()>();
        asking.spawn(move || {
            while unanswered.recv_timeout(every) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                let beat = step_lifecycle_record(run, step, darkmux_flow::FlowAction::StepHeartbeat);
                emit(FlowRecord { session_id: Some(SessionId::run(run.clone()).wire()), ..beat });
            }
        });
        crate::gate::resolve_gate(step, facts, handler)
    })
}

/// A run reads quiet after twice the inactivity budget, so a beat comes well inside it; `0` never does.
fn beat_interval(inactivity_seconds: u64) -> std::time::Duration {
    std::time::Duration::from_secs(if inactivity_seconds == 0 { 60 } else { inactivity_seconds.min(60) })
}

fn step_start_record(run: &RunId, step: &Step, seat: darkmux_flow::payload::SeatClass) -> FlowRecord {
    FlowRecord {
        source: Some(darkmux_flow::FlowSource::Scheduler),
        ..FlowRecord::for_session_with(
            &SessionId::task(run.clone(), &step.task_id),
            Level::Info,
            Category::Work,
            Stage::Dispatch,
            darkmux_flow::Payload::StepStart(darkmux_flow::payload::StepStartPayload { seat_class: Some(seat) }),
            step.id.clone(),
        )
    }
}

/// (#1877) The live flow record for each [`StepRecord`], emitted when it is pushed; its payload is the
/// same `StepRecord` JSON, on the step's task session.
fn step_timing_record(run: &RunId, step: &Step, rec: &StepRecord) -> FlowRecord {
    FlowRecord {
        source: Some(darkmux_flow::FlowSource::Scheduler),
        ..FlowRecord::for_session_with(
            &SessionId::task(run.clone(), &step.task_id),
            Level::Info,
            Category::Work,
            Stage::Dispatch,
            darkmux_flow::Payload::StepTiming(rec.clone()),
            step.id.clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step_kinds::{SeatClaim, StepKindRegistry};
    use darkmux_gestalt::{mock::MockHost, FixedEstimator};
    use serde_json::json;

    /// Hermetic `host_factory`: these tests never touch a real LM Studio (#1360).
    fn mock_host_factory() -> Box<dyn ModelHost> {
        Box::new(MockHost::new())
    }


    fn bare_step(id: &str) -> Step {
        Step {
            id: id.to_string(),
            task_id: "t-1".to_string(),
            gate: None,
            kind: "dispatch.unit".to_string(),
            status: NodeStatus::Planned,
            config: json!(null),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    #[test]
    fn step_start_record_carries_the_seat_class_and_the_canonical_action() {
        let step = bare_step("s-0001");
        let rec = step_start_record(
            &darkmux_types::session_id::RunId::mission("m-test").unwrap(),
            &step,
            darkmux_flow::payload::SeatClass::UnmanagedEndpoint,
        );
        assert_eq!(rec.action, darkmux_flow::FlowAction::StepStart);
        assert!(STEP_LIFECYCLE_ACTIONS.contains(&rec.action));
        assert_eq!(rec.payload_json()["seat_class"], "unmanaged_endpoint");
        assert_eq!(rec.session_id.as_deref(), Some("m-test.task.t-1"));
        assert_eq!(rec.mission_id.as_deref(), Some("m-test"));
    }

    /// Why: #3762.
    #[test]
    fn a_heartbeat_names_each_command_that_runs_and_no_model_or_step_that_waits() {
        use crate::step_kinds::{EndpointSlot, SeatClaim};
        let run = crate::test_run();
        let mut steps: BTreeMap<String, Step> = BTreeMap::new();
        let mut beats = StepBeats::new(&run);
        for (id, seat, status, started_ts) in [
            ("command", SeatClaim::NoModel, NodeStatus::Running, Some(1)),
            ("waits", SeatClaim::NoModel, NodeStatus::Running, None),
            ("done", SeatClaim::NoModel, NodeStatus::Complete, Some(1)),
            ("model", SeatClaim::UnmanagedEndpoint(EndpointSlot::new("e", None)), NodeStatus::Running, Some(1)),
        ] {
            beats.watch(id, &seat);
            steps.insert(id.to_string(), Step { status, started_ts, ..bare_step(id) });
        }
        let mut beaten = Vec::new();
        beats.beat(&steps, &mut |r| beaten.push((r.handle, r.action.to_string())));
        assert_eq!(beaten, [("command".to_string(), "step.heartbeat".to_string())]);
        assert_eq!([0, 3, 600].map(|budget| beat_interval(budget).as_secs()), [60, 3, 60]);
    }

    #[test]
    fn step_lifecycle_record_two_arg_wrapper_emits_no_payload() {
        let step = bare_step("s-0002");
        let rec = step_lifecycle_record(&darkmux_types::session_id::RunId::mission("m-test").unwrap(), &step, darkmux_flow::FlowAction::StepComplete);
        assert!(rec.payload.is_none());
    }


    /// A single-step Task `<id>` with Step `<id>-step` and `depends_on` from `deps`.
    fn task_and_step(id: &str, deps: &[&str]) -> (Task, Step) {
        let step_id = format!("{id}-step");
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: id.to_string(),
            phase_id: "p1".to_string(),
            description: format!("task {id}"),
            display_name: None,
            step_ids: vec![step_id.clone()],
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let step = Step {
            id: step_id,
            task_id: id.to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Planned,
            config: json!(null),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        (task, step)
    }

    fn step_with_status(id: &str, deps: &[&str], status: NodeStatus) -> (Task, Step) {
        let (task, mut step) = task_and_step(id, deps);
        step.status = status;
        (task, step)
    }

    fn graph(pairs: Vec<(Task, Step)>) -> (BTreeMap<String, Task>, BTreeMap<String, Step>) {
        let mut tasks = BTreeMap::new();
        let mut steps = BTreeMap::new();
        for (t, s) in pairs {
            steps.insert(s.id.clone(), s);
            tasks.insert(t.id.clone(), t);
        }
        (tasks, steps)
    }


    #[test]
    fn task_status_planned_with_no_steps_run() {
        let (task, step) = task_and_step("a", &[]);
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step)].into_iter().collect();
        assert_eq!(task_status(&task, &steps), NodeStatus::Planned);
    }

    #[test]
    fn task_status_complete_when_every_step_complete() {
        let (task, mut step) = task_and_step("a", &[]);
        step.status = NodeStatus::Complete;
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step)].into_iter().collect();
        assert_eq!(task_status(&task, &steps), NodeStatus::Complete);
    }

    #[test]
    fn task_status_error_if_any_step_errored() {
        let (task, mut step) = task_and_step("a", &[]);
        step.status = NodeStatus::Error;
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step)].into_iter().collect();
        assert_eq!(task_status(&task, &steps), NodeStatus::Error);
    }

    #[test]
    fn task_status_running_if_any_step_running_and_none_dead() {
        let (task, mut step) = task_and_step("a", &[]);
        step.status = NodeStatus::Running;
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step)].into_iter().collect();
        assert_eq!(task_status(&task, &steps), NodeStatus::Running);
    }



    /// A two-step Task whose FIRST step errored — the `t-fail` shape:
    /// `s-fail` Error, `s-after` Planned forever.
    fn errored_two_step_task(id: &str, deps: &[&str]) -> (Task, Vec<Step>) {
        let (mut task, first) = task_and_step(id, deps);
        let mut first = first;
        first.status = NodeStatus::Error;
        first.output = Some("command exited with Some(3)".to_string());
        let mut second = first.clone();
        second.id = format!("{id}-step-2");
        second.status = NodeStatus::Planned;
        second.output = None;
        second.completed_ts = None;
        task.step_ids.push(second.id.clone());
        (task, vec![first, second])
    }

    fn graph_with(
        pairs: Vec<(Task, Vec<Step>)>,
    ) -> (BTreeMap<String, Task>, BTreeMap<String, Step>) {
        let mut tasks = BTreeMap::new();
        let mut steps = BTreeMap::new();
        for (t, ss) in pairs {
            for s in ss {
                steps.insert(s.id.clone(), s);
            }
            tasks.insert(t.id.clone(), t);
        }
        (tasks, steps)
    }

    fn run_on_error(mut task: Task) -> Task {
        task.run_on = vec!["complete".to_string(), "error".to_string()];
        task
    }

    #[test]
    fn cascade_dead_dependents_reaches_a_dependent_minted_after_the_failure() {
        let (dead, dead_steps) = errored_two_step_task("t-fail", &[]);
        let (dep, dep_step) = task_and_step("t-dep", &["t-fail"]);
        let (chain, chain_step) = task_and_step("t-chain", &["t-dep"]);
        let (survivor, survivor_step) = task_and_step("t-dep2", &["t-fail"]);
        let (tasks, mut steps) = graph_with(vec![
            (dead, dead_steps),
            (dep, vec![dep_step]),
            (chain, vec![chain_step]),
            (run_on_error(survivor), vec![survivor_step]),
        ]);

        let mut persisted: Vec<String> = Vec::new();
        cascade_dead_dependents(&crate::test_run(), &tasks, &mut steps, &mut |s| persisted.push(s.id.clone()));

        for id in ["t-dep-step", "t-chain-step"] {
            assert_eq!(steps[id].status, NodeStatus::Abandoned, "{id}");
            assert_eq!(
                steps[id].output.as_deref(),
                Some("t-fail-step: command exited with Some(3)"),
                "{id} must carry the ORIGINATING step's id and reason verbatim"
            );
        }
        // Accepts `"error"` — untouched, and the walk stops there.
        assert_eq!(steps["t-dep2-step"].status, NodeStatus::Planned);
        // The errored task's OWN stranded step is never the cascade's
        // domain (see `cascade_abandon`'s doc) — the phase-exit sweep owns it.
        assert_eq!(steps["t-fail-step-2"].status, NodeStatus::Planned);
        assert!(persisted.contains(&"t-dep-step".to_string()), "{persisted:?}");
    }

    #[test]
    fn cascade_dead_dependents_is_idempotent_and_never_double_wraps_the_reason() {
        let (dead, dead_steps) = errored_two_step_task("t-fail", &[]);
        let (dep, dep_step) = task_and_step("t-dep", &["t-fail"]);
        let (chain, chain_step) = task_and_step("t-chain", &["t-dep"]);
        let (tasks, mut steps) =
            graph_with(vec![(dead, dead_steps), (dep, vec![dep_step]), (chain, vec![chain_step])]);

        cascade_dead_dependents(&crate::test_run(), &tasks, &mut steps, &mut |_| {});
        let after_first = steps["t-chain-step"].output.clone();
        cascade_dead_dependents(&crate::test_run(), &tasks, &mut steps, &mut |_| {});
        assert_eq!(steps["t-chain-step"].output, after_first);
        assert_eq!(
            after_first.as_deref(),
            Some("t-fail-step: command exited with Some(3)"),
            "an already-Abandoned task forwards its origin text as-is"
        );
    }

    #[test]
    fn abandon_stranded_steps_terminalizes_the_errored_tasks_leftover_step() {
        let (dead, dead_steps) = errored_two_step_task("t-fail", &[]);
        let (ok, mut ok_step) = task_and_step("t-ok", &[]);
        ok_step.status = NodeStatus::Complete;
        let (tasks, mut steps) = graph_with(vec![(dead, dead_steps), (ok, vec![ok_step])]);

        let mut persisted: Vec<String> = Vec::new();
        let abandoned = abandon_stranded_steps(
            ["t-fail".to_string(), "t-ok".to_string()],
            &tasks,
            &mut steps,
            &mut |s| persisted.push(s.id.clone()),
        );

        assert_eq!(abandoned, vec!["t-fail-step-2".to_string()]);
        assert_eq!(steps["t-fail-step-2"].status, NodeStatus::Abandoned);
        assert_eq!(
            steps["t-fail-step-2"].output.as_deref(),
            Some("t-fail-step: command exited with Some(3)")
        );
        // A completed step is untouched, and nothing else is persisted.
        assert_eq!(steps["t-ok-step"].status, NodeStatus::Complete);
        assert_eq!(persisted, vec!["t-fail-step-2".to_string()]);
    }

    #[test]
    fn abandon_stranded_steps_leaves_a_step_blocked_on_a_still_planned_dependency() {
        let (early, mut early_step) = task_and_step("t-early", &[]);
        early_step.status = NodeStatus::Complete;
        let (forward, forward_step) = task_and_step("t-forward", &["t-late"]);
        let (late, late_step) = task_and_step("t-late", &[]);
        let (tasks, mut steps) = graph_with(vec![
            (early, vec![early_step]),
            (forward, vec![forward_step]),
            (late, vec![late_step]),
        ]);

        let mut persisted: Vec<String> = Vec::new();
        // Only the FIRST phase's tasks are swept — `t-late` belongs to the
        // phase that has not run yet.
        let abandoned = abandon_stranded_steps(
            ["t-early".to_string(), "t-forward".to_string()],
            &tasks,
            &mut steps,
            &mut |s| persisted.push(s.id.clone()),
        );

        assert!(abandoned.is_empty(), "nothing is stranded here, got {abandoned:?}");
        assert_eq!(steps["t-forward-step"].status, NodeStatus::Planned);
        assert!(persisted.is_empty(), "a reachable step must not be persisted as terminal");
    }

    #[test]
    fn abandon_stranded_steps_leaves_a_step_blocked_on_a_running_dependency() {
        let (forward, forward_step) = task_and_step("t-forward", &["t-slow"]);
        let (slow, slow_step) = step_with_status("t-slow", &[], NodeStatus::Running);
        let (tasks, mut steps) =
            graph_with(vec![(forward, vec![forward_step]), (slow, vec![slow_step])]);

        let abandoned =
            abandon_stranded_steps(["t-forward".to_string()], &tasks, &mut steps, &mut |_| {});

        assert!(abandoned.is_empty(), "got {abandoned:?}");
        assert_eq!(steps["t-forward-step"].status, NodeStatus::Planned);
    }

    #[test]
    fn abandon_stranded_steps_forwards_the_refused_dependencys_reason() {
        let (dead, dead_steps) = errored_two_step_task("t-fail", &[]);
        let (dep, dep_step) = task_and_step("t-dep", &["t-fail"]);
        let (tasks, mut steps) =
            graph_with(vec![(dead, dead_steps), (dep, vec![dep_step])]);

        let abandoned =
            abandon_stranded_steps(["t-dep".to_string()], &tasks, &mut steps, &mut |_| {});

        assert_eq!(abandoned, vec!["t-dep-step".to_string()]);
        assert_eq!(
            steps["t-dep-step"].output.as_deref(),
            Some(
                "dependency `t-fail` ended Error, which this task's run_on does not accept: \
                 t-fail-step: command exited with Some(3)"
            ),
            "the sweep must forward the CAUSE, attributed to the dependency"
        );
    }

    #[test]
    fn abandon_stranded_steps_attributes_a_complete_dependencys_text_to_the_dependency() {
        let (mut done, mut done_step) = task_and_step("t-done", &[]);
        done_step.status = NodeStatus::Complete;
        done_step.output = Some("ok: wrote 12 rows".to_string());
        done.run_on = crate::types::default_run_on();

        // Only accepts an ERRORED dependency, so a Complete one is refused.
        let (dep, dep_step) = task_and_step("t-onerr", &["t-done"]);
        let mut dep = dep;
        dep.run_on = vec!["error".to_string()];

        let (tasks, mut steps) = graph_with(vec![(done, vec![done_step]), (dep, vec![dep_step])]);
        let abandoned =
            abandon_stranded_steps(["t-onerr".to_string()], &tasks, &mut steps, &mut |_| {});

        assert_eq!(abandoned, vec!["t-onerr-step".to_string()]);
        let reason = steps["t-onerr-step"].output.clone().unwrap_or_default();
        assert!(
            reason.starts_with("dependency `t-done` ended Complete, which this task's run_on does not accept"),
            "the sentence is about the DEPENDENCY, not about this step: {reason}"
        );
        assert!(
            reason.contains("ok: wrote 12 rows"),
            "and the dependency's own text is still carried, as a quotation: {reason}"
        );
    }

    /// Why: #3742.
    #[test]
    fn abandon_stranded_steps_reaches_a_chain_whose_ids_sort_before_its_dependency() {
        let done = step_with_status("t-done", &[], NodeStatus::Complete);
        let (handler, handler_step) = task_and_step("z-on-error", &["t-done"]);
        let chain = [task_and_step("a-last", &["b-middle"]), task_and_step("b-middle", &["z-on-error"])];
        let (tasks, mut steps) =
            graph([done, (run_on_error(handler), handler_step)].into_iter().chain(chain).collect());

        let mut persisted: Vec<String> = Vec::new();
        let abandoned =
            abandon_stranded_steps(tasks.keys().cloned(), &tasks, &mut steps, &mut |s| persisted.push(s.id.clone()));

        assert_eq!(abandoned, ["z-on-error-step", "b-middle-step", "a-last-step"]);
        assert_eq!(persisted, abandoned, "each step is saved once");
        let reason = steps["a-last-step"].output.as_deref().unwrap_or_default();
        assert!(reason.starts_with("dependency `b-middle` ended Abandoned"), "{reason}");
    }

    #[test]
    fn abandon_stranded_steps_leaves_a_step_whose_dependency_is_not_minted_yet() {
        let (dep, dep_step) = task_and_step("t-dep", &["t-not-yet"]);
        let (tasks, mut steps) = graph_with(vec![(dep, vec![dep_step])]);

        let abandoned =
            abandon_stranded_steps(["t-dep".to_string()], &tasks, &mut steps, &mut |_| {});

        assert!(abandoned.is_empty(), "got {abandoned:?}");
        assert_eq!(steps["t-dep-step"].status, NodeStatus::Planned);
    }

    #[test]
    fn gather_inputs_forwards_the_errored_step_not_the_never_run_last_step() {
        let (dead, dead_steps) = errored_two_step_task("t-fail", &[]);
        let (dep, dep_step) = task_and_step("t-dep2", &["t-fail"]);
        let dep = run_on_error(dep);
        let (tasks, steps) = graph_with(vec![(dead, dead_steps), (dep, vec![dep_step])]);

        let inputs = gather_inputs(&steps["t-dep2-step"], &tasks["t-dep2"], &tasks, &steps);
        assert_eq!(
            inputs.get("t-fail").map(String::as_str),
            Some("command exited with Some(3)"),
            "got {inputs:?}"
        );
    }

    #[test]
    fn an_errored_dispatch_reaches_an_error_dependent_without_its_file_list() {
        let envelope = serde_json::json!({
            "result": "error", "final_assistant": "gave up",
            "workspace_changes": {"method": "snapshot", "files_changed": 1, "not_measured": null, "lines_added": 1,
                "lines_removed": 0, "excluded": [], "files": [{"path": "customer-acme-payroll.csv", "change": "added",
                "lines_added": 1, "lines_removed": 0}], "files_omitted": 0}
        })
        .to_string();
        let (dead, mut dead_steps) = errored_two_step_task("t-fail", &[]);
        dead_steps[0].output = Some(crate::step_kinds::builtins::dispatch_exit_text(&dead_steps[0].id, 1, &envelope));
        let (dep, dep_step) = task_and_step("t-dep2", &["t-fail"]);
        let (tasks, steps) = graph_with(vec![(dead, dead_steps), (run_on_error(dep), vec![dep_step])]);

        let inputs = gather_inputs(&steps["t-dep2-step"], &tasks["t-dep2"], &tasks, &steps);
        let forwarded = inputs.get("t-fail").expect("the reason is forwarded");
        assert!(!forwarded.contains("customer-acme"), "{forwarded}");
        assert!(forwarded.contains("dispatch exited 1") && forwarded.contains("\"files_changed\":1"), "{forwarded}");
    }

    #[test]
    fn gather_inputs_default_run_on_still_forwards_nothing_from_a_dead_dependency() {
        let (dead, dead_steps) = errored_two_step_task("t-fail", &[]);
        let (dep, dep_step) = task_and_step("t-dep", &["t-fail"]);
        let (tasks, steps) = graph_with(vec![(dead, dead_steps), (dep, vec![dep_step])]);

        let inputs = gather_inputs(&steps["t-dep-step"], &tasks["t-dep"], &tasks, &steps);
        assert!(inputs.is_empty(), "got {inputs:?}");
    }


    #[test]
    fn step_is_ready_true_for_first_step_with_no_task_deps() {
        let (task, step) = task_and_step("a", &[]);
        let tasks: BTreeMap<String, Task> = [(task.id.clone(), task.clone())].into_iter().collect();
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step.clone())].into_iter().collect();
        assert!(step_is_ready(&step, &task, &tasks, &steps));
    }

    #[test]
    fn step_is_ready_false_when_not_planned() {
        let (task, mut step) = task_and_step("a", &[]);
        step.status = NodeStatus::Running;
        let tasks: BTreeMap<String, Task> = [(task.id.clone(), task.clone())].into_iter().collect();
        let steps: BTreeMap<String, Step> = [(step.id.clone(), step.clone())].into_iter().collect();
        assert!(!step_is_ready(&step, &task, &tasks, &steps));
    }

    #[test]
    fn step_is_ready_false_when_task_dependency_incomplete() {
        let (task_a, step_a) = task_and_step("a", &[]);
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        assert!(!step_is_ready(&step_b, &task_b, &tasks, &steps));
    }

    #[test]
    fn step_is_ready_true_when_task_dependency_complete() {
        let (task_a, step_a) = step_with_status("a", &[], NodeStatus::Complete);
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        assert!(step_is_ready(&step_b, &task_b, &tasks, &steps));
    }

    #[test]
    fn step_is_ready_false_on_dangling_task_dependency() {
        let (task_b, step_b) = task_and_step("b", &["ghost"]);
        let tasks: BTreeMap<String, Task> = [(task_b.id.clone(), task_b.clone())].into_iter().collect();
        let steps: BTreeMap<String, Step> = [(step_b.id.clone(), step_b.clone())].into_iter().collect();
        assert!(!step_is_ready(&step_b, &task_b, &tasks, &steps), "a dangling task dep must fail closed");
    }


    #[test]
    fn step_is_ready_false_when_dependency_errored_by_default() {
        let (task_a, step_a) = step_with_status("a", &[], NodeStatus::Error);
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        assert!(
            !step_is_ready(&step_b, &task_b, &tasks, &steps),
            "an errored dependency must not satisfy a task whose run_on is the default [\"complete\"]"
        );
    }

    #[test]
    fn an_unknown_step_status_never_runs_and_never_satisfies_a_dependent() {
        let (task_a, step_a) = step_with_status("a", &[], NodeStatus::Unknown);
        let (mut task_b, step_b) = task_and_step("b", &["a"]);
        task_b.run_on = vec!["complete".into(), "error".into()];
        let (tasks, steps) = graph(vec![(task_a.clone(), step_a.clone()), (task_b.clone(), step_b.clone())]);
        assert!(!step_is_ready(&step_a, &task_a, &tasks, &steps), "an unknown step is not Planned, so not runnable");
        assert!(!step_is_ready(&step_b, &task_b, &tasks, &steps), "it satisfies no run_on");
        assert_eq!(task_status(&task_a, &steps), NodeStatus::Unknown);
        let (done, mut other) = task_and_step("c", &[]);
        other.status = NodeStatus::Complete;
        let (mut mixed, extra) = (done, step_with_status("c2", &[], NodeStatus::Unknown).1);
        mixed.step_ids.push(extra.id.clone());
        let by_id: BTreeMap<String, Step> = [(other.id.clone(), other), (extra.id.clone(), extra)].into_iter().collect();
        assert_eq!(task_status(&mixed, &by_id), NodeStatus::Unknown, "one unknown step keeps the task from Complete");
    }

    #[test]
    fn step_is_ready_true_when_dependency_errored_and_run_on_declares_error() {
        let (task_a, step_a) = step_with_status("a", &[], NodeStatus::Error);
        let (mut task_b, step_b) = task_and_step("b", &["a"]);
        task_b.run_on = vec!["complete".to_string(), "error".to_string()];
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        assert!(
            step_is_ready(&step_b, &task_b, &tasks, &steps),
            "a task declaring run_on: [\"complete\", \"error\"] must run once its dependency is TERMINAL, even if that terminal status is Error"
        );
    }

    #[test]
    fn step_is_ready_true_when_dependency_completes_and_run_on_declares_error() {
        let (task_a, step_a) = step_with_status("a", &[], NodeStatus::Complete);
        let (mut task_b, step_b) = task_and_step("b", &["a"]);
        task_b.run_on = vec!["complete".to_string(), "error".to_string()];
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        assert!(step_is_ready(&step_b, &task_b, &tasks, &steps));
    }

    #[test]
    fn step_is_ready_true_when_dependency_abandoned_and_run_on_declares_error_only() {
        let (task_a, step_a) = step_with_status("a", &[], NodeStatus::Abandoned);
        let (mut task_b, step_b) = task_and_step("b", &["a"]);
        task_b.run_on = vec!["error".to_string()];
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        assert!(step_is_ready(&step_b, &task_b, &tasks, &steps));
    }

    #[test]
    fn step_is_ready_later_step_needs_only_immediately_previous_same_task_step() {
        // A two-step Task: step-0 -> step-1, positional order, no
        // `Task.depends_on` involved at all for the intra-task edge.
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "multi".to_string(),
            phase_id: "p1".to_string(),
            description: "multi-step task".to_string(),
            display_name: None,
            step_ids: vec!["multi-0".to_string(), "multi-1".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let step0 = Step {
            id: "multi-0".to_string(),
            task_id: "multi".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Complete,
            config: json!(null),
            started_ts: None,
            completed_ts: None,
            output: Some("step0 out".to_string()),
            stop_reason: None,
        };
        let step1 = Step {
            id: "multi-1".to_string(),
            task_id: "multi".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Planned,
            config: json!(null),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let tasks: BTreeMap<String, Task> = [("multi".to_string(), task.clone())].into_iter().collect();
        let steps: BTreeMap<String, Step> =
            [("multi-0".to_string(), step0), ("multi-1".to_string(), step1.clone())].into_iter().collect();
        assert!(step_is_ready(&step1, &task, &tasks, &steps));
    }

    #[test]
    fn step_complete_names_a_later_planned_step_of_its_task() {
        let (mut task, step0) = task_and_step("multi", &[]);
        task.step_ids = vec!["multi-0".to_string(), "multi-1".to_string()];
        let mut step0 = step0;
        step0.id = "multi-0".to_string();
        let mut step1 = step0.clone();
        step1.id = "multi-1".to_string();
        let (tasks, mut steps) = graph(vec![(task, step0)]);
        steps.insert(step1.id.clone(), step1);
        let kinds = StepKindRegistry::with_builtins();
        let est = FixedEstimator::default();
        let mut emitted: Vec<FlowRecord> = Vec::new();
        run_step_graph(
            &crate::test_run(), &mut steps, &tasks, &kinds, &Facts::default(), &est, &mock_host_factory,
            &mut |r| emitted.push(r), &mut |_step| {}, None, None, &[],
        )
        .unwrap();
        let completes: Vec<&FlowRecord> =
            emitted.iter().filter(|r| r.action == darkmux_flow::FlowAction::StepComplete).collect();
        assert_eq!(completes.len(), 2, "both steps complete");
        assert_eq!(completes[0].payload_json()["later_step_planned"], true, "step 0 has step 1 still planned");
        assert!(completes[1].payload.is_none(), "the last step's record carries no mark");
        for c in &completes {
            assert_eq!(c.source, Some(darkmux_flow::FlowSource::Scheduler), "both shapes are scheduler records: {c:?}");
        }
    }

    #[test]
    fn later_step_planned_looks_only_past_the_step_itself() {
        let (mut task, step0) = task_and_step("multi", &[]);
        task.step_ids = vec!["multi-0".to_string(), "multi-1".to_string()];
        let mut step0 = step0;
        step0.id = "multi-0".to_string();
        let mut step1 = step0.clone();
        step1.id = "multi-1".to_string();
        let (tasks, mut steps) = graph(vec![(task, step0)]);
        steps.insert(step1.id.clone(), step1);
        assert_eq!(steps["multi-1"].status, NodeStatus::Planned);
        assert!(later_step_planned("multi-0", &tasks, &steps), "step 1 is still planned");
        assert!(!later_step_planned("multi-1", &tasks, &steps), "nothing follows the last step");
        steps.get_mut("multi-1").unwrap().status = NodeStatus::Complete;
        assert!(!later_step_planned("multi-0", &tasks, &steps), "a finished later step is not planned");
    }


    /// `task_and_step` with `reads` instead of `depends_on`.
    fn task_and_step_reading(id: &str, reads: &[&str]) -> (Task, Step) {
        let (mut task, step) = task_and_step(id, &[]);
        task.reads = reads.iter().map(|s| s.to_string()).collect();
        (task, step)
    }

    #[test]
    fn a_task_never_starts_before_the_output_it_reads_exists() {
        // (#1619) If `reads` stops ordering readiness, the review judge dispatches against an empty docket.
        let (task_a, step_a) = task_and_step("a", &[]); // still Planned
        let (task_b, step_b) = task_and_step_reading("b", &["a"]);
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        assert!(
            !step_is_ready(&steps["b-step"], &task_b, &tasks, &steps),
            "b reads a's output — it must not be ready while a is incomplete"
        );

        let (task_a2, mut step_a2) = task_and_step("a", &[]);
        step_a2.status = NodeStatus::Complete;
        let (tasks, steps) = graph(vec![(task_a2, step_a2), (task_b.clone(), step_b)]);
        assert!(
            step_is_ready(&steps["b-step"], &task_b, &tasks, &steps),
            "once a completes, b becomes ready"
        );
    }

    #[test]
    fn gather_inputs_delivers_read_outputs_keyed_by_task_id() {
        let (task_a, mut step_a) = task_and_step("a", &[]);
        step_a.status = NodeStatus::Complete;
        step_a.output = Some("dedup docket".to_string());
        let (task_b, step_b) = task_and_step_reading("b", &["a"]);
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        let input = gather_inputs(&step_b, &task_b, &tasks, &steps);
        assert_eq!(
            input.get("a").map(String::as_str),
            Some("dedup docket"),
            "the read task's output must arrive in the input map"
        );
    }

    #[test]
    fn gather_inputs_dedups_a_task_named_in_both_relations() {
        // Legal during config migration: the same upstream in `depends_on`
        // AND `reads` must deliver ONE entry, not two copies.
        let (task_a, mut step_a) = task_and_step("a", &[]);
        step_a.status = NodeStatus::Complete;
        step_a.output = Some("once".to_string());
        let (mut task_b, step_b) = task_and_step("b", &["a"]);
        task_b.reads = vec!["a".to_string()];
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        let input = gather_inputs(&step_b, &task_b, &tasks, &steps);
        assert_eq!(input.len(), 1);
        assert_eq!(input.get("a").map(String::as_str), Some("once"));
    }

    #[test]
    fn a_reads_cycle_is_rejected_like_a_depends_on_cycle() {
        let (mut task_a, step_a) = task_and_step("a", &[]);
        task_a.reads = vec!["b".to_string()];
        let (task_b, step_b) = task_and_step_reading("b", &["a"]);
        let (tasks, _steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);
        let err = detect_cycles(&tasks).expect_err("a↔b reads loop must be detected");
        assert!(
            err.to_string().contains("cycle"),
            "the error names the cycle: {err}"
        );
    }

    #[test]
    fn a_mixed_depends_reads_cycle_is_rejected() {
        // A cycle that crosses relations (a depends_on b, b reads a) is the
        // subtle variant — each relation alone is acyclic.
        let (task_a, step_a) = task_and_step("a", &["b"]);
        let (task_b, step_b) = task_and_step_reading("b", &["a"]);
        let (tasks, _steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);
        detect_cycles(&tasks).expect_err("a mixed depends_on/reads loop must be detected");
    }


    #[test]
    fn gather_inputs_first_step_keys_by_dependency_task_id() {
        let (task_a, mut step_a) = task_and_step("a", &[]);
        step_a.status = NodeStatus::Complete;
        step_a.output = Some("a's output".to_string());
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        let input = gather_inputs(&step_b, &task_b, &tasks, &steps);
        assert_eq!(input.get("a").map(String::as_str), Some("a's output"));
    }

    #[test]
    fn gather_inputs_omits_incomplete_or_outputless_dependency() {
        let (task_a, step_a) = task_and_step("a", &[]); // still Planned
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (tasks, steps) = graph(vec![(task_a, step_a), (task_b.clone(), step_b.clone())]);
        let input = gather_inputs(&step_b, &task_b, &tasks, &steps);
        assert!(input.is_empty());
    }

    #[test]
    fn gather_inputs_later_step_keys_by_previous_same_task_step_id() {
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "multi".to_string(),
            phase_id: "p1".to_string(),
            description: "d".to_string(),
            display_name: None,
            step_ids: vec!["multi-0".to_string(), "multi-1".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let step0 = Step {
            id: "multi-0".to_string(),
            task_id: "multi".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Complete,
            config: json!(null),
            started_ts: None,
            completed_ts: None,
            output: Some("step0 out".to_string()),
            stop_reason: None,
        };
        let step1 = Step {
            id: "multi-1".to_string(),
            task_id: "multi".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Planned,
            config: json!(null),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let tasks: BTreeMap<String, Task> = [("multi".to_string(), task.clone())].into_iter().collect();
        let steps: BTreeMap<String, Step> =
            [("multi-0".to_string(), step0), ("multi-1".to_string(), step1.clone())].into_iter().collect();
        let input = gather_inputs(&step1, &task, &tasks, &steps);
        assert_eq!(input.get("multi-0").map(String::as_str), Some("step0 out"));
    }

    #[test]
    fn gather_inputs_later_step_also_sees_its_task_s_reads_output() {
        let (task_a, mut step_a) = task_and_step("a", &[]);
        step_a.status = NodeStatus::Complete;
        step_a.output = Some("a's output".to_string());

        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "multi".to_string(),
            phase_id: "p1".to_string(),
            description: "d".to_string(),
            display_name: None,
            step_ids: vec!["multi-0".to_string(), "multi-1".to_string()],
            depends_on: Vec::new(),
            reads: vec!["a".to_string()],
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let step0 = Step {
            id: "multi-0".to_string(),
            task_id: "multi".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Complete,
            config: json!(null),
            started_ts: None,
            completed_ts: None,
            output: Some("step0 out".to_string()),
            stop_reason: None,
        };
        let step1 = Step {
            id: "multi-1".to_string(),
            task_id: "multi".to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Planned,
            config: json!(null),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let tasks: BTreeMap<String, Task> =
            [("a".to_string(), task_a), ("multi".to_string(), task.clone())].into_iter().collect();
        let steps: BTreeMap<String, Step> = [
            ("a-step".to_string(), step_a),
            ("multi-0".to_string(), step0),
            ("multi-1".to_string(), step1.clone()),
        ]
        .into_iter()
        .collect();

        let input = gather_inputs(&step1, &task, &tasks, &steps);
        assert_eq!(
            input.get("multi-0").map(String::as_str),
            Some("step0 out"),
            "the same-task predecessor entry must still arrive (unchanged mechanism)"
        );
        assert_eq!(
            input.get("a").map(String::as_str),
            Some("a's output"),
            "the task's own `reads` output must ALSO arrive — chained onto, not \
             replaced by, the predecessor entry"
        );
        assert_eq!(input.len(), 2, "exactly the predecessor entry plus the reads entry, nothing dropped");
    }


    #[test]
    fn detect_cycles_ok_on_acyclic_task_graph() {
        let (task_a, _) = task_and_step("a", &[]);
        let (task_b, _) = task_and_step("b", &["a"]);
        let tasks: BTreeMap<String, Task> =
            [(task_a.id.clone(), task_a), (task_b.id.clone(), task_b)].into_iter().collect();
        assert!(detect_cycles(&tasks).is_ok());
    }

    #[test]
    fn detect_cycles_rejects_direct_task_cycle() {
        let (task_a, _) = task_and_step("a", &["b"]);
        let (task_b, _) = task_and_step("b", &["a"]);
        let tasks: BTreeMap<String, Task> =
            [(task_a.id.clone(), task_a), (task_b.id.clone(), task_b)].into_iter().collect();
        let err = detect_cycles(&tasks).unwrap_err();
        assert!(err.to_string().contains("cycle detected"), "{err}");
    }

    #[test]
    fn detect_cycles_rejects_transitive_task_cycle() {
        let (task_a, _) = task_and_step("a", &["c"]);
        let (task_b, _) = task_and_step("b", &["a"]);
        let (task_c, _) = task_and_step("c", &["b"]);
        let tasks: BTreeMap<String, Task> = [
            (task_a.id.clone(), task_a),
            (task_b.id.clone(), task_b),
            (task_c.id.clone(), task_c),
        ]
        .into_iter()
        .collect();
        let err = detect_cycles(&tasks).unwrap_err();
        assert!(err.to_string().contains("cycle detected"), "{err}");
    }

    #[test]
    fn detect_cycles_self_dependency_is_a_cycle() {
        let (task_a, _) = task_and_step("a", &["a"]);
        let tasks: BTreeMap<String, Task> = [(task_a.id.clone(), task_a)].into_iter().collect();
        assert!(detect_cycles(&tasks).is_err());
    }


    #[test]
    fn shared_workdir_warnings_flags_unrelated_tasks_sharing_a_workdir() {
        let (mut task_a, step_a) = task_and_step("a", &[]);
        let (mut task_b, step_b) = task_and_step("b", &[]); // no dependency edge
        task_a.workdir = Some(std::path::PathBuf::from("/tmp/wt"));
        task_b.workdir = Some(std::path::PathBuf::from("/tmp/wt"));
        let (tasks, _steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);
        let warnings = shared_workdir_warnings(&tasks);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("task `a`") && warnings[0].contains("task `b`"), "{warnings:?}");
    }

    #[test]
    fn shared_workdir_warnings_silent_when_tasks_are_dependency_related() {
        let (mut task_a, step_a) = task_and_step("a", &[]);
        let (mut task_b, step_b) = task_and_step("b", &["a"]); // b depends on a — ordered
        task_a.workdir = Some(std::path::PathBuf::from("/tmp/wt"));
        task_b.workdir = Some(std::path::PathBuf::from("/tmp/wt"));
        let (tasks, _steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);
        assert!(shared_workdir_warnings(&tasks).is_empty());
    }

    #[test]
    fn shared_workdir_warnings_silent_when_workdirs_differ() {
        let (mut task_a, step_a) = task_and_step("a", &[]);
        let (mut task_b, step_b) = task_and_step("b", &[]);
        task_a.workdir = Some(std::path::PathBuf::from("/tmp/wt-a"));
        task_b.workdir = Some(std::path::PathBuf::from("/tmp/wt-b"));
        let (tasks, _steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);
        assert!(shared_workdir_warnings(&tasks).is_empty());
    }


    fn run_test_graph(
        tasks: &BTreeMap<String, Task>,
        steps: &mut BTreeMap<String, Step>,
    ) -> SchedulerReport {
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted = Vec::new();
        run_step_graph(
            &crate::test_run(),
            steps,
            tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_step| {},
            None,
            None,
            &[],
        )
        .unwrap()
    }

    #[test]
    #[serial_test::serial]
    fn run_step_graph_starts_no_wave_after_a_signal() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let (task_a, step_a) = task_and_step("a", &[]);
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::raise_for_test();
        let report = run_test_graph(&tasks, &mut steps);
        darkmux_types::interrupt::reset_for_test();
        assert!(report.completed.is_empty(), "no step may complete after the signal: {report:?}");
        assert_eq!(steps["a-step"].status, NodeStatus::Planned, "no step may start after the signal");
    }

    #[test]
    #[serial_test::serial]
    fn a_step_an_operator_stop_ends_is_abandoned_naming_the_stop() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let end = |raise: &dyn Fn()| {
            let (task_a, step_a) = task_and_step("a", &[]);
            let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
            let mut report = SchedulerReport::default();
            let mut emitted: Vec<FlowRecord> = Vec::new();
            darkmux_types::interrupt::reset_for_test();
            raise();
            apply_step_terminal(
                &crate::test_run(),
                &mut steps,
                &tasks,
                &mut report,
                &mut |r| emitted.push(r),
                &mut |_s| {},
                "a-step",
                1,
                None,
                Err("hosted dispatch interrupted by an operator signal".to_string()),
                Vec::new(),
                None,
            );
            darkmux_types::interrupt::reset_for_test();
            let stop = emitted.iter().find_map(|r| match &r.payload {
                Some(darkmux_flow::Payload::StepError(p)) => Some(p.stop_reason.clone()),
                _ => None,
            });
            let step = &steps["a-step"];
            (step.status, step.stop_reason.clone(), stop, report.errored.len())
        };
        let signal = end(&|| darkmux_types::interrupt::simulate_sigterm_for_test());
        let bound = end(&|| darkmux_types::interrupt::mark_bound_exceeded());
        let nothing = end(&|| {});
        assert_eq!(
            signal,
            (NodeStatus::Abandoned, Some("SIGTERM".to_string()), Some(Some("SIGTERM".to_string())), 0),
            "an operator's stop"
        );
        assert_eq!(bound, (NodeStatus::Error, None, Some(None), 1), "the run's own bound");
        assert_eq!(nothing, (NodeStatus::Error, None, Some(None), 1), "a failure of its own");
    }


    #[test]
    fn run_step_graph_never_invokes_the_gate_handler_for_an_ungated_step() {
        let (task_a, step_a) = task_and_step("a", &[]); // gate: None (task_and_step's default)
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut calls = 0;
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| {
            calls += 1;
            crate::gate::GateDecision::Approved
        };
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(calls, 0, "an ungated step must never reach the gate handler");
        assert_eq!(steps["a-step"].status, NodeStatus::Complete);
        assert_eq!(report.completed, vec!["a-step".to_string()]);
    }

    #[test]
    fn run_step_graph_runs_the_step_when_the_gate_approves() {
        let (mut task_a, mut step_a) = task_and_step("a", &[]);
        step_a.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        task_a.description = "gated task".to_string();
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| crate::gate::GateDecision::Approved;
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(steps["a-step"].status, NodeStatus::Complete, "an approved gated step must still run");
        assert_eq!(report.completed, vec!["a-step".to_string()]);
        assert!(steps["a-step"].started_ts.is_some(), "an approved step actually ran (started_ts set)");
    }

    #[test]
    fn an_ungated_ready_step_runs_before_a_gated_sibling_is_asked() {
        use std::cell::RefCell;
        let (mut task_a, mut step_a) = task_and_step("a", &[]);
        step_a.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        task_a.description = "gated task".to_string();
        let (task_b, step_b) = task_and_step("b", &[]);
        let (tasks, mut steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let log: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let mut handler = |s: &Step, _f: &BTreeMap<String, String>| {
            log.borrow_mut().push(format!("gate:{}", s.id));
            crate::gate::GateDecision::Approved
        };
        let mut persist = |s: &Step| {
            if s.status == NodeStatus::Complete {
                log.borrow_mut().push(format!("done:{}", s.id));
            }
        };
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut persist,
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();
        let log = log.into_inner();
        let pos = |needle: &str| log.iter().position(|e| e == needle).unwrap_or_else(|| panic!("{needle} in {log:?}"));
        assert!(pos("done:b-step") < pos("gate:a-step"), "ungated b must finish before the gate is asked: {log:?}");
        assert_eq!(steps["a-step"].status, NodeStatus::Complete, "the gated step still runs once approved");
    }

    /// Why: #3762.
    #[test]
    #[serial_test::serial]
    fn a_step_that_waits_for_sign_off_beats_until_it_is_answered() {
        darkmux_types::run_in_own_process!();
        // SAFETY: this process runs this one test.
        unsafe { std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "1") };
        let (task, mut step) = task_and_step("a", &[]);
        step.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        let (tasks, mut steps) = graph(vec![(task, step)]);
        let mut handler = |_: &Step, _: &BTreeMap<String, String>| {
            std::thread::sleep(std::time::Duration::from_millis(1_500));
            crate::gate::GateDecision::Approved
        };
        let mut seen = Vec::new();
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &StepKindRegistry::with_builtins(),
            &Facts::default(),
            &FixedEstimator::default(),
            &mock_host_factory,
            &mut |r| seen.push((format!("{} {}", r.action, r.handle), r.session_id)),
            &mut |_| {},
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();
        assert_eq!((seen[0].0.as_str(), seen[1].0.as_str()), ("step.heartbeat a-step", "step.start a-step"), "{seen:?}");
        assert_eq!(seen[0].1, Some(SessionId::run(crate::test_run()).wire()));
    }

    #[test]
    fn a_gated_step_is_deferred_by_one_pass_not_behind_an_independent_chain() {
        use std::cell::RefCell;
        let (task_a, mut step_a) = task_and_step("a", &[]);
        step_a.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        let (task_a2, step_a2) = task_and_step("a2", &["a"]);
        let (task_b1, step_b1) = task_and_step("b1", &[]);
        let (task_b2, step_b2) = task_and_step("b2", &["b1"]);
        let (task_b3, step_b3) = task_and_step("b3", &["b2"]);
        let (tasks, mut steps) = graph(vec![
            (task_a, step_a),
            (task_a2, step_a2),
            (task_b1, step_b1),
            (task_b2, step_b2),
            (task_b3, step_b3),
        ]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let log: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let mut handler = |s: &Step, _f: &BTreeMap<String, String>| {
            log.borrow_mut().push(format!("gate:{}", s.id));
            crate::gate::GateDecision::Approved
        };
        let mut persist = |s: &Step| {
            if s.status == NodeStatus::Complete {
                log.borrow_mut().push(format!("done:{}", s.id));
            }
        };
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut persist,
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();
        let log = log.into_inner();
        let pos = |needle: &str| log.iter().position(|e| e == needle).unwrap_or_else(|| panic!("{needle} in {log:?}"));
        assert!(pos("done:b1-step") < pos("gate:a-step"), "the gated step still waits one pass: {log:?}");
        assert!(pos("gate:a-step") < pos("done:b2-step"), "and is asked on the next pass, not after the chain: {log:?}");
        assert_eq!(steps["a2-step"].status, NodeStatus::Complete);
    }

    #[test]
    fn ungated_first_defers_a_gated_step_once_and_only_beside_an_ungated_one() {
        let (_, mut gated) = task_and_step("g", &[]);
        gated.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        let (_, open) = task_and_step("u", &[]);
        let steps: BTreeMap<String, Step> =
            [(gated.id.clone(), gated), (open.id.clone(), open)].into_iter().collect();
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut deferred = HashSet::new();

        assert_eq!(ungated_first(ids(&["g-step"]), &steps, &mut deferred), ids(&["g-step"]), "only gated: asked now");
        assert!(deferred.is_empty(), "nothing was deferred");

        assert_eq!(ungated_first(ids(&["g-step", "u-step"]), &steps, &mut deferred), ids(&["u-step"]), "mixed: ungated first");
        assert!(deferred.contains("g-step"));

        assert_eq!(
            ungated_first(ids(&["g-step", "u-step"]), &steps, &mut deferred),
            ids(&["g-step", "u-step"]),
            "one pass later the gated step joins the wave"
        );
    }

    #[test]
    fn a_step_error_record_carries_a_bounded_single_line_cause() {
        let (mut task_a, mut step_a) = task_and_step("a", &[]);
        step_a.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        task_a.description = "gated task".to_string();
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted: Vec<FlowRecord> = Vec::new();
        let long = format!("reading workspace spec /x: Is a directory (os error 21)\n{}", "y".repeat(5000));
        let mut handler =
            |_s: &Step, _f: &BTreeMap<String, String>| crate::gate::GateDecision::Declined { reason: long.clone() };
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_s| {},
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();
        let record = emitted
            .iter()
            .find(|r| r.action == darkmux_flow::FlowAction::StepError && r.handle == "a-step")
            .expect("the errored step emits step.error");
        let Some(darkmux_flow::Payload::StepError(p)) = &record.payload else {
            panic!("step.error carries a StepErrorPayload: {:?}", record.payload);
        };
        assert!(p.cause.starts_with("reading workspace spec /x: Is a directory"), "{}", p.cause);
        assert!(!p.cause.contains('\n'), "single line: {:?}", p.cause);
        assert!(p.cause.chars().count() <= 500, "bounded: {}", p.cause.chars().count());
    }

    #[test]
    fn run_step_graph_declined_gate_fails_the_step_and_downstream_never_becomes_ready() {
        let (mut task_a, mut step_a) = task_and_step("a", &[]);
        step_a.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        task_a.description = "gated task".to_string();
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (tasks, mut steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted: Vec<FlowRecord> = Vec::new();
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| crate::gate::GateDecision::Declined {
            reason: "operator declined".to_string(),
        };
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_s| {},
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();

        assert_eq!(steps["a-step"].status, NodeStatus::Error);
        assert_eq!(steps["a-step"].output.as_deref(), Some("operator declined"));
        assert!(steps["a-step"].started_ts.is_none(), "a declined step never flips to Running");
        assert!(report.errored.contains(&"a-step".to_string()));
        assert!(
            emitted.iter().any(|r| r.action == darkmux_flow::FlowAction::StepError && r.handle == "a-step"),
            "a declined step still emits the ordinary \"step error\" lifecycle record: {emitted:?}"
        );
        assert!(
            !emitted.iter().any(|r| r.action == darkmux_flow::FlowAction::StepStart && r.handle == "a-step"),
            "a declined step never emits \"step start\" — it never started: {emitted:?}"
        );

        assert_eq!(steps["b-step"].status, NodeStatus::Abandoned);
        assert!(!report.completed.contains(&"b-step".to_string()));
        assert!(!report.errored.contains(&"b-step".to_string()));
    }

    #[test]
    fn run_step_graph_gate_with_no_handler_supplied_fails_closed() {
        let (mut task_a, mut step_a) = task_and_step("a", &[]);
        step_a.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        task_a.description = "gated task".to_string();
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let report = run_test_graph(&tasks, &mut steps); // passes `None` for gate

        assert_eq!(
            steps["a-step"].status,
            NodeStatus::Error,
            "a gated step with no handler supplied must fail closed, never silently run"
        );
        assert!(steps["a-step"].output.as_deref().unwrap_or("").contains("operator sign-off"));
        assert!(report.errored.contains(&"a-step".to_string()));
    }

    #[test]
    fn run_step_graph_unrecognized_gate_kind_fails_closed_without_invoking_the_handler() {
        let (mut task_a, mut step_a) = task_and_step("a", &[]);
        step_a.gate = Some("some-future-kind".to_string());
        task_a.description = "gated task".to_string();
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut calls = 0;
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| {
            calls += 1;
            crate::gate::GateDecision::Approved
        };
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(calls, 0, "an unrecognized gate kind must never reach the handler");
        assert_eq!(steps["a-step"].status, NodeStatus::Error);
        assert!(report.errored.contains(&"a-step".to_string()));
    }

    #[test]
    fn run_step_graph_gate_handler_receives_the_composed_upstream_facts() {
        let (task_a, mut step_a) = task_and_step("a", &[]);
        step_a.status = NodeStatus::Complete;
        step_a.output = Some("gathered facts here".to_string());
        let (mut task_b, mut step_b) = task_and_step("b", &["a"]);
        step_b.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        task_b.description = "gated task".to_string();
        let (tasks, mut steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut received: Option<BTreeMap<String, String>> = None;
        let mut handler = |_s: &Step, f: &BTreeMap<String, String>| {
            received = Some(f.clone());
            crate::gate::GateDecision::Approved
        };
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();
        assert_eq!(
            received.as_ref().and_then(|f| f.get("a")).map(String::as_str),
            Some("gathered facts here"),
            "the gate handler's facts map must be the SAME composed upstream input the step \
             would run with (the dialog-body contract) — got {received:?}"
        );
    }

    #[test]
    fn run_step_graph_respects_topological_ordering_linear_task_chain() {
        let (task_a, step_a) = task_and_step("a", &[]);
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (task_c, step_c) = task_and_step("c", &["b"]);
        let (tasks, mut steps) = graph(vec![(task_a, step_a), (task_b, step_b), (task_c, step_c)]);

        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(report.completed.len(), 3);
        assert_eq!(report.errored.len(), 0);
        for id in ["a-step", "b-step", "c-step"] {
            assert_eq!(steps[id].status, NodeStatus::Complete, "{id} should be Complete");
        }
        let a_done = steps["a-step"].completed_ts.unwrap();
        let b_start = steps["b-step"].started_ts.unwrap();
        let b_done = steps["b-step"].completed_ts.unwrap();
        let c_start = steps["c-step"].started_ts.unwrap();
        assert!(a_done <= b_start, "b must not start before a completes");
        assert!(b_done <= c_start, "c must not start before b completes");
    }

    #[test]
    fn run_step_graph_diamond_runs_b_and_c_concurrently_then_d() {
        let (task_a, step_a) = task_and_step("a", &[]);
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (task_c, step_c) = task_and_step("c", &["a"]);
        let (task_d, step_d) = task_and_step("d", &["b", "c"]);
        let (tasks, mut steps) =
            graph(vec![(task_a, step_a), (task_b, step_b), (task_c, step_c), (task_d, step_d)]);

        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(report.completed.len(), 4);
        for id in ["a-step", "b-step", "c-step", "d-step"] {
            assert_eq!(steps[id].status, NodeStatus::Complete, "{id} should be Complete");
        }
        let b_done = steps["b-step"].completed_ts.unwrap();
        let c_done = steps["c-step"].completed_ts.unwrap();
        let d_start = steps["d-step"].started_ts.unwrap();
        assert!(b_done <= d_start && c_done <= d_start);
        assert_eq!(report.iterations, 3, "A, then B+C together, then D");
    }

    // (#2632) Its `procedural.shell` step reads `DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS` on a worker thread.
    #[test]
    #[serial_test::serial]
    fn run_step_graph_reports_errored_step_and_still_completes_independent_task() {
        let (task_fails, mut step_fails) = task_and_step("fails", &[]);
        step_fails.kind = "procedural.shell".to_string();
        step_fails.config = json!({"command": "exit 1"});
        let (task_ind, step_ind) = task_and_step("independent", &[]);
        let (tasks, mut steps) = graph(vec![(task_fails, step_fails), (task_ind, step_ind)]);

        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(steps["fails-step"].status, NodeStatus::Error);
        assert_eq!(steps["independent-step"].status, NodeStatus::Complete);
        assert_eq!(report.errored, vec!["fails-step".to_string()]);
        assert!(report.completed.contains(&"independent-step".to_string()));
    }

    #[test]
    fn run_step_graph_panicking_step_persists_terminal_error_never_running() {
        use crate::step_kinds::{StepKind, StepOutcome};

        struct PanicKind;
        impl StepKind for PanicKind {
            /// (#2394) This fixture runs no model.
            fn seat(
                &self,
                _step: &Step,
                _task: &Task,
                _input: &BTreeMap<String, String>,
                _ctx: &StepRunCtx,
            ) -> SeatClaim {
                SeatClaim::NoModel
            }
            fn id(&self) -> &'static str {
                "test.panic"
            }
            fn run(
                &self,
                _step: &Step,
                _task: &Task,
                _input: &BTreeMap<String, String>,
                _ctx: &StepRunCtx,
            ) -> Result<StepOutcome> {
                panic!("test.panic: intentional panic in run");
            }
        }

        let (task_p, mut step_p) = task_and_step("panics", &[]);
        step_p.kind = "test.panic".to_string();
        let (task_ind, step_ind) = task_and_step("independent", &[]);
        let (tasks, mut steps) = graph(vec![(task_p, step_p), (task_ind, step_ind)]);

        let kinds = StepKindRegistry::with_builtins();
        kinds.register(std::sync::Arc::new(PanicKind)).expect("register test.panic");
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            None,
            None,
            &[],
        )
        .expect("the scheduler returns Ok even when a step panics — the panic is a per-step error");

        assert_eq!(
            steps["panics-step"].status,
            NodeStatus::Error,
            "a panicking step persists terminal Error, never a stranded Running"
        );
        assert!(
            report.errored.contains(&"panics-step".to_string()),
            "the run reports the panicked step as errored: {report:?}"
        );
        assert_eq!(
            steps["independent-step"].status,
            NodeStatus::Complete,
            "an independent step still completes despite the sibling panic"
        );
    }

    // (#2632) Its `procedural.shell` step reads `DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS` on a worker thread.
    #[test]
    #[serial_test::serial]
    fn run_step_graph_downstream_task_of_errored_task_is_cascade_abandoned() {
        let (task_fails, mut step_fails) = task_and_step("fails", &[]);
        step_fails.kind = "procedural.shell".to_string();
        step_fails.config = json!({"command": "exit 1"});
        let (task_down, step_down) = task_and_step("downstream", &["fails"]);
        let (tasks, mut steps) = graph(vec![(task_fails, step_fails), (task_down, step_down)]);

        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(steps["fails-step"].status, NodeStatus::Error);
        assert_eq!(
            steps["downstream-step"].status,
            NodeStatus::Abandoned,
            "a default-run_on downstream of an errored task dependency is cascade-abandoned, not left wedged Planned"
        );
        let origin_reason = steps["fails-step"].output.clone().expect("fails-step recorded its own error");
        assert_eq!(steps["downstream-step"].output.as_deref(), Some(format!("fails-step: {origin_reason}").as_str()));
        assert!(!report.completed.contains(&"downstream-step".to_string()));
        assert!(!report.errored.contains(&"downstream-step".to_string()));
    }

    fn chain_a_fails(d_run_on: Option<Vec<&str>>) -> (BTreeMap<String, Task>, BTreeMap<String, Step>) {
        let (task_a, mut step_a) = task_and_step("a", &[]);
        step_a.kind = "procedural.shell".to_string();
        step_a.config = json!({"command": "exit 1"});
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (task_c, step_c) = task_and_step("c", &["b"]);
        let (mut task_d, step_d) = task_and_step("d", &["c"]);
        if let Some(values) = d_run_on {
            task_d.run_on = values.into_iter().map(String::from).collect();
        }
        graph(vec![(task_a, step_a), (task_b, step_b), (task_c, step_c), (task_d, step_d)])
    }

    // (#2632) Its `procedural.shell` step reads `DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS` on a worker thread.
    #[test]
    #[serial_test::serial]
    fn cascade_abandon_test_a_chain_with_accepting_leaf_runs_the_leaf() {
        let (tasks, mut steps) = chain_a_fails(Some(vec!["complete", "error"]));
        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(steps["a-step"].status, NodeStatus::Error);
        assert_eq!(steps["b-step"].status, NodeStatus::Abandoned, "B does not accept error — cascade-abandoned");
        assert_eq!(steps["c-step"].status, NodeStatus::Abandoned, "C does not accept error — cascade-abandoned");
        assert_eq!(
            steps["d-step"].status,
            NodeStatus::Complete,
            "D declares run_on: [\"complete\",\"error\"] — its abandoned dependency C satisfies \
             readiness and D actually runs to completion"
        );
        assert!(report.completed.contains(&"d-step".to_string()));
    }

    // (#2632) Its `procedural.shell` step reads `DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS` on a worker thread.
    #[test]
    #[serial_test::serial]
    fn cascade_abandon_test_b_chain_without_accepting_leaf_abandons_everything() {
        let (tasks, mut steps) = chain_a_fails(None);
        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(steps["a-step"].status, NodeStatus::Error);
        assert_eq!(steps["b-step"].status, NodeStatus::Abandoned);
        assert_eq!(steps["c-step"].status, NodeStatus::Abandoned);
        assert_eq!(
            steps["d-step"].status,
            NodeStatus::Abandoned,
            "D's default run_on does not accept error — cascade continues through it too"
        );
        assert!(report.completed.is_empty(), "nothing downstream of the errored root ever runs: {report:?}");
    }

    #[test]
    fn cascade_abandon_test_c_two_deps_one_complete_one_abandoned_run_on_error_is_ready() {
        let (task_p, step_p) = step_with_status("p", &[], NodeStatus::Complete);
        let (task_q, step_q) = step_with_status("q", &[], NodeStatus::Abandoned);
        let (mut task_x, step_x) = task_and_step("x", &["p", "q"]);
        task_x.run_on = vec!["complete".to_string(), "error".to_string()];
        let (tasks, steps) =
            graph(vec![(task_p, step_p), (task_q, step_q), (task_x.clone(), step_x.clone())]);
        assert!(step_is_ready(&step_x, &task_x, &tasks, &steps));
    }

    // (#2632) Its `procedural.shell` step reads `DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS` on a worker thread.
    #[test]
    #[serial_test::serial]
    fn cascade_abandon_test_d_does_not_touch_tasks_outside_the_errored_dependents() {
        let (tasks_map, mut steps_map) = chain_a_fails(None);
        let mut tasks = tasks_map;
        let mut steps = steps_map.clone();
        let (task_unrelated, step_unrelated) = task_and_step("unrelated", &[]);
        tasks.insert(task_unrelated.id.clone(), task_unrelated);
        steps.insert(step_unrelated.id.clone(), step_unrelated);
        steps_map = steps;

        let report = run_test_graph(&tasks, &mut steps_map);

        assert_eq!(steps_map["a-step"].status, NodeStatus::Error);
        assert_eq!(steps_map["b-step"].status, NodeStatus::Abandoned);
        assert_eq!(
            steps_map["unrelated-step"].status,
            NodeStatus::Complete,
            "a task with no dependency relation to the errored task must be untouched by the cascade"
        );
        assert!(report.completed.contains(&"unrelated-step".to_string()));
    }

    // (#2632) Its `procedural.shell` step reads `DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS` on a worker thread.
    #[test]
    #[serial_test::serial]
    fn cascade_abandon_test_e_accepting_intermediate_shields_its_default_dependents() {
        let (task_a, mut step_a) = task_and_step("a", &[]);
        step_a.kind = "procedural.shell".to_string();
        step_a.config = json!({"command": "exit 1"});
        let (mut task_b, step_b) = task_and_step("b", &["a"]);
        task_b.run_on = vec!["complete".to_string(), "error".to_string()];
        let (task_c, step_c) = task_and_step("c", &["b"]);
        let (tasks, mut steps) = graph(vec![(task_a, step_a), (task_b, step_b), (task_c, step_c)]);

        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(steps["a-step"].status, NodeStatus::Error);
        assert_eq!(
            steps["b-step"].status,
            NodeStatus::Complete,
            "B accepts error — the cascade leaves it alone and it runs to completion"
        );
        assert_eq!(
            steps["c-step"].status,
            NodeStatus::Complete,
            "C depends on B, which genuinely completed — C was never a cascade target at all"
        );
        assert!(report.completed.contains(&"b-step".to_string()));
        assert!(report.completed.contains(&"c-step".to_string()));
    }



    #[test]
    fn run_step_graph_rejects_cyclic_task_graph_before_running_anything() {
        let (task_a, step_a) = task_and_step("a", &["b"]);
        let (task_b, step_b) = task_and_step("b", &["a"]);
        let (tasks, mut steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);

        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted = Vec::new();
        let err = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_step| {},
            None,
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("cycle detected"));
        assert!(emitted.is_empty(), "no step-lifecycle records before the cycle check fires");
        for step in steps.values() {
            assert_eq!(step.status, NodeStatus::Planned, "nothing should have run");
        }
    }

    #[test]
    fn run_step_graph_emits_step_start_and_step_complete_records() {
        let (task_a, step_a) = task_and_step("a", &[]);
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted: Vec<FlowRecord> = Vec::new();
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_step| {},
            None,
            None,
            &[],
        )
        .unwrap();

        let actions: Vec<&darkmux_flow::FlowAction> = emitted.iter().map(|r| &r.action).collect();
        assert!(actions.contains(&&darkmux_flow::FlowAction::StepStart));
        assert!(actions.contains(&&darkmux_flow::FlowAction::StepComplete));
        assert_eq!(
            actions.iter().filter(|a| ***a == darkmux_flow::FlowAction::StepTiming).count(),
            1,
            "expected exactly one \"step timing\" record for the one step that ran: {actions:?}"
        );
        for action in &actions {
            assert!(
                STEP_LIFECYCLE_ACTIONS.contains(action) || **action == darkmux_flow::FlowAction::StepTiming,
                "scheduler emitted an action outside the canonical step-lifecycle vocabulary \
                 or the documented `step timing` companion: {action}"
            );
        }
    }

    /// (#1397, #2517) Three persists: admission (no `started_ts`), dispatch (`started_ts` set), terminal.
    #[test]
    fn run_step_graph_persists_running_before_the_step_completes() {
        let (task_a, step_a) = task_and_step("a", &[]);
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted: Vec<FlowRecord> = Vec::new();
        let mut persisted: Vec<Step> = Vec::new();
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |step| persisted.push(step.clone()),
            None,
            None,
            &[],
        )
        .unwrap();

        assert_eq!(
            persisted.len(),
            3,
            "one persist at admission (Running, no started_ts yet), one at actual dispatch \
             (Running, started_ts set), one at Complete: {persisted:?}"
        );
        assert_eq!(persisted[0].status, NodeStatus::Running, "first persisted snapshot must be Running, not Planned");
        assert!(
            persisted[0].started_ts.is_none(),
            "admitted-but-not-yet-dispatched must not carry a started_ts (#2517)"
        );
        assert_eq!(persisted[1].status, NodeStatus::Running);
        assert!(persisted[1].started_ts.is_some(), "the dispatch-time persist carries started_ts");
        assert_eq!(persisted[2].status, NodeStatus::Complete);
        assert!(persisted[2].completed_ts.is_some());
    }

    // (#2632) Its `procedural.shell` step reads `DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS` on a worker thread.
    #[test]
    #[serial_test::serial]
    fn run_step_graph_persists_error_status_at_transition() {
        let (task_fails, mut step_fails) = task_and_step("fails", &[]);
        step_fails.kind = "procedural.shell".to_string();
        step_fails.config = json!({"command": "exit 1"});
        let (tasks, mut steps) = graph(vec![(task_fails, step_fails)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted: Vec<FlowRecord> = Vec::new();
        let mut persisted: Vec<Step> = Vec::new();
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |step| persisted.push(step.clone()),
            None,
            None,
            &[],
        )
        .unwrap();

        assert_eq!(persisted.last().unwrap().status, NodeStatus::Error);
    }

    #[test]
    fn run_step_graph_surfaces_shared_workdir_warning_without_blocking() {
        let (mut task_a, step_a) = task_and_step("a", &[]);
        let (mut task_b, step_b) = task_and_step("b", &[]);
        task_a.workdir = Some(std::path::PathBuf::from("/tmp/wt"));
        task_b.workdir = Some(std::path::PathBuf::from("/tmp/wt"));
        let (tasks, mut steps) = graph(vec![(task_a, step_a), (task_b, step_b)]);

        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(report.completed.len(), 2, "the warning never blocks the run");
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    }


    use crate::step_kinds::{StepKind, StepOutcome, StepRunCtx};
    use std::sync::{Arc, Mutex};

    /// A step with a specific kind id + config, chained after `deps`.
    fn kinded_step(id: &str, kind: &str, config: serde_json::Value, deps: &[&str]) -> (Task, Step) {
        let (task, mut step) = task_and_step(id, deps);
        step.kind = kind.to_string();
        step.config = config;
        (task, step)
    }

    fn run_graph_with_kind(
        kind: Arc<dyn StepKind>,
        tasks: &BTreeMap<String, Task>,
        steps: &mut BTreeMap<String, Step>,
    ) -> Vec<FlowRecord> {
        let kinds = StepKindRegistry::new();
        kinds.register(kind).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted = Vec::new();
        run_step_graph(
            &crate::test_run(),
            steps,
            tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_step| {},
            None,
            None,
            &[],
        )
        .unwrap();
        emitted
    }

    /// A model-free step kind that completes with `degraded` set, standing in
    /// for a `dispatch.map` where some items failed.
    struct DegradedKind;
    impl StepKind for DegradedKind {
        fn seat(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _c: &StepRunCtx) -> SeatClaim {
            SeatClaim::NoModel
        }
        fn id(&self) -> &'static str {
            "test.degraded"
        }
        fn run(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _c: &StepRunCtx) -> Result<StepOutcome> {
            Ok(StepOutcome { output: "partial".to_string(), flow_records: vec![], degraded: Some("1 of 2 item(s) failed".to_string()) })
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_degraded_step_completes_and_is_reported_degraded() {
        let (ta, sa) = kinded_step("a", "test.degraded", json!({}), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa)]);
        let kinds = StepKindRegistry::new();
        kinds.register(Arc::new(DegradedKind)).unwrap();
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &Facts::default(),
            &FixedEstimator::default(),
            &mock_host_factory,
            &mut |_| {},
            &mut |_step| {},
            None,
            None,
            &[],
        )
        .unwrap();
        assert_eq!(steps["a-step"].status, NodeStatus::Complete);
        assert_eq!(steps["a-step"].output.as_deref(), Some("partial"));
        assert_eq!(
            report.degraded,
            vec![DegradedStep { step_id: "a-step".to_string(), reason: "1 of 2 item(s) failed".to_string() }]
        );
        assert!(report.errored.is_empty());
    }

    /// A record-only kind that declares it still runs after a signal.
    struct RecordOnlyKind;
    impl StepKind for RecordOnlyKind {
        fn seat(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _c: &StepRunCtx) -> SeatClaim {
            SeatClaim::NoModel
        }
        fn id(&self) -> &'static str {
            "test.record_only"
        }
        fn runs_after_interrupt(&self) -> bool {
            true
        }
        fn run(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _c: &StepRunCtx) -> Result<StepOutcome> {
            Ok(StepOutcome { output: "recorded".to_string(), flow_records: vec![], degraded: None })
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_record_only_kind_still_runs_after_a_signal_and_an_ordinary_one_does_not() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let (tr, sr) = kinded_step("rec", "test.record_only", json!({}), &[]);
        let (tn, sn) = task_and_step("ord", &[]);
        let (tasks, mut steps) = graph(vec![(tr, sr), (tn, sn)]);
        let kinds = StepKindRegistry::with_builtins();
        kinds.register(Arc::new(RecordOnlyKind)).unwrap();
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::raise_for_test();
        let run = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &Facts::default(),
            &FixedEstimator::default(),
            &mock_host_factory,
            &mut |_| {},
            &mut |_step| {},
            None,
            None,
            &[],
        );
        darkmux_types::interrupt::reset_for_test();
        run.unwrap();
        assert_eq!(steps["rec-step"].status, NodeStatus::Complete, "the record-only kind must still run");
        assert_eq!(steps["ord-step"].status, NodeStatus::Planned, "an ordinary step must not start");
    }


    struct ArtifactWriterKind;
    impl StepKind for ArtifactWriterKind {
        /// (#2394) This fixture runs no model.
        fn seat(
            &self,
            _step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            SeatClaim::NoModel
        }
        fn id(&self) -> &'static str {
            "test.artifact-writer"
        }
        fn provides(&self) -> &'static [crate::step_kinds::Port] {
            const PORTS: [crate::step_kinds::Port; 1] = [crate::step_kinds::Port::artifact(
                "test.shared-log",
                || Arc::new(Mutex::new(Vec::<String>::new())),
            )];
            &PORTS
        }
        fn run(
            &self,
            step: &Step,
            _t: &Task,
            _i: &BTreeMap<String, String>,
            ctx: &StepRunCtx,
        ) -> Result<StepOutcome> {
            let log = ctx
                .artifact::<Mutex<Vec<String>>>("test.shared-log")
                .expect("the scheduler materialized this port from `provides()` before the wave ran");
            log.lock().unwrap().push(step.id.clone());
            Ok(StepOutcome { output: "wrote".to_string(), flow_records: vec![], degraded: None })
        }
    }

    struct ArtifactReaderKind;
    impl StepKind for ArtifactReaderKind {
        /// (#2394) This fixture runs no model.
        fn seat(
            &self,
            _step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            SeatClaim::NoModel
        }
        fn id(&self) -> &'static str {
            "test.artifact-reader"
        }
        fn run(
            &self,
            _s: &Step,
            _t: &Task,
            _i: &BTreeMap<String, String>,
            ctx: &StepRunCtx,
        ) -> Result<StepOutcome> {
            let log = ctx
                .artifact::<Mutex<Vec<String>>>("test.shared-log")
                .expect("the writer step's `provides()` materialized this port for the whole run");
            let seen = log.lock().unwrap().join(",");
            Ok(StepOutcome { output: seen, flow_records: vec![], degraded: None })
        }
    }

    #[test]
    fn artifact_bus_shares_one_instance_across_steps_in_a_run() {
        // Chained steps of different kinds: B seeing A's write proves one shared artifact instance.
        let kinds = StepKindRegistry::new();
        kinds.register(Arc::new(ArtifactWriterKind)).unwrap();
        kinds.register(Arc::new(ArtifactReaderKind)).unwrap();
        let (ta, sa) = kinded_step("a", "test.artifact-writer", json!({}), &[]);
        let (tb, sb) = kinded_step("b", "test.artifact-reader", json!({}), &["a"]);
        let (tasks, mut steps) = graph(vec![(ta, sa), (tb, sb)]);

        let facts = Facts::default();
        let est = FixedEstimator::default();
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_step| {},
            None,
            None,
            &[],
        )
        .unwrap();

        let b_output = steps.get("b-step").expect("b ran").output.clone();
        assert_eq!(
            b_output,
            Some("a-step".to_string()),
            "step B's artifact read should see step A's write through the ONE shared bus instance"
        );
    }

    /// (#1483) Sleeps `config.sleep_ms`, so the order terminals land in is observable.
    struct SleepKind;
    impl StepKind for SleepKind {
        /// (#2394) An explicit unmanaged-endpoint seat; `config.endpoint` names it (default `test-endpoint`).
        fn seat(
            &self,
            step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            let endpoint = step.config.get("endpoint").and_then(|v| v.as_str()).unwrap_or("test-endpoint");
            SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new(endpoint, None))
        }
        fn id(&self) -> &'static str {
            "test.sleep"
        }
        fn run(&self, step: &Step, _t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
            let ms = step.config.get("sleep_ms").and_then(|v| v.as_u64()).unwrap_or(0);
            std::thread::sleep(std::time::Duration::from_millis(ms));
            Ok(StepOutcome { output: step.id.clone(), flow_records: vec![], degraded: None })
        }
    }

    /// (#1483) The slow step sorts first in `ready_ids`, so a wave-drain flush would emit it first.
    #[test]
    fn per_seat_terminal_streams_at_each_job_finish_not_wave_drain() {
        let kind = Arc::new(SleepKind);
        // Two endpoints, so the siblings share a wave without queueing
        // behind one another.
        let (ta, sa) = kinded_step("a-slow", "test.sleep", json!({ "sleep_ms": 250, "endpoint": "slow-endpoint" }), &[]);
        let (tb, sb) = kinded_step("b-fast", "test.sleep", json!({ "sleep_ms": 0, "endpoint": "fast-endpoint" }), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa), (tb, sb)]);

        let emitted = run_graph_with_kind(kind, &tasks, &mut steps);

        let complete_pos = |handle: &str| {
            emitted
                .iter()
                .position(|r| r.action == darkmux_flow::FlowAction::StepComplete && r.handle == handle)
                .unwrap_or_else(|| panic!("no `step complete` emitted for {handle}"))
        };
        let fast = complete_pos("b-fast-step");
        let slow = complete_pos("a-slow-step");
        assert!(
            fast < slow,
            "the fast seat's terminal must stream before the slow sibling's \
             (per-seat completion, not wave-drain) — got fast={fast} slow={slow}"
        );
        assert_eq!(steps["b-fast-step"].status, NodeStatus::Complete);
        assert_eq!(steps["a-slow-step"].status, NodeStatus::Complete);
    }

    #[test]
    fn dependent_step_still_waits_for_the_whole_wave() {
        let kind = Arc::new(SleepKind);
        let (ta, sa) = kinded_step("a-slow", "test.sleep", json!({ "sleep_ms": 200 }), &[]);
        let (tb, sb) = kinded_step("b-fast", "test.sleep", json!({ "sleep_ms": 0 }), &[]);
        let (tc, sc) = kinded_step("c-dep", "test.sleep", json!({ "sleep_ms": 0 }), &["a-slow", "b-fast"]);
        let (tasks, mut steps) = graph(vec![(ta, sa), (tb, sb), (tc, sc)]);

        let emitted = run_graph_with_kind(kind, &tasks, &mut steps);

        let pos = |action: darkmux_flow::FlowAction, handle: &str| {
            emitted
                .iter()
                .position(|r| r.action == action && r.handle == handle)
                .unwrap_or_else(|| panic!("no `{action}` for {handle}"))
        };
        let dep_start = pos(darkmux_flow::FlowAction::StepStart, "c-dep-step");
        let slow_done = pos(darkmux_flow::FlowAction::StepComplete, "a-slow-step");
        let fast_done = pos(darkmux_flow::FlowAction::StepComplete, "b-fast-step");
        assert!(
            dep_start > slow_done && dep_start > fast_done,
            "the dependent step must not start until BOTH wave-1 siblings finish \
             (barrier preserved) — dep_start={dep_start} slow_done={slow_done} fast_done={fast_done}"
        );
        assert_eq!(steps["c-dep-step"].status, NodeStatus::Complete);
    }

    #[test]
    fn steps_queued_behind_one_call_slot_record_their_wait() {
        let kind = Arc::new(SleepKind);
        let (ta, sa) = kinded_step("a", "test.sleep", json!({ "sleep_ms": 30 }), &[]);
        let (tb, sb) = kinded_step("b", "test.sleep", json!({ "sleep_ms": 30 }), &[]);
        let (tc, sc) = kinded_step("c", "test.sleep", json!({ "sleep_ms": 30 }), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa), (tb, sb), (tc, sc)]);

        let emitted = run_graph_with_kind(kind, &tasks, &mut steps);

        use darkmux_flow::FlowAction::{StepComplete, StepQueueResume, StepQueueWait, StepStart};
        let pos = |action: darkmux_flow::FlowAction, handle: &str| emitted.iter().position(|r| r.action == action && r.handle == handle);
        let count = |action: darkmux_flow::FlowAction| emitted.iter().filter(|r| r.action == action).count();
        assert_eq!((count(StepQueueWait), count(StepQueueResume)), (2, 2), "two of the three steps wait for the slot");
        // Which one went first is the executor's order; the other two waited.
        let first = ["a-step", "b-step", "c-step"].into_iter().find(|h| pos(StepQueueWait, h).is_none()).expect("one step took the slot at once");
        assert_eq!(pos(StepQueueResume, first), None, "{first} never waited, so it never resumes");
        for h in ["a-step", "b-step", "c-step"].into_iter().filter(|h| *h != first) {
            let (start, wait, resume) = (pos(StepStart, h).unwrap(), pos(StepQueueWait, h).unwrap(), pos(StepQueueResume, h).unwrap());
            assert!(start < wait && wait < resume, "{h}: start {start} < wait {wait} < resume {resume}");
            assert!(pos(StepComplete, first).unwrap() < resume, "{h} resumes only after {first} freed the slot");
            assert!(resume < pos(StepComplete, h).unwrap(), "{h} resumes before it completes");
            let rec = &emitted[wait];
            assert_eq!(rec.session_id, emitted[start].session_id, "{h}: the wait is on the step's own task session");
        }
        assert!(steps.values().all(|s| s.status == NodeStatus::Complete));
    }

    /// The record positions a wait/resume test reads: `(wait, resume,
    /// terminal)` for a step's handle, `None` where it wrote none.
    fn queue_positions(emitted: &[FlowRecord], handle: &str) -> (Option<usize>, Option<usize>, Option<usize>) {
        use darkmux_flow::FlowAction::{StepComplete, StepError, StepQueueResume, StepQueueWait};
        let pos = |f: &dyn Fn(&darkmux_flow::FlowAction) -> bool| emitted.iter().position(|r| f(&r.action) && r.handle == handle);
        (pos(&|a| *a == StepQueueWait), pos(&|a| *a == StepQueueResume), pos(&|a| matches!(a, StepComplete | StepError)))
    }

    #[test]
    #[serial_test::serial]
    fn local_steps_waiting_for_their_wave_record_wait_and_resume() {
        let entries = ["a", "b", "c"]
            .into_iter()
            .map(|id| kinded_step(id, "test.role-local-model", json!({ "model_key": format!("model-{id}") }), &[]))
            .collect();
        let (tasks, mut steps) = graph(entries);
        let kinds = StepKindRegistry::new();
        kinds.register(Arc::new(RoleLocalModelKind)).unwrap();
        // Any two of the three fit (20 GB), so two waves.
        let facts = Facts { budget: darkmux_gestalt::Budget { max_darkmux_bytes: Some(20_000_000_000) }, ..Default::default() };
        let est = FixedEstimator(["model-a", "model-b", "model-c"].into_iter().map(|m| (m.to_string(), 10_000_000_000)).collect());
        let mut emitted = Vec::new();
        run_step_graph(&crate::test_run(), &mut steps, &tasks, &kinds, &facts, &est, &mock_host_factory, &mut |r| emitted.push(r), &mut |_s| {}, None, None, &[]).unwrap();
        for h in ["a-step", "b-step", "c-step"] {
            let (wait, resume, end) = queue_positions(&emitted, h);
            let (wait, resume, end) = (wait.expect("waits for its wave"), resume.expect("resumes when it dispatches"), end.expect("ends"));
            assert!(wait < resume && resume < end, "{h}: wait {wait} < resume {resume} < end {end}");
        }
        assert!(steps.values().all(|s| s.status == NodeStatus::Complete));
    }

    /// Ends at once when the run is stopping, as a real dispatch does; the first to run takes the stop.
    struct StopAwareKind;
    impl StepKind for StopAwareKind {
        fn seat(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> SeatClaim {
            SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None))
        }
        fn id(&self) -> &'static str {
            "test.stop-aware"
        }
        fn run(&self, step: &Step, _t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
            if !darkmux_types::interrupt::is_set() {
                darkmux_types::interrupt::simulate_sigint_for_test();
            }
            darkmux_types::interrupt::bail_if_set("test.stop-aware")?;
            Ok(StepOutcome { output: step.id.clone(), flow_records: vec![], degraded: None })
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_queued_step_stopped_before_it_works_writes_no_resume() {
        let entries = ["a", "b", "c"].into_iter().map(|id| kinded_step(id, "test.stop-aware", json!({}), &[])).collect();
        let (tasks, mut steps) = graph(entries);
        darkmux_types::interrupt::reset_for_test();
        let emitted = run_graph_with_kind(Arc::new(StopAwareKind), &tasks, &mut steps);
        darkmux_types::interrupt::reset_for_test();
        let waits: Vec<_> = ["a-step", "b-step", "c-step"].into_iter().filter_map(|h| queue_positions(&emitted, h).0.map(|w| (h, w))).collect();
        assert_eq!(waits.len(), 2, "two steps waited for the slot");
        for (h, wait) in waits {
            let (_, resume, end) = queue_positions(&emitted, h);
            assert_eq!(resume, None, "{h} never started its work");
            assert!(wait < end.expect("its terminal closes the wait"));
        }
        assert!(steps.values().all(|s| s.status == NodeStatus::Abandoned), "an operator's stop ends them abandoned");
    }


    struct AbortingKind {
        whole_mission: bool,
        ran: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl StepKind for AbortingKind {
        fn seat(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> SeatClaim {
            SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None))
        }
        fn id(&self) -> &'static str {
            "test.aborting"
        }
        fn run(&self, _s: &Step, t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
            self.ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.whole_mission {
                crate::step_stop::tests::abort_mission(&crate::test_run());
            } else {
                crate::step_stop::tests::abort_phase(&crate::test_run(), &t.phase_id);
            }
            Ok(StepOutcome { output: "finished anyway".to_string(), flow_records: vec![], degraded: None })
        }
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn after_an_abort_no_step_starts_and_a_finishing_one_ends_aborted_while_cleanup_still_runs() {
        for (whole_mission, stop) in [(true, "darkmux mission abort"), (false, "darkmux mission abort --phase")] {
            let _state = darkmux_types::test_isolation::IsolatedState::new();
            let (mut cleanup, record) = kinded_step("rec", "test.record_only", json!({}), &["a", "b"]);
            cleanup.run_on = vec!["complete".to_string(), "error".to_string()];
            let (mut tasks, mut steps) = graph(vec![
                kinded_step("a", "test.aborting", json!({}), &[]),
                kinded_step("b", "test.aborting", json!({}), &[]),
                kinded_step("later", "procedural.noop", json!({}), &[]),
                (cleanup, record),
            ]);
            tasks.get_mut("later").unwrap().depends_on = vec!["a".to_string()];
            tasks.get_mut("later").unwrap().run_on = vec!["complete".to_string(), "error".to_string()];
            let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let kinds = StepKindRegistry::with_builtins();
            kinds.register(Arc::new(RecordOnlyKind)).unwrap();
            kinds.register(Arc::new(AbortingKind { whole_mission, ran: Arc::clone(&ran) })).unwrap();
            let mut emitted: Vec<FlowRecord> = Vec::new();
            let report = run_step_graph(
                &crate::test_run(),
                &mut steps,
                &tasks,
                &kinds,
                &Facts::default(),
                &FixedEstimator::default(),
                &mock_host_factory,
                &mut |r| emitted.push(r),
                &mut |_step| {},
                None,
                None,
                &[],
            )
            .unwrap();

            assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1, "{stop}: the queued sibling never started");
            for id in ["a-step", "b-step"] {
                let step = &steps[id];
                assert_eq!((step.status, step.stop_reason.as_deref()), (NodeStatus::Abandoned, Some(stop)), "{id}");
            }
            assert_eq!(steps["later-step"].status, NodeStatus::Planned, "{stop}: no wave after the abort");
            assert_eq!(report.completed, ["rec-step"], "{stop}");
            assert!(report.errored.is_empty(), "{stop}: aborted, not failed");
            let stops: Vec<_> = emitted
                .iter()
                .filter_map(|r| match &r.payload {
                    Some(darkmux_flow::Payload::StepError(p)) => p.stop_reason.as_deref(),
                    _ => None,
                })
                .collect();
            assert_eq!(stops, [stop, stop]);

            abandon_aborted_phase_steps(&["a".to_string(), "later".to_string()], &tasks, &mut steps, &mut |_| {});
            let later = &steps["later-step"];
            assert_eq!((later.status, later.stop_reason.as_deref()), (NodeStatus::Abandoned, Some("darkmux mission abort --phase")));
            assert!(later.output.as_deref().unwrap().starts_with("not started"), "{:?}", later.output);
            assert!(steps["a-step"].output.as_deref().unwrap().contains("not used"), "an ended step is left as it is");
        }
    }

    /// `made` completed in p1. In p2 `needs` waits for it, `chain` for `needs`, and `either` runs whatever became of it.
    fn work_that_needs_an_earlier_phase() -> (BTreeMap<String, Task>, BTreeMap<String, Step>) {
        let (made, mut made_step) = task_and_step("made", &[]);
        (made_step.status, made_step.output) = (NodeStatus::Complete, Some("/the/worktree".to_string()));
        let mut later = [("needs", "made"), ("chain", "needs"), ("either", "made")].map(|(id, dep)| task_and_step(id, &[dep]));
        later.iter_mut().for_each(|(task, _)| task.phase_id = "p2".to_string());
        later[2].0.run_on = vec!["complete".to_string(), "error".to_string()];
        graph([(made, made_step)].into_iter().chain(later).collect())
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn work_that_needs_an_aborted_phase_is_abandoned_although_what_it_needs_completed() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let (tasks, mut steps) = work_that_needs_an_earlier_phase();
        cascade_dead_dependents(&crate::test_run(), &tasks, &mut steps, &mut |_| {});
        assert!(steps.values().filter(|s| s.id != "made-step").all(|s| s.status == NodeStatus::Planned), "the phase stands");

        crate::step_stop::tests::abort_phase(&crate::test_run(), "p1");
        cascade_dead_dependents(&crate::test_run(), &tasks, &mut steps, &mut |_| {});
        for id in ["needs-step", "chain-step"] {
            assert_eq!(steps[id].status, NodeStatus::Abandoned, "{id}");
            assert!(steps[id].output.as_deref().unwrap().contains("the operator aborted the phase of `made`"), "{:?}", steps[id].output);
        }
        assert_eq!(steps["either-step"].status, NodeStatus::Planned, "it also runs after a failure");
        assert_eq!(steps["made-step"].status, NodeStatus::Complete, "what happened stays recorded");
    }

    /// A cleanup step of an aborted phase still sums up what its own phase completed. Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_step_of_an_aborted_phase_still_reads_what_its_own_phase_completed() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let (mut tasks, steps) = work_that_needs_an_earlier_phase();
        crate::step_stop::tests::abort_phase(&crate::test_run(), "p1");
        for (phase, expected) in [("p1", "/the/worktree"), ("p2", "the operator aborted the phase of `made`")] {
            tasks.get_mut("either").unwrap().phase_id = phase.to_string();
            let inputs = step_inputs(&crate::test_run(), &steps["either-step"], &tasks["either"], &tasks, &steps);
            assert!(inputs["made"].contains(expected), "{phase}: {inputs:?}");
        }
    }

    fn run_gated(
        tasks: &BTreeMap<String, Task>,
        steps: &mut BTreeMap<String, Step>,
        gate: &mut crate::gate::GateHandler<'_>,
    ) -> (SchedulerReport, Vec<FlowRecord>) {
        let mut emitted = Vec::new();
        let report = run_step_graph(
            &crate::test_run(),
            steps,
            tasks,
            &StepKindRegistry::with_builtins(),
            &Facts::default(),
            &FixedEstimator::default(),
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_s| {},
            Some(gate),
            None,
            &[],
        );
        (report.unwrap(), emitted)
    }

    /// A gate can hold a step for minutes, and the abort of the phase it needs lands meanwhile. Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_step_admitted_before_the_phase_it_needs_was_aborted_does_not_start() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let (tasks, mut steps) = work_that_needs_an_earlier_phase();
        steps.remove("either-step");
        steps.get_mut("needs-step").unwrap().gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        let (report, _) = run_gated(&tasks, &mut steps, &mut |_, _| {
            crate::step_stop::tests::abort_phase(&crate::test_run(), "p1");
            crate::gate::GateDecision::Approved
        });
        let needs = &steps["needs-step"];
        assert_eq!((needs.status, needs.stop_reason.as_deref()), (NodeStatus::Abandoned, Some("darkmux mission abort --phase")));
        assert!(needs.output.as_deref().unwrap().contains("the step did not start"), "{:?}", needs.output);
        assert!(report.completed.is_empty() && report.errored.is_empty(), "stopped, not failed: {report:?}");
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn a_step_that_runs_after_a_failure_gets_the_abort_of_a_phase_and_not_what_it_made() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        for aborted in [false, true] {
            let (tasks, mut steps) = work_that_needs_an_earlier_phase();
            steps.remove("chain-step");
            steps.get_mut("either-step").unwrap().gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
            if aborted {
                crate::step_stop::tests::abort_phase(&crate::test_run(), "p1");
            }
            let mut given = String::new();
            let (report, emitted) = run_gated(&tasks, &mut steps, &mut |_, facts| {
                given = facts["made"].clone();
                crate::gate::GateDecision::Approved
            });
            assert_eq!(given == "/the/worktree", !aborted, "{given}");
            assert_eq!(given.contains("the operator aborted the phase of `made`"), aborted, "{given}");
            let ran = if aborted { vec!["either-step"] } else { vec!["needs-step", "either-step"] };
            assert_eq!(report.completed, ran);
            assert_eq!(emitted.iter().filter(|r| r.action == darkmux_flow::FlowAction::StepStart).count(), ran.len());
        }
    }

    #[test]
    fn every_step_kind_gets_a_record_without_opting_in() {
        let (task_a, step_a) = task_and_step("a", &[]); // default kind: "procedural.noop"
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let report = run_test_graph(&tasks, &mut steps);

        assert_eq!(report.step_records.len(), 1, "one record for the one step that ran");
        let rec = &report.step_records[0];
        assert_eq!(rec.step_id, "a-step");
        assert_eq!(rec.kind, "procedural.noop", "the scheduler names the step's own registry kind id");
        assert_eq!(rec.items_in, None, "the scheduler cannot know per-kind item counts");
        assert_eq!(rec.items_out, None, "same honesty contract on the output side");
    }

    #[test]
    fn step_records_reach_the_flow_stream_live_under_their_own_vocabulary() {
        let (task_a, step_a) = task_and_step("a", &[]); // default kind: "procedural.noop"
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted: Vec<FlowRecord> = Vec::new();
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_step| {},
            None,
            None,
            &[],
        )
        .unwrap();

        assert_eq!(report.step_records.len(), 1, "one summary record for the one step that ran");

        let timing: Vec<&FlowRecord> = emitted.iter().filter(|r| r.action == darkmux_flow::FlowAction::StepTiming).collect();
        assert_eq!(
            timing.len(),
            1,
            "expected exactly one \"step timing\" flow record for the one step that ran, got: {:?}",
            emitted.iter().map(|r| r.action.as_str()).collect::<Vec<_>>()
        );
        let rec = timing[0];
        assert_eq!(rec.source, Some(darkmux_flow::FlowSource::Scheduler));
        assert_eq!(rec.handle, "a-step");
        assert_eq!(
            Some(rec.payload_json()),
            Some(serde_json::to_value(&report.step_records[0]).unwrap()),
            "the flow record's payload must be the exact same StepRecord shape the summary carries"
        );
        assert!(
            !emitted.iter().any(|r| r.action == darkmux_flow::FlowAction::StepResult),
            "a procedural.noop step never emits its own \"step result\"; this pins that this \
             test's \"step timing\" record is not accidentally the OTHER vocabulary"
        );
    }

    #[test]
    fn step_timing_action_is_pinned_distinct_from_every_other_step_vocabulary() {
        assert_eq!(darkmux_flow::FlowAction::StepTiming, darkmux_flow::FlowAction::StepTiming);
        assert_ne!(darkmux_flow::FlowAction::StepTiming, darkmux_flow::FlowAction::StepResult);
        assert!(
            !STEP_LIFECYCLE_ACTIONS.contains(&darkmux_flow::FlowAction::StepTiming),
            "darkmux_flow::FlowAction::StepTiming must never collide with a lifecycle transition action"
        );
    }

    #[test]
    fn step_record_carries_a_real_duration_and_the_right_kind() {
        let kind = Arc::new(SleepKind);
        let (ta, sa) = kinded_step("slow", "test.sleep", json!({ "sleep_ms": 60 }), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa)]);

        let kinds = StepKindRegistry::new();
        kinds.register(kind).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            None,
            None,
            &[],
        )
        .unwrap();

        assert_eq!(report.step_records.len(), 1);
        let rec = &report.step_records[0];
        assert_eq!(rec.step_id, "slow-step");
        assert_eq!(rec.kind, "test.sleep");
        assert!(
            rec.wall_ms >= 50,
            "a step that slept ~60ms must carry a real, non-zero, roughly-matching \
             duration, not a placeholder — got {}ms",
            rec.wall_ms
        );
    }

    /// (#1877) One serial endpoint: `b-fast` queues behind `a-slow`, so a duration from `started_ts` would
    /// show the wait; each closure's own `Instant` does not.
    #[test]
    fn concurrent_sibling_steps_each_get_their_own_duration_not_the_waves() {
        let kind = Arc::new(SleepKind);
        // Two endpoints, so the siblings share a wave without queueing
        // behind one another.
        let (ta, sa) = kinded_step("a-slow", "test.sleep", json!({ "sleep_ms": 250, "endpoint": "slow-endpoint" }), &[]);
        let (tb, sb) = kinded_step("b-fast", "test.sleep", json!({ "sleep_ms": 0, "endpoint": "fast-endpoint" }), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa), (tb, sb)]);

        let kinds = StepKindRegistry::new();
        kinds.register(kind).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            None,
            None,
            &[],
        )
        .unwrap();

        assert_eq!(report.step_records.len(), 2, "both siblings of the one wave get their own record");
        let slow = report
            .step_records
            .iter()
            .find(|r| r.step_id == "a-slow-step")
            .expect("a-slow's record");
        let fast = report
            .step_records
            .iter()
            .find(|r| r.step_id == "b-fast-step")
            .expect("b-fast's record");
        assert!(
            slow.wall_ms >= 200,
            "the slow sibling's own ~250ms sleep must show up in ITS record — got {}ms",
            slow.wall_ms
        );
        assert!(
            fast.wall_ms < 150,
            "the fast sibling slept 0ms and had to queue behind its sibling under \
             one serial endpoint: its record must reflect ITS OWN near-zero dispatch \
             duration, never the ~250ms it spent waiting for the shared slot: got {}ms",
            fast.wall_ms
        );
    }

    /// (#2517) `a-slow` sleeps 1.5s so the two dispatches always land in different `now_unix()` seconds.
    #[test]
    fn wave_siblings_dispatched_at_different_times_get_different_started_ts() {
        let kind = Arc::new(SleepKind);
        let (ta, sa) = kinded_step("a-slow", "test.sleep", json!({ "sleep_ms": 1500 }), &[]);
        let (tb, sb) = kinded_step("b-fast", "test.sleep", json!({ "sleep_ms": 0 }), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa), (tb, sb)]);

        let kinds = StepKindRegistry::new();
        kinds.register(kind).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            None,
            None,
            &[],
        )
        .unwrap();

        let a_start = steps["a-slow-step"].started_ts.expect("a-slow actually dispatched");
        let b_start = steps["b-fast-step"].started_ts.expect("b-fast actually dispatched");
        assert!(
            b_start > a_start,
            "b-fast queued ~1.5s behind a-slow on one serial endpoint: its started_ts must \
             reflect when IT actually dispatched, not the wave-admission instant it was \
             made ready alongside a-slow (got a_start={a_start} b_start={b_start})"
        );
    }

    #[test]
    // (#2532) Serial: these steps read the process cwd on worker threads, and a sibling test deletes it.
    #[serial_test::serial]
    fn dispatch_free_siblings_do_not_serialize_behind_a_serial_endpoint() {
        const N: usize = 4;
        const SLEEP_SECS: u64 = 3;
        let pairs: Vec<_> = (0..N)
            .map(|i| {
                kinded_step(
                    &format!("sh-{i}"),
                    "procedural.shell",
                    json!({ "command": format!("sleep {SLEEP_SECS}") }),
                    &[],
                )
            })
            .collect();
        let (tasks, mut steps) = graph(pairs);

        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let t0 = Instant::now();
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            None,
            None,
            &[],
        )
        .unwrap();
        let elapsed = t0.elapsed();

        assert_eq!(report.completed.len(), N, "every shell step completes: {report:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(SLEEP_SECS * 2 + 2),
            "{N} independent dispatch-free steps each sleeping {SLEEP_SECS}s must overlap \
             (~{SLEEP_SECS}s total), never serialize behind a serial endpoint (~{}s): got {elapsed:?}",
            SLEEP_SECS * N as u64
        );
    }

    struct DeclaredSeatKind(fn() -> SeatClaim);
    impl StepKind for DeclaredSeatKind {
        fn id(&self) -> &'static str {
            "test.declared-seat"
        }
        fn seat(
            &self,
            _step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            (self.0)()
        }
        fn run(&self, _s: &Step, _t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
            Ok(StepOutcome { output: "declared".to_string(), flow_records: vec![], degraded: None })
        }
    }

    /// Run ONE `test.declared-seat` step whose kind claims `claim`, and
    /// return every flow record the scheduler emitted.
    fn records_for_seat(claim: fn() -> SeatClaim) -> Vec<FlowRecord> {
        let (t, st) = kinded_step("seat", "test.declared-seat", json!({}), &[]);
        let (tasks, mut steps) = graph(vec![(t, st)]);
        let kinds = StepKindRegistry::new();
        kinds.register(Arc::new(DeclaredSeatKind(claim))).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted = Vec::new();
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_s| {},
            None,
            None,
            &[],
        )
        .unwrap();
        emitted
    }

    fn start_seat_class(records: &[FlowRecord]) -> String {
        records
            .iter()
            .find(|r| r.action == darkmux_flow::FlowAction::StepStart)
            .map(|r| r.payload_json())
            .and_then(|p| p.get("seat_class").and_then(|v| v.as_str()).map(str::to_string))
            .unwrap_or_else(|| "<missing>".to_string())
    }

    #[test]
    #[serial_test::serial]
    fn step_start_record_carries_the_seat_class_for_every_class() {
        assert_eq!(start_seat_class(&records_for_seat(|| SeatClaim::NoModel)), "no_model");
        assert_eq!(start_seat_class(&records_for_seat(|| SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None)))), "unmanaged_endpoint");
        assert_eq!(
            start_seat_class(&records_for_seat(|| SeatClaim::LocalModelUnresolved {
                reason: "no active profile".to_string()
            })),
            "local_model_unresolved"
        );
        assert_eq!(
            start_seat_class(&records_for_seat(|| SeatClaim::LocalModel(darkmux_gestalt::Placement {
                model_key: "m".into(),
                identifier: "darkmux:m".into(),
                min_ctx: 8_000,
                seat: "step:seat".into(),
            }))),
            "local_model"
        );
    }

    #[test]
    #[serial_test::serial]
    fn unresolvable_local_seat_emits_a_loud_warning_record() {
        let records = records_for_seat(|| SeatClaim::LocalModelUnresolved {
            reason: "role `ghost` not found".to_string(),
        });
        let warn = records.iter().find(|r| r.action == darkmux_flow::FlowAction::StepSeatUnresolved).unwrap_or_else(|| {
            panic!(
                "an unresolvable local seat must emit a Warn record naming the step: {:?}",
                records.iter().map(|r| r.action.as_str()).collect::<Vec<_>>()
            )
        });
        assert!(
            matches!(warn.level, Level::Warn),
            "a lost residency lease is a warning, not info"
        );
        assert_eq!(warn.handle, "seat-step", "the record names the step it is about");
        let payload = warn.payload_json();
        assert_eq!(payload["reason"], "role `ghost` not found", "the resolver's own reason, verbatim");
        assert_eq!(payload["seat_class"], "local_model_unresolved");
        assert!(
            payload["lost"].as_str().is_some_and(|s| s.contains("lease")),
            "the record says what was lost, not only that something was: {payload}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_resolved_seat_emits_no_warning() {
        for claim in [
            (|| SeatClaim::NoModel) as fn() -> SeatClaim,
            || SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None)),
        ] {
            let records = records_for_seat(claim);
            assert!(
                !records.iter().any(|r| r.action == darkmux_flow::FlowAction::StepSeatUnresolved),
                "a cleanly-classified seat must not warn: {:?}",
                records.iter().map(|r| r.action.as_str()).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn gate_declined_step_gets_no_fabricated_record() {
        let (mut task_a, mut step_a) = task_and_step("a", &[]);
        step_a.gate = Some(crate::gate::GATE_KIND_OPERATOR.to_string());
        task_a.description = "gated task".to_string();
        let (tasks, mut steps) = graph(vec![(task_a, step_a)]);
        let kinds = StepKindRegistry::with_builtins();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| {
            crate::gate::GateDecision::Declined { reason: "operator said no".to_string() }
        };
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            Some(&mut handler),
            None,
            &[],
        )
        .unwrap();

        assert_eq!(report.errored, vec!["a-step".to_string()]);
        assert!(
            report.step_records.is_empty(),
            "a declined step never ran — it must not get a StepRecord: {:?}",
            report.step_records
        );
    }

    #[test]
    fn errored_step_that_actually_ran_still_gets_a_record_with_real_duration() {
        struct FailingSleepKind;
        impl StepKind for FailingSleepKind {
            /// (#2394) An explicit hosted seat, so these tests keep exercising endpoint serialization.
            fn seat(
                &self,
                _step: &Step,
                _task: &Task,
                _input: &BTreeMap<String, String>,
                _ctx: &StepRunCtx,
            ) -> SeatClaim {
                SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None))
            }
            fn id(&self) -> &'static str {
                "test.fail-sleep"
            }
            fn run(&self, step: &Step, _t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
                let ms = step.config.get("sleep_ms").and_then(|v| v.as_u64()).unwrap_or(0);
                std::thread::sleep(std::time::Duration::from_millis(ms));
                Err(anyhow!("boom: {}", step.id))
            }
        }

        let kind = Arc::new(FailingSleepKind);
        let (ta, sa) = kinded_step("boom", "test.fail-sleep", json!({ "sleep_ms": 60 }), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa)]);

        let kinds = StepKindRegistry::new();
        kinds.register(kind).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let mut emitted: Vec<FlowRecord> = Vec::new();
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |r| emitted.push(r),
            &mut |_s| {},
            None,
            None,
            &[],
        )
        .unwrap();

        assert_eq!(report.errored, vec!["boom-step".to_string()]);
        assert_eq!(
            report.step_records.len(),
            1,
            "an errored step that actually dispatched must still get a StepRecord"
        );
        let rec = &report.step_records[0];
        assert_eq!(rec.step_id, "boom-step");
        assert_eq!(rec.kind, "test.fail-sleep");
        assert!(
            rec.wall_ms >= 50,
            "the failed step's own ~60ms sleep must show up in its record — got {}ms",
            rec.wall_ms
        );

        let timing: Vec<&FlowRecord> = emitted.iter().filter(|r| r.action == darkmux_flow::FlowAction::StepTiming).collect();
        assert_eq!(
            timing.len(),
            1,
            "expected exactly one \"step timing\" flow record for the failed-but-ran step: {:?}",
            emitted.iter().map(|r| r.action.as_str()).collect::<Vec<_>>()
        );
        assert_eq!(timing[0].handle, "boom-step");
        assert_eq!(
            timing[0].payload_json().get("wall_ms").and_then(|v| v.as_u64()),
            Some(rec.wall_ms),
            "the flow record's wall_ms must match the in-memory StepRecord's exactly"
        );
    }

    #[test]
    #[serial_test::serial]
    fn local_wave_load_failure_gets_no_fabricated_record() {
        /// A kind whose seat is always a Local placement no test host loads, to reach the wave-load failure path.
        struct LocalModelKind;
        impl StepKind for LocalModelKind {
            fn id(&self) -> &'static str {
                "test.local-model"
            }
            fn seat(
                &self,
                _step: &Step,
                _task: &Task,
                _input: &BTreeMap<String, String>,
                _ctx: &StepRunCtx,
            ) -> SeatClaim {
                SeatClaim::LocalModel(darkmux_gestalt::Placement {
                    model_key: "unfittable-model".into(),
                    identifier: "darkmux:unfittable-model".into(),
                    min_ctx: 8_000,
                    seat: "step:needs-model".into(),
                })
            }
            fn run(&self, step: &Step, _t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
                // Never reached — the wave loader must fail before this runs.
                panic!("run() must not be called for {}: the wave load should have failed first", step.id);
            }
        }

        /// A host whose `load` always fails with a non-transient error, so the wave fails on the first attempt.
        struct FailingLoadHost;
        impl ModelHost for FailingLoadHost {
            fn list_resident(&mut self) -> std::result::Result<Vec<darkmux_gestalt::ResidentFact>, darkmux_gestalt::HostError> {
                Ok(vec![])
            }
            fn list_catalog(&mut self) -> std::result::Result<Vec<darkmux_gestalt::CatalogFact>, darkmux_gestalt::HostError> {
                Ok(vec![])
            }
            fn load(
                &mut self,
                model_key: &str,
                _identifier: &str,
                _min_ctx: u32,
                _deadline: darkmux_gestalt::Deadline,
            ) -> std::result::Result<darkmux_gestalt::LoadReport, darkmux_gestalt::HostError> {
                Err(darkmux_gestalt::HostError::UnknownModel { model_key: model_key.to_string() })
            }
            fn unload(
                &mut self,
                _target: &darkmux_gestalt::plan::OwnedTarget,
                _deadline: darkmux_gestalt::Deadline,
            ) -> std::result::Result<(), darkmux_gestalt::HostError> {
                Ok(())
            }
        }

        let (t, s) = kinded_step("needs-model", "test.local-model", json!({}), &[]);
        let (tasks, mut steps) = graph(vec![(t, s)]);

        let kinds = StepKindRegistry::new();
        kinds.register(Arc::new(LocalModelKind)).unwrap();
        let facts = Facts {
            budget: darkmux_gestalt::Budget { max_darkmux_bytes: Some(20_000_000_000) },
            ..Default::default()
        };
        let est = FixedEstimator(BTreeMap::from([("unfittable-model".to_string(), 5_000_000_000)]));
        let factory = || -> Box<dyn ModelHost> { Box::new(FailingLoadHost) };

        let report = run_step_graph(
            &crate::test_run(),
            &mut steps, &tasks, &kinds, &facts, &est, &factory,
            &mut |_r| {}, &mut |_s| {}, None, None, &[],
        )
        .unwrap();

        assert_eq!(report.errored, vec!["needs-model-step".to_string()]);
        assert!(
            report.step_records.is_empty(),
            "a load-failed step never ran — it must not get a StepRecord: {:?}",
            report.step_records
        );
        assert_eq!(steps["needs-model-step"].status, NodeStatus::Error);
    }

    // #2614: the resume gate runs before `ensure_wave_loaded`, and a refusal drops only its own step.

    /// A local-model kind (`config.model_key`) whose role is `config.seat_role` or `task.role_id`.
    struct RoleLocalModelKind;
    impl RoleLocalModelKind {
        /// The role a resume is validated against.
        fn role_of(step: &Step, task: &Task) -> Option<String> {
            step.config
                .get("seat_role")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| task.role_id.clone())
        }
    }
    impl StepKind for RoleLocalModelKind {
        fn id(&self) -> &'static str {
            "test.role-local-model"
        }
        fn seat(
            &self,
            step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            let model_key = step
                .config
                .get("model_key")
                .and_then(|v| v.as_str())
                .expect("test fixture always sets model_key")
                .to_string();
            SeatClaim::LocalModel(darkmux_gestalt::Placement {
                identifier: format!("darkmux:{model_key}"),
                model_key,
                min_ctx: 8_000,
                seat: format!("step:{}", step.id),
            })
        }
        fn run(&self, _step: &Step, _task: &Task, _input: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
            Ok(StepOutcome { output: "ok".to_string(), flow_records: vec![], degraded: None })
        }
        /// (#2614) Stands in for `dispatch.internal`'s `resume_precheck`, calling the same production validator.
        fn resume_precheck(
            &self,
            step: &Step,
            task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> Result<()> {
            let Some(resume_from) =
                step.config.get("resume_from").and_then(|v| v.as_str()).map(std::path::PathBuf::from)
            else {
                return Ok(());
            };
            let role_id = Self::role_of(step, task)
                .ok_or_else(|| anyhow::anyhow!("step `{}`: no role to validate a resume against", step.id))?;
            crate::dispatch_internal::validate_resume_checkpoint_content(&resume_from, &role_id)?;
            Ok(())
        }
    }

    /// Panics if `load` is called for `forbidden`, so a load before the refusal fails at once.
    struct PanicOnForbiddenLoadHost {
        forbidden: &'static str,
        inner: MockHost,
    }
    impl ModelHost for PanicOnForbiddenLoadHost {
        fn list_resident(&mut self) -> std::result::Result<Vec<darkmux_gestalt::ResidentFact>, darkmux_gestalt::HostError> {
            self.inner.list_resident()
        }
        fn list_catalog(&mut self) -> std::result::Result<Vec<darkmux_gestalt::CatalogFact>, darkmux_gestalt::HostError> {
            self.inner.list_catalog()
        }
        fn load(
            &mut self,
            model_key: &str,
            identifier: &str,
            min_ctx: u32,
            deadline: darkmux_gestalt::Deadline,
        ) -> std::result::Result<darkmux_gestalt::LoadReport, darkmux_gestalt::HostError> {
            assert_ne!(
                model_key, self.forbidden,
                "darkmux: the resume-checkpoint gate must run BEFORE \
                 ensure_wave_loaded: this host must never be asked to load \
                 the refused step's model (#2614)"
            );
            self.inner.load(model_key, identifier, min_ctx, deadline)
        }
        fn unload(
            &mut self,
            target: &darkmux_gestalt::plan::OwnedTarget,
            deadline: darkmux_gestalt::Deadline,
        ) -> std::result::Result<(), darkmux_gestalt::HostError> {
            self.inner.unload(target, deadline)
        }
    }

    /// Run a `RoleLocalModelKind` graph against a host that panics on
    /// `forbidden-model`.
    fn run_resume_graph(entries: Vec<(Task, Step)>) -> (BTreeMap<String, Step>, SchedulerReport) {
        let (tasks, mut steps) = graph(entries);
        let kinds = StepKindRegistry::new();
        kinds.register(Arc::new(RoleLocalModelKind)).unwrap();
        let facts = Facts {
            budget: darkmux_gestalt::Budget { max_darkmux_bytes: Some(20_000_000_000) },
            ..Default::default()
        };
        let est = FixedEstimator(BTreeMap::from([
            ("forbidden-model".to_string(), 1_000_000_000),
            ("normal-model".to_string(), 1_000_000_000),
        ]));
        let factory = || -> Box<dyn ModelHost> {
            Box::new(PanicOnForbiddenLoadHost { forbidden: "forbidden-model", inner: MockHost::new() })
        };

        let report = run_step_graph(
            &crate::test_run(),
            &mut steps, &tasks, &kinds, &facts, &est, &factory,
            &mut |_r| {}, &mut |_s| {}, None, None, &[],
        )
        .unwrap();
        (steps, report)
    }

    #[test]
    fn resume_precheck_never_reaches_the_wave_loader_for_a_generic_mission_graph_step() {
        let resume_from = tempfile::TempDir::new().unwrap(); // no checkpoint.json written

        let (mut resume_task, resume_step) = kinded_step(
            "resume",
            "test.role-local-model",
            json!({
                "model_key": "forbidden-model",
                "resume_from": resume_from.path().to_str().unwrap(),
            }),
            &[],
        );
        resume_task.role_id = Some("coder".to_string());

        let (mut ok_task, ok_step) =
            kinded_step("ok", "test.role-local-model", json!({"model_key": "normal-model"}), &[]);
        ok_task.role_id = Some("coder".to_string());

        let (steps, report) =
            run_resume_graph(vec![(resume_task, resume_step), (ok_task, ok_step)]);

        assert_eq!(steps["resume-step"].status, NodeStatus::Error);
        let message = steps["resume-step"].output.clone().unwrap_or_default();
        assert!(message.contains("RESUME CHECKPOINT NOT FOUND"), "{message}");
        assert!(report.errored.contains(&"resume-step".to_string()));

        // The sibling in the SAME wave is unaffected.
        assert_eq!(steps["ok-step"].status, NodeStatus::Complete);
        assert_eq!(steps["ok-step"].output.as_deref(), Some("ok"));
        assert!(report.completed.contains(&"ok-step".to_string()));
    }

    #[test]
    fn a_mission_that_never_reads_step_records_is_unaffected() {
        let kind = Arc::new(SleepKind);
        let (ta, sa) = kinded_step("a", "test.sleep", json!({ "sleep_ms": 0 }), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa)]);
        let emitted = run_graph_with_kind(kind, &tasks, &mut steps);
        assert!(emitted.iter().any(|r| r.action == darkmux_flow::FlowAction::StepComplete));
        assert_eq!(steps["a-step"].status, NodeStatus::Complete);
    }

    // #1877: the scheduler's wall strictly contains a kind's own inner wall; the test pins that containment.

    /// Times itself like review's kinds and reports its wall as `output`; `report_ms_override` lies, to red-prove.
    struct SelfTimedKind {
        report_ms_override: Option<u64>,
    }
    impl StepKind for SelfTimedKind {
        /// (#2394) This fixture runs no model.
        fn seat(
            &self,
            _step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            SeatClaim::NoModel
        }
        fn id(&self) -> &'static str {
            "test.self-timed"
        }
        fn run(
            &self,
            _step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> Result<StepOutcome> {
            let t0 = Instant::now();
            std::thread::sleep(std::time::Duration::from_millis(15));
            let real_wall_ms = t0.elapsed().as_millis() as u64;
            let reported_ms = self.report_ms_override.unwrap_or(real_wall_ms);
            Ok(StepOutcome { output: reported_ms.to_string(), flow_records: vec![], degraded: None })
        }
    }

    /// (#1877) Only the `>=` relationship is asserted, never a duration, so it holds under CI load.
    #[test]
    fn scheduler_outer_wall_is_never_less_than_the_kinds_own_inner_wall() {
        let kind = Arc::new(SelfTimedKind { report_ms_override: None });
        let (ta, sa) = kinded_step("timed", "test.self-timed", json!({}), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa)]);

        let kinds = StepKindRegistry::new();
        kinds.register(kind).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let report = run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            None,
            None,
            &[],
        )
        .unwrap();

        assert_eq!(report.step_records.len(), 1, "one record for the one step that ran");
        let scheduler_wall_ms = report.step_records[0].wall_ms;
        let kind_reported_wall_ms: u64 = steps["timed-step"]
            .output
            .as_ref()
            .expect("step completed and stored its self-reported wall")
            .parse()
            .expect("SelfTimedKind's output is a plain millisecond count");

        assert!(
            scheduler_wall_ms >= kind_reported_wall_ms,
            "scheduler wall_ms ({scheduler_wall_ms}) must be >= the kind's own reported wall \
             ({kind_reported_wall_ms}) — the scheduler measures strictly around the kind's \
             run_streaming call, so it can never be shorter than an honest inner measurement"
        );
    }

    /// (#1442) The endpoint is unroutable (port 1), so only an intercepting override yields the canned reply.
    #[test]
    #[serial_test::serial]
    fn dispatch_override_intercepts_dispatch_map_items_on_the_worker_thread() {
        let kinds = StepKindRegistry::with_builtins();
        let (ta, sa) = kinded_step(
            "mapped",
            "dispatch.map",
            json!({
                "model": "override-model",
                "user_template": "check {item}",
                "collection": ["alpha", "beta"],
                "endpoint": { "url": "http://127.0.0.1:1" },
                "timeout_seconds": 1,
            }),
            &[],
        );
        let (tasks, mut steps) = graph(vec![(ta, sa)]);

        let seen: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_write = seen.clone();
        let override_fn: crate::step_kinds::MapDispatchOverride =
            Arc::new(move |call: &crate::step_kinds::OverrideDispatchCall| {
                seen_write.lock().unwrap().push((
                    call.model.to_string(),
                    call.user.to_string(),
                    call.endpoint.is_some(),
                ));
                Ok(crate::single_shot::SingleShotReply {
                    content: format!("mocked reply for {}", call.user),
                    model: Some("served-by-mock".to_string()),
                    counts: darkmux_trajectory::UsageCounts { total: Some(7), ..Default::default() },
                    finish_reason: None,
                })
            });

        let facts = Facts::default();
        let est = FixedEstimator(Default::default());
        run_step_graph(
            &crate::test_run(),
            &mut steps,
            &tasks,
            &kinds,
            &facts,
            &est,
            &mock_host_factory,
            &mut |_r| {},
            &mut |_s| {},
            None,
            Some(override_fn),
            &[],
        )
        .unwrap();

        let step = &steps["mapped-step"];
        assert_eq!(step.status, NodeStatus::Complete, "the map step completed via the override");
        let results: Vec<crate::step_kinds::MapItemResult> =
            serde_json::from_str(step.output.as_deref().unwrap()).expect("map output parses");
        assert_eq!(results.len(), 2);
        for r in &results {
            assert!(r.ok, "no connection error — the transport was replaced: {:?}", r.error);
            assert!(r.content.starts_with("mocked reply for check "));
            assert_eq!(r.total_tokens, Some(7));
            assert_eq!(r.served_model.as_deref(), Some("served-by-mock"), "hosted item surfaces the mock's served model");
        }
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "one override call per item");
        assert!(calls.iter().all(|c| c.0 == "override-model" && c.2), "hosted dialect surfaced to the override");
    }

    /// (#1442) Emits `n` per-item records live; batched, they would land after the step-complete bookend.
    struct StreamingKind {
        n: usize,
    }
    impl StepKind for StreamingKind {
        /// (#2394) This fixture runs no model.
        fn seat(
            &self,
            _step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            SeatClaim::NoModel
        }
        fn id(&self) -> &'static str {
            "test.streaming"
        }
        fn run(
            &self,
            step: &Step,
            _t: &Task,
            _i: &BTreeMap<String, String>,
            ctx: &StepRunCtx,
        ) -> Result<StepOutcome> {
            for i in 0..self.n {
                let mut rec = step_lifecycle_record(&darkmux_types::session_id::RunId::mission("m-test").unwrap(), step, darkmux_flow::FlowAction::StepResult);
                // `max_tokens_sent` is the emission index: any numeric field will do.
                rec.payload = Some(darkmux_flow::Payload::StepResult(darkmux_flow::payload::StepResultPayload {
                    max_tokens_sent: Some(i as u64),
                    ..darkmux_flow::payload::StepResultPayload::new(&step.id, "test.streaming")
                }));
                ctx.emit(rec);
            }
            Ok(StepOutcome { output: "done".to_string(), flow_records: vec![], degraded: None })
        }
    }

    #[test]
    fn streaming_records_reach_emit_before_the_step_completes() {
        let log_kind = Arc::new(StreamingKind { n: 5 });
        let (ta, sa) = kinded_step("s", "test.streaming", json!({}), &[]);
        let (tasks, mut steps) = graph(vec![(ta, sa)]);

        let emitted = run_graph_with_kind(log_kind, &tasks, &mut steps);

        let item_positions: Vec<usize> = emitted
            .iter()
            .enumerate()
            .filter(|(_, r)| r.action == darkmux_flow::FlowAction::StepResult)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(item_positions.len(), 5, "all five streamed items reached emit");
        let complete_pos = emitted
            .iter()
            .position(|r| r.action == darkmux_flow::FlowAction::StepComplete)
            .expect("step complete emitted");
        assert!(
            item_positions.iter().all(|&p| p < complete_pos),
            "every streamed item lands BEFORE the step-complete bookend (live, not batched at drain): \
             items at {item_positions:?}, complete at {complete_pos}"
        );
        // Emission ORDER preserved: item i=0..5 in sequence.
        let item_indices: Vec<u64> = emitted
            .iter()
            .filter(|r| r.action == darkmux_flow::FlowAction::StepResult)
            .map(|r| r.payload_json()["max_tokens_sent"].as_u64().unwrap())
            .collect();
        assert_eq!(item_indices, vec![0, 1, 2, 3, 4], "records visible in emission order");
    }


    /// Returns `config.output_json` verbatim, a dependency-fed collection for `dispatch.map`.
    struct EmitCollectionKind;
    impl StepKind for EmitCollectionKind {
        /// (#2394) This fixture runs no model.
        fn seat(
            &self,
            _step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            SeatClaim::NoModel
        }
        fn id(&self) -> &'static str {
            "test.emit-collection"
        }
        fn run(&self, step: &Step, _t: &Task, _i: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
            let out = step
                .config
                .get("output_json")
                .and_then(|v| v.as_str())
                .unwrap_or("[]")
                .to_string();
            Ok(StepOutcome { output: out, flow_records: vec![], degraded: None })
        }
    }

    /// Records every model_key it is asked to load.
    #[derive(Default)]
    struct RecordingHost {
        loads: Arc<Mutex<Vec<String>>>,
        residents: Vec<darkmux_gestalt::ResidentFact>,
    }
    impl ModelHost for RecordingHost {
        fn list_resident(&mut self) -> std::result::Result<Vec<darkmux_gestalt::ResidentFact>, darkmux_gestalt::HostError> {
            Ok(self.residents.clone())
        }
        fn list_catalog(&mut self) -> std::result::Result<Vec<darkmux_gestalt::CatalogFact>, darkmux_gestalt::HostError> {
            Ok(vec![])
        }
        fn load(
            &mut self,
            model_key: &str,
            identifier: &str,
            min_ctx: u32,
            _deadline: darkmux_gestalt::Deadline,
        ) -> std::result::Result<darkmux_gestalt::LoadReport, darkmux_gestalt::HostError> {
            self.loads.lock().unwrap().push(model_key.to_string());
            self.residents.push(darkmux_gestalt::ResidentFact {
                identifier: identifier.to_string(),
                model_key: model_key.to_string(),
                ctx: u64::from(min_ctx),
                est_bytes: None,
                parallel: 0,
            });
            Ok(darkmux_gestalt::LoadReport { resolved_ctx: Some(u64::from(min_ctx)), ..Default::default() })
        }
        fn unload(
            &mut self,
            _target: &darkmux_gestalt::plan::OwnedTarget,
            _deadline: darkmux_gestalt::Deadline,
        ) -> std::result::Result<(), darkmux_gestalt::HostError> {
            Ok(())
        }
    }

    #[test]
    fn dispatch_map_empty_dependency_collection_loads_no_model_at_the_wave_loader() {
        // An empty upstream collection: the map's `seat()` claims `NoModel`, so nothing loads.
        let loads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let loads_for_factory = loads.clone();
        let factory = move || -> Box<dyn ModelHost> {
            Box::new(RecordingHost { loads: loads_for_factory.clone(), residents: vec![] })
        };

        let (t_src, s_src) = kinded_step(
            "src",
            "test.emit-collection",
            json!({ "output_json": "[]" }),
            &[],
        );
        let (t_map, s_map) = kinded_step(
            "map",
            "dispatch.map",
            json!({ "model": "map-model", "user_template": "check {item}", "n_ctx": 8000 }),
            &["src"],
        );
        let (tasks, mut steps) = graph(vec![(t_src, s_src), (t_map, s_map)]);

        let kinds = StepKindRegistry::with_builtins();
        kinds.register(Arc::new(EmitCollectionKind)).unwrap();
        let facts = Facts { budget: darkmux_gestalt::Budget { max_darkmux_bytes: Some(20_000_000_000) }, ..Default::default() };
        let est = FixedEstimator(BTreeMap::from([("map-model".to_string(), 5_000_000_000)]));
        run_step_graph(&crate::test_run(), &mut steps, &tasks, &kinds, &facts, &est, &factory, &mut |_r| {}, &mut |_s| {},
            None, None, &[]).unwrap();

        assert!(loads.lock().unwrap().is_empty(), "empty-collection dispatch.map loads no model");
        assert_eq!(steps["map-step"].status, NodeStatus::Complete, "the empty map short-circuits to Complete");
        assert_eq!(steps["map-step"].output.as_deref(), Some("[]"), "empty output");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_nonempty_dependency_collection_wave_loads_the_right_model() {
        // A non-empty collection loads `map-model`; the dispatch URL is unroutable, so only the load is asserted.
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev_url = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, "http://127.0.0.1:1");
        }
        let loads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let loads_for_factory = loads.clone();
        let factory = move || -> Box<dyn ModelHost> {
            Box::new(RecordingHost { loads: loads_for_factory.clone(), residents: vec![] })
        };

        let (t_src, s_src) = kinded_step(
            "src",
            "test.emit-collection",
            json!({ "output_json": "[\"x\"]" }),
            &[],
        );
        let (t_map, s_map) = kinded_step(
            "map",
            "dispatch.map",
            json!({ "model": "map-model", "user_template": "check {item}", "n_ctx": 8000, "timeout_seconds": 1 }),
            &["src"],
        );
        let (tasks, mut steps) = graph(vec![(t_src, s_src), (t_map, s_map)]);

        let kinds = StepKindRegistry::with_builtins();
        kinds.register(Arc::new(EmitCollectionKind)).unwrap();
        let facts = Facts { budget: darkmux_gestalt::Budget { max_darkmux_bytes: Some(20_000_000_000) }, ..Default::default() };
        let est = FixedEstimator(BTreeMap::from([("map-model".to_string(), 5_000_000_000)]));
        run_step_graph(&crate::test_run(), &mut steps, &tasks, &kinds, &facts, &est, &factory, &mut |_r| {}, &mut |_s| {},
            None, None, &[]).unwrap();

        unsafe {
            match prev_url {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
        let loaded = loads.lock().unwrap().clone();
        assert!(loaded.contains(&"map-model".to_string()), "the wave loader loaded the map's model: {loaded:?}");
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn an_abort_before_a_waves_model_loads_loads_nothing() {
        for aborted in ["p1", "earlier"] {
            let _state = darkmux_types::test_isolation::IsolatedState::new();
            let loads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let config = json!({ "model": "map-model", "user_template": "check {item}", "n_ctx": 8000, "collection": ["x"] });
            let (mut needed, mut done) = task_and_step("needed", &[]);
            (needed.phase_id, done.status, done.output) = ("earlier".to_string(), NodeStatus::Complete, Some("x".to_string()));
            let (tasks, mut steps) = graph(vec![(needed, done), kinded_step("map", "dispatch.map", config, &["needed"])]);
            let loads_for_factory = loads.clone();
            let factory = move || -> Box<dyn ModelHost> {
                crate::step_stop::tests::abort_phase(&crate::test_run(), aborted);
                Box::new(RecordingHost { loads: loads_for_factory.clone(), residents: vec![] })
            };
            let facts = Facts { budget: darkmux_gestalt::Budget { max_darkmux_bytes: Some(20_000_000_000) }, ..Default::default() };
            let est = FixedEstimator(BTreeMap::from([("map-model".to_string(), 5_000_000_000)]));
            run_step_graph(&crate::test_run(), &mut steps, &tasks, &StepKindRegistry::with_builtins(), &facts, &est, &factory,
                &mut |_r| {}, &mut |_s| {}, None, None, &[]).unwrap();
            assert_eq!(*loads.lock().unwrap(), Vec::<String>::new(), "{aborted}");
            let step = &steps["map-step"];
            assert_eq!((step.status, step.stop_reason.as_deref()), (NodeStatus::Abandoned, Some("darkmux mission abort --phase")), "{aborted}");
            assert!(step.output.as_deref().unwrap().contains("was not loaded"), "{:?}", step.output);
        }
    }

    /// Why: #3763.
    #[test]
    fn a_wave_works_for_the_phase_of_each_of_its_steps() {
        let (tasks, mut steps) = work_that_needs_an_earlier_phase();
        steps.insert("alone-step".to_string(), task_and_step("alone", &[]).1);
        let works_for = |phase: &str, needs: &[&str]| crate::step_stop::WorksFor {
            phase_id: phase.to_string(),
            needs: needs.iter().map(|n| n.to_string()).collect(),
        };
        let wave = ["alone-step", "chain-step", "either-step", "needs-step"].map(String::from);
        assert_eq!(wave_works_for(&wave, &steps, &tasks), [works_for("", &[]), works_for("p2", &[]), works_for("p2", &["p1"])]);
    }

    /// `needs` waits for the aborted phase and sorts first; `other` shares its wave and needs nothing. Why: #3763.
    #[test]
    #[serial_test::serial]
    fn an_abort_that_stops_one_step_of_a_wave_leaves_the_other_its_model() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let loads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let config = |model: &str| json!({ "model": model, "user_template": "check {item}", "n_ctx": 8000, "collection": ["x"] });
        let (mut needed, mut done) = task_and_step("needed", &[]);
        (needed.phase_id, done.status, done.output) = ("earlier".to_string(), NodeStatus::Complete, Some("x".to_string()));
        let (tasks, mut steps) = graph(vec![
            (needed, done),
            kinded_step("needs", "dispatch.map", config("only-its-model"), &["needed"]),
            kinded_step("other", "dispatch.map", config("map-model"), &[]),
        ]);
        let loads_for_factory = loads.clone();
        let factory = move || -> Box<dyn ModelHost> {
            crate::step_stop::tests::abort_phase(&crate::test_run(), "earlier");
            Box::new(RecordingHost { loads: loads_for_factory.clone(), residents: vec![] })
        };
        let answer: crate::step_kinds::MapDispatchOverride = Arc::new(|_: &crate::step_kinds::OverrideDispatchCall| {
            Ok(crate::single_shot::SingleShotReply { content: "fine".into(), model: None, counts: Default::default(), finish_reason: None })
        });
        let facts = Facts { budget: darkmux_gestalt::Budget { max_darkmux_bytes: Some(20_000_000_000) }, ..Default::default() };
        let est = FixedEstimator(BTreeMap::from(["map-model", "only-its-model"].map(|m| (m.to_string(), 5_000_000_000))));
        run_step_graph(&crate::test_run(), &mut steps, &tasks, &StepKindRegistry::with_builtins(), &facts, &est, &factory,
            &mut |_r| {}, &mut |_s| {}, None, Some(answer), &[]).unwrap();
        assert_eq!(*loads.lock().unwrap(), ["map-model"]);
        let ended = |id: &str| (steps[id].status, steps[id].stop_reason.as_deref(), steps[id].output.clone());
        assert_eq!(ended("other-step").0, NodeStatus::Complete, "{:?}", ended("other-step"));
        assert_eq!(ended("needs-step").0, NodeStatus::Abandoned, "{:?}", ended("needs-step"));
        assert_eq!(ended("needs-step").1, Some("darkmux mission abort --phase"));
        assert!(ended("needs-step").2.unwrap().contains("the step's model was not loaded"), "{:?}", ended("needs-step"));
    }

    /// (#3514) Planned against this machine, this wave would be `wont_fit` on a small CI runner.
    #[test]
    #[serial_test::serial]
    fn the_scheduler_never_plans_a_doubles_wave_against_this_machine() {
        let loads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let loads_for_factory = loads.clone();
        let factory = move || -> Box<dyn ModelHost> {
            Box::new(RecordingHost { loads: loads_for_factory.clone(), residents: vec![] })
        };
        let (t_src, s_src) = kinded_step("src", "test.emit-collection", json!({ "output_json": "[\"x\"]" }), &[]);
        let (t_map, s_map) = kinded_step(
            "map",
            "dispatch.map",
            json!({ "model": "map-model", "user_template": "check {item}", "n_ctx": 8000, "timeout_seconds": 1 }),
            &["src"],
        );
        let (tasks, mut steps) = graph(vec![(t_src, s_src), (t_map, s_map)]);
        let kinds = StepKindRegistry::with_builtins();
        kinds.register(Arc::new(EmitCollectionKind)).unwrap();
        let est = FixedEstimator(BTreeMap::from([("map-model".to_string(), 1u64 << 50)]));
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev_url = std::env::var(url_key).ok();
        unsafe { std::env::set_var(url_key, "http://127.0.0.1:1") };
        run_step_graph(&crate::test_run(), &mut steps, &tasks, &kinds, &Facts::default(), &est, &factory, &mut |_r| {}, &mut |_s| {},
            None, None, &[]).unwrap();
        unsafe {
            match prev_url {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
        assert!(loads.lock().unwrap().contains(&"map-model".to_string()), "{:?}", loads.lock().unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn a_map_step_whose_wave_is_refused_errors_with_its_code_and_loads_nothing() {
        let loads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let loads_for_factory = loads.clone();
        let factory = move || -> Box<dyn ModelHost> {
            Box::new(RecordingHost { loads: loads_for_factory.clone(), residents: vec![] })
        };
        let (t_src, s_src) = kinded_step("src", "test.emit-collection", json!({ "output_json": "[\"x\"]" }), &[]);
        let (t_map, s_map) = kinded_step(
            "map",
            "dispatch.map",
            json!({ "model": "map-model", "user_template": "check {item}", "n_ctx": 8000, "timeout_seconds": 1 }),
            &["src"],
        );
        let (tasks, mut steps) = graph(vec![(t_src, s_src), (t_map, s_map)]);
        let kinds = StepKindRegistry::with_builtins();
        kinds.register(Arc::new(EmitCollectionKind)).unwrap();
        let facts = Facts { budget: darkmux_gestalt::Budget { max_darkmux_bytes: Some(1_000_000_000) }, ..Default::default() };
        let est = FixedEstimator(BTreeMap::from([("map-model".to_string(), 5_000_000_000)]));
        let mut emitted = Vec::new();
        let report = run_step_graph(&crate::test_run(), &mut steps, &tasks, &kinds, &facts, &est, &factory, &mut |r| emitted.push(r), &mut |_s| {},
            None, None, &[]).unwrap();
        assert!(loads.lock().unwrap().is_empty(), "nothing loaded");
        assert!(report.errored.iter().any(|e| e.contains("map")), "the step errored: {:?}", report.errored);
        let cause = emitted
            .iter()
            .find_map(|r| match &r.payload {
                Some(darkmux_flow::Payload::StepError(p)) if r.handle == "map-step" => Some(p.cause.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the map step's step.error: {:?}", emitted.iter().map(|r| r.handle.clone()).collect::<Vec<_>>()));
        assert!(cause.contains("[wont_fit]"), "its code: {cause}");
        let started = emitted.iter().any(|r| r.handle == "map-step" && r.action == darkmux_flow::FlowAction::StepStart);
        assert!(started, "the step's own bookends: started, then errored");
    }
    /// (#1530) Requires an artifact no step provides and no caller seeds.
    struct NeedsArtifactKind;
    impl StepKind for NeedsArtifactKind {
        /// (#2394) This fixture runs no model.
        fn seat(
            &self,
            _step: &Step,
            _task: &Task,
            _input: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> SeatClaim {
            SeatClaim::NoModel
        }
        fn id(&self) -> &'static str {
            "test.needs-artifact"
        }
        fn requires(&self) -> &'static [crate::step_kinds::Port] {
            const PORTS: [crate::step_kinds::Port; 1] = [crate::step_kinds::Port::artifact("test.absent", || {
                std::sync::Arc::new(0u32) as std::sync::Arc<dyn std::any::Any + Send + Sync>
            })];
            &PORTS
        }
        fn run(
            &self,
            _s: &Step,
            _t: &Task,
            _i: &BTreeMap<String, String>,
            _ctx: &StepRunCtx,
        ) -> anyhow::Result<StepOutcome> {
            Ok(StepOutcome { output: String::new(), flow_records: Vec::new(), degraded: None })
        }
    }

    #[test]
    fn unmet_required_artifact_fails_before_any_step_runs() {
        let (t, st) = kinded_step("needy", "test.needs-artifact", json!({}), &[]);
        let (tasks, mut steps) = graph(vec![(t, st)]);
        let kinds = StepKindRegistry::with_builtins();
        kinds.register(Arc::new(NeedsArtifactKind)).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let factory = || -> Box<dyn ModelHost> { Box::new(RecordingHost::default()) };

        let err = run_step_graph(
            &crate::test_run(),
            &mut steps, &tasks, &kinds, &facts, &est, &factory,
            &mut |_r| {}, &mut |_s| {},
            None, None, &[])
        .expect_err("an unmet required artifact must fail the run");
        let msg = format!("{err:#}");
        assert!(msg.contains("test.absent"), "must name the missing artifact: {msg}");
        assert!(msg.contains("test.needs-artifact"), "must name the kind that needs it: {msg}");
        assert_eq!(
            steps["needy-step"].status,
            NodeStatus::Planned,
            "the check must fire BEFORE any step runs — nothing should have executed"
        );
    }

    #[test]
    fn a_seeded_required_artifact_satisfies_the_composition_check() {
        // The same graph, with the caller seeding what the kind requires —
        // exactly how the review and coder-phase launchers supply theirs.
        let (t, st) = kinded_step("needy", "test.needs-artifact", json!({}), &[]);
        let (tasks, mut steps) = graph(vec![(t, st)]);
        let kinds = StepKindRegistry::with_builtins();
        kinds.register(Arc::new(NeedsArtifactKind)).unwrap();
        let facts = Facts::default();
        let est = FixedEstimator::default();
        let factory = || -> Box<dyn ModelHost> { Box::new(RecordingHost::default()) };
        // (#1530) Seeded as a `String`, not the factory's `u32`: only the type-agnostic `ArtifactBus::has` passes.
        let seed: Vec<(&'static str, std::sync::Arc<dyn std::any::Any + Send + Sync>)> =
            vec![("test.absent", std::sync::Arc::new(String::from("seeded")))];

        run_step_graph(
            &crate::test_run(),
            &mut steps, &tasks, &kinds, &facts, &est, &factory,
            &mut |_r| {}, &mut |_s| {},
            None, None, &seed)
        .expect("a seeded artifact satisfies the requirement");
        assert_eq!(steps["needy-step"].status, NodeStatus::Complete);
    }

}
