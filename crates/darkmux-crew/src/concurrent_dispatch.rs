//! Runs a batch of dispatch jobs: local jobs in `plan_waves` co-residency waves, each unmanaged endpoint in
//! its own capped batch, every track interleaved on scoped threads. Why: #1230, #2772.

use anyhow::{anyhow, Result};
use crate::step_kinds::{EndpointSlot, SeatClaim};
use darkmux_flow::FlowRecord;
use darkmux_gestalt::{
    is_darkmux_owned, plan_acquire, Action, AcquireOpts, AcquireScope, CallerIntent, Deadline,
    Facts, FootprintEstimator, HostError, ModelHost, Placement, Plan, Reason,
    WaveMode, WaveSchedule,
};
use darkmux_profiles::gestalt_host::resolved_load_deadline;
use darkmux_types::client_code::ClientCode;
use darkmux_types::residency_lease;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// The registry's utility model as its namespaced identifier, which the planner never unloads; `None` when
/// none is registered, the registry does not load, or the binding is on an unmanaged endpoint (#3207).
pub fn standing_utility_binding(config_path: Option<&str>) -> Option<String> {
    let loaded = darkmux_profiles::profiles::load_registry_quiet(config_path).ok()?;
    // (#3207) A binding on an unmanaged endpoint has no instance here to hold.
    if loaded.registry.utility_is_unmanaged() {
        return None;
    }
    let id = loaded.registry.utility_model_id()?;
    Some(crate::dispatch_internal::compactor_wire_model_id(id))
}

/// The single `Facts` builder for production launchers, so none forgets the utility binding;
/// `tests/facts_conformance.rs` pins it.
pub fn standing_facts(config_path: Option<&str>) -> Facts {
    Facts { utility_binding: standing_utility_binding(config_path), ..Facts::default() }
}

/// One reconcile's snapshot; the caller must pass the utility binding or forfeit the utility hold (#3537).
pub(crate) fn reconcile_facts(residents: Vec<darkmux_gestalt::ResidentFact>, utility_binding: Option<String>) -> Facts {
    Facts { residents, utility_binding, ..Facts::default() }
}

/// A job's value plus its flow records: emitters are not `Send`, so the main thread emits them. Why: #1230.
pub type JobOutcome<T> = Result<(T, Vec<FlowRecord>)>;

pub type DispatchJob<T> = Box<dyn FnOnce() -> JobOutcome<T> + Send>;

type ResultsSink<T> = Mutex<Vec<(usize, JobOutcome<T>)>>;

/// Where a track reports outcomes, and what it asks about its jobs.
struct TrackOut<'a, T> {
    results: &'a ResultsSink<T>,
    hooks: JobHooks<'a>,
}

/// What the caller of [`run_bounded`] is told and asked about each job, by index.
#[derive(Clone, Copy)]
pub(crate) struct JobHooks<'a> {
    /// (#3195) Hears each job that waits for a slot, once.
    pub(crate) on_queued: &'a (dyn Fn(usize) + Sync),
    /// The abort that ends this job before its model loads. Why: #4039.
    pub(crate) stopped: &'a (dyn Fn(usize) -> Option<&'static str> + Sync),
}

impl JobHooks<'_> {
    #[cfg(test)]
    pub(crate) const NONE: JobHooks<'static> = JobHooks { on_queued: &|_| {}, stopped: &|_| None };
}

/// Workers inherit the spawning thread's step and its name, so the env-read audit can attribute their reads.
/// Why: #2632.
pub(crate) fn spawn_scoped_named<'scope, 'env, F, T>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    f: F,
) -> std::thread::ScopedJoinHandle<'scope, T>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    let name = std::thread::current()
        .name()
        .unwrap_or("darkmux-worker")
        .to_string();
    let step = crate::step_stop::current();
    std::thread::Builder::new()
        .name(name)
        .spawn_scoped(scope, || crate::step_stop::inherit(step, f))
        .expect("darkmux: failed to spawn scoped worker thread")
}

/// (#2643) The detached sibling of [`spawn_scoped_named`], for threads that outlive their spawner.
pub(crate) fn spawn_detached_named<F, T>(f: F) -> std::thread::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let name = std::thread::current()
        .name()
        .unwrap_or("darkmux-worker")
        .to_string();
    let step = crate::step_stop::current();
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            // (#2642) Counted inside the thread, never at the call site, so a failed spawn cannot leak an increment.
            let _counter_guard = DetachedThreadCounterGuard::new();
            crate::step_stop::inherit(step, f)
        })
        .expect("darkmux: failed to spawn worker thread")
}

/// (#2642) Live detached threads. Unconditional, not `#[cfg(test)]`: the integration test
/// `tests/dispatch_panic_thread_leak_proof.rs` links this crate without `cfg(test)`.
static ACTIVE_DETACHED_THREADS: AtomicUsize = AtomicUsize::new(0);

struct DetachedThreadCounterGuard;

impl DetachedThreadCounterGuard {
    fn new() -> Self {
        ACTIVE_DETACHED_THREADS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for DetachedThreadCounterGuard {
    fn drop(&mut self) {
        ACTIVE_DETACHED_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// (#2642) `pub` so an integration test can poll it.
pub fn active_detached_thread_count() -> usize {
    ACTIVE_DETACHED_THREADS.load(Ordering::SeqCst)
}

/// One job for [`run_bounded`]; `index` is the caller's key, carried back on its result.
pub struct QueuedJob<T> {
    pub index: usize,
    pub seat: SeatClaim,
    pub job: DispatchJob<T>,
}

/// The production [`ModelHost`] factory for [`run_bounded`]; tests pass a `MockHost` factory instead.
pub fn lms_host_factory() -> Box<dyn ModelHost> {
    // (#316) Managed seats are LM Studio's, which always has a load lifecycle (ENGINES.md section 9.3).
    darkmux_profiles::engine::lmstudio()
        .host()
        .expect("LM Studio has a load lifecycle")
}

/// Runs `jobs` on interleaved tracks, one per seat class (#2394). Results come back in completion order,
/// tagged by `index`.
pub(crate) fn run_bounded<T: Send + 'static>(
    jobs: Vec<QueuedJob<T>>,
    facts: &Facts,
    est: &(dyn FootprintEstimator + Sync),
    dispatch_free_cap: usize,
    host_factory: &(dyn Fn() -> Box<dyn ModelHost> + Sync),
    room: Option<&crate::lms_room::ServerRoom<'_>>,
    hooks: JobHooks<'_>,
) -> Result<Vec<(usize, JobOutcome<T>)>> {
    // Each local placement's seat gets a job-unique suffix so identical placements stay distinguishable;
    // `seat` never bears on the planner's decisions (#1230).
    let mut local_by_seat: HashMap<String, (usize, DispatchJob<T>)> = HashMap::new();
    let mut placements: Vec<Placement> = Vec::new();
    // (#3035) One batch per unmanaged endpoint, keyed by the endpoint.
    let mut endpoint_jobs: BTreeMap<String, EndpointBatch<T>> = BTreeMap::new();
    // (#2394) The dispatch-free track: its own cap and thread, never merged into `endpoint_jobs`.
    let mut dispatch_free_jobs: Vec<(usize, DispatchJob<T>)> = Vec::new();

    // (#1452) Captured before partitioning, to reconcile a panicked job's missing result.
    let all_indices: Vec<usize> = jobs.iter().map(|q| q.index).collect();

    // (#2394) No `_` arm: a new `SeatClaim` variant must fail to compile here.
    for q in jobs {
        match q.seat {
            SeatClaim::LocalModel(mut placement) => {
                placement.seat = format!("{}#job{}", placement.seat, q.index);
                local_by_seat.insert(placement.seat.clone(), (q.index, q.job));
                placements.push(placement);
            }
            SeatClaim::UnmanagedEndpoint(slot) => endpoint_jobs.entry(slot.key().to_string()).or_insert_with(|| EndpointBatch::new(slot)).jobs.push((q.index, q.job)),
            // #1509's fail-open: runs with no wave load or lease, one at a time; the caller already warned.
            SeatClaim::LocalModelUnresolved { .. } => {
                let slot = EndpointSlot::unresolved_local();
                endpoint_jobs.entry(slot.key().to_string()).or_insert_with(|| EndpointBatch::new(slot)).jobs.push((q.index, q.job))
            }
            SeatClaim::NoModel => dispatch_free_jobs.push((q.index, q.job)),
        }
    }

    let schedule = schedule_waves(&placements, facts, est, host_factory, room)?;

    let results: ResultsSink<T> = Mutex::new(Vec::new());
    let out = TrackOut { results: &results, hooks };
    let out = &out;

    std::thread::scope(|scope| {
        let local_track = (!local_by_seat.is_empty() || !schedule.refusals.is_empty()).then(|| {
            spawn_scoped_named(scope, || {
                run_local_waves(schedule, local_by_seat, out, est, host_factory, facts.utility_binding.as_deref(), room)
            })
        });
        let endpoint_tracks: Vec<_> = endpoint_jobs
            .into_values()
            .map(|batch| {
                note_serial_endpoint(&batch.slot, batch.jobs.len());
                let width = batch.slot.width();
                spawn_scoped_named(scope, move || run_capped_batches(batch.jobs, width, out))
            })
            .collect();
        // (#2394) Its own thread, so a long dispatch-free wait never holds a hosted-endpoint slot.
        let dispatch_free_track = (!dispatch_free_jobs.is_empty()).then(|| {
            spawn_scoped_named(scope, || run_capped_batches(dispatch_free_jobs, dispatch_free_cap, out))
        });

        // (#1452) An explicit join absorbs a track's panic so the other jobs' results survive;
        // the panicked job is reconciled to an `Err` below.
        if let Some(h) = local_track {
            let _ = h.join();
        }
        for h in endpoint_tracks {
            let _ = h.join();
        }
        if let Some(h) = dispatch_free_track {
            let _ = h.join();
        }
    });

    let mut results = results.into_inner().expect("no thread panicked while holding the results lock");

    // (#1452) An index with no result means its job panicked: synthesize a terminal `Err` (contract 2).
    let seen: HashSet<usize> = results.iter().map(|(i, _)| *i).collect();
    for index in all_indices {
        if !seen.contains(&index) {
            results.push((
                index,
                Err(anyhow!(
                    "darkmux: a dispatch job panicked mid-wave and produced no terminal \
                     result (see stderr for the panic payload) — recorded as a step error so \
                     the run fails loud rather than stranding the step Running (#1452)"
                )),
            ));
        }
    }
    Ok(results)
}

/// (#3508) Pack local placements into waves against the machine's memory; a caller-supplied pool, or
/// unknown memory, is planned on as given.
pub(crate) fn schedule_waves(
    placements: &[Placement],
    facts: &Facts,
    est: &(dyn FootprintEstimator + Sync),
    host_factory: &(dyn Fn() -> Box<dyn ModelHost> + Sync),
    room: Option<&crate::lms_room::ServerRoom<'_>>,
) -> Result<WaveSchedule> {
    let refused = |e| anyhow!("darkmux: unexpected wave refusal under Auto mode: {e}");
    let as_given = placements.is_empty() || !facts.pools.is_empty() || room.is_some_and(|r| r.pools().is_empty());
    if as_given {
        return darkmux_gestalt::plan_waves(placements, facts, est, WaveMode::Auto).map_err(refused);
    }
    let mut host = host_factory();
    let own = crate::lms_room::ServerRoom::for_host(host.as_ref());
    let room = room.unwrap_or(&own);
    if room.pools().is_empty() {
        return darkmux_gestalt::plan_waves(placements, facts, est, WaveMode::Auto).map_err(refused);
    }
    let residents = host.list_resident().unwrap_or_default();
    let pools = room.wave_pools(&residents, placements, facts.utility_binding.as_deref());
    let pricing = crate::lms_room::LoadPricing::for_placements(placements, &residents, est, host.as_mut());
    let machine = Facts { residents, pools, ..facts.clone() };
    // (#3514) Packed on the potential; refused only on the commitment.
    let packed = darkmux_gestalt::plan_waves(placements, &machine, &pricing.potential(), WaveMode::Auto).map_err(refused)?;
    if packed.refusals.is_empty() {
        return Ok(packed);
    }
    darkmux_gestalt::plan_waves(placements, &machine, &pricing.commitment(), WaveMode::Auto).map_err(refused)
}

/// The local track: waves run in order, each wave's jobs at once; refusals never run.
/// (#1360) A wave whose load fails never dispatches; each of its jobs gets that error.
fn run_local_waves<T: Send + 'static>(
    schedule: WaveSchedule,
    mut by_seat: HashMap<String, (usize, DispatchJob<T>)>,
    out: &TrackOut<'_, T>,
    est: &(dyn FootprintEstimator + Sync),
    host_factory: &(dyn Fn() -> Box<dyn ModelHost> + Sync),
    utility_binding: Option<&str>,
    room: Option<&crate::lms_room::ServerRoom<'_>>,
) {
    let mut host = host_factory();
    // (#1487, #2651) Held for the whole track; Drop withdraws only this guard's share, on return or unwind.
    let lease_guard = residency_lease::LeaseGuard::acquire();
    let own = crate::lms_room::ServerRoom::for_host(host.as_ref());
    let room = room.unwrap_or(&own);
    for refusal in &schedule.refusals {
        if let Some((index, _job)) = by_seat.remove(&refusal.placement.seat) {
            out.results.lock().expect("results mutex poisoned").push((
                index,
                Err(never_fits(&refusal.placement.model_key, &refusal.reason)),
            ));
        }
    }
    // (#3195) Every remaining job waits for its wave's model: report each once, before any wave loads.
    for (index, _) in by_seat.values() {
        (out.hooks.on_queued)(*index);
    }
    let out = &TrackOut { results: out.results, hooks: JobHooks { on_queued: &|_| {}, ..out.hooks } };
    for wave in &schedule.waves {
        let wave = &still_wanted(wave, &mut by_seat, out);
        if wave.is_empty() {
            continue;
        }
        if let Err(e) = ensure_wave_loaded(wave, est, host.as_mut(), &lease_guard, utility_binding, room) {
            for placement in wave {
                if let Some((index, _job)) = by_seat.remove(&placement.seat) {
                    out.results.lock().expect("results mutex poisoned").push((
                        index,
                        Err(wave_failure(&e, &placement.model_key)),
                    ));
                }
            }
            continue;
        }
        // (#2772) Read residents after the load, when `parallel` is first known; a failed read caps at 1.
        let residents = host.list_resident().unwrap_or_default();
        run_loaded_wave(wave, &mut by_seat, &residents, out);
    }
}

/// (#2772) Same-identifier jobs share one resident instance and its cap; different identifiers
/// run on their own threads.
fn run_loaded_wave<T: Send + 'static>(
    wave: &[Placement],
    by_seat: &mut HashMap<String, (usize, DispatchJob<T>)>,
    residents: &[darkmux_gestalt::ResidentFact],
    out: &TrackOut<'_, T>,
) {
    let mut by_identifier: HashMap<String, Vec<(usize, DispatchJob<T>)>> = HashMap::new();
    for placement in wave {
        let Some(pair) = by_seat.remove(&placement.seat) else { continue };
        by_identifier.entry(placement.identifier.clone()).or_default().push(pair);
    }
    std::thread::scope(|wave_scope| {
        for (identifier, id_jobs) in by_identifier {
            let cap = local_seat_cap(residents, &identifier);
            spawn_scoped_named(wave_scope, move || {
                run_capped_batches(id_jobs, cap, out);
            });
        }
    });
}

/// The wave without the jobs an abort already ended, whose models no one else may want. Why: #4039.
fn still_wanted<T>(wave: &[Placement], by_seat: &mut HashMap<String, (usize, DispatchJob<T>)>, out: &TrackOut<'_, T>) -> Vec<Placement> {
    let mut wanted = Vec::with_capacity(wave.len());
    for placement in wave {
        let stop = by_seat.get(&placement.seat).and_then(|(index, _)| (out.hooks.stopped)(*index).map(|stop| (*index, stop)));
        let Some((index, stop)) = stop else {
            wanted.push(placement.clone());
            continue;
        };
        by_seat.remove(&placement.seat);
        let refused = anyhow!("interrupted by `{stop}`: the step's model was not loaded");
        out.results.lock().expect("results mutex poisoned").push((index, Err(refused)));
    }
    wanted
}

/// (#2772) `env > config.json > declared PARALLEL`; an identifier missing from `residents` caps at 1.
fn local_seat_cap(residents: &[darkmux_gestalt::ResidentFact], identifier: &str) -> usize {
    let declared = residents
        .iter()
        .find(|r| r.identifier == identifier)
        .map(|r| r.parallel)
        .filter(|p| *p > 0)
        .unwrap_or(1);
    darkmux_types::config_access::local_dispatch_concurrency(declared).max(1) as usize
}

/// (#1487) Bounded hold-not-fail: a few attempts for a concurrent lease-holder to free RAM; not a scheduler.
const BLOCKED_BY_HOLDER_RETRY_ATTEMPTS: u32 = 3;
const BLOCKED_BY_HOLDER_RETRY_DELAY: Duration = Duration::from_millis(300);

enum PlanExecOutcome {
    Loaded,
    /// Typed so the caller can retry the one reason that resolves with time. Why: #2669.
    Blocked { model_key: String, reason: Reason },
    HostFailed { detail: String, host_error: HostError },
    /// (#3511) An unload's precondition no longer held: not run, and the wave plans again.
    Drifted { identifier: String, why: String },
}

/// Run `plan`'s actions in order, deciding every refusal before the first mutation, with no rollback
/// on a host failure. `committed` names only `darkmux:*` mutations, so an alias goes unreported (#2674).
fn execute_plan(
    plan: &Plan,
    host: &mut dyn ModelHost,
    deadline: Deadline,
    committed: &mut Vec<String>,
    held: &dyn Fn() -> Vec<String>,
    // (#3509) Called right before each load begins: the wave lets go of the
    // residency lock there.
    before_load: &mut dyn FnMut(),
) -> PlanExecOutcome {
    if let Some(refused) = refused_before_mutating(plan, host) {
        return refused;
    }
    for planned in &plan.actions {
        match &planned.action {
            Action::Reuse { .. } => {}
            Action::Unload { target } => {
                if let Some(stop) = run_unload(target, &planned.precondition, host, deadline, committed, held) {
                    return stop;
                }
            }
            Action::Load { model_key, identifier, min_ctx } => {
                before_load();
                // (#1135 class) A load the host reports below `min_ctx` is
                // a failure, never a wave that runs truncated.
                if let Err(host_error) = darkmux_gestalt::load_verified(host, model_key, identifier, *min_ctx, deadline) {
                    return PlanExecOutcome::HostFailed {
                        detail: format!(
                            "load failed for \"{model_key}\" (\"{identifier}\"): {host_error}"
                        ),
                        host_error,
                    };
                }
                if is_darkmux_owned(identifier) {
                    committed.push(format!("loaded \"{identifier}\" at {min_ctx} context"));
                }
            }
            Action::Block { model_key, .. } => {
                // Unreachable for a `plan_acquire` plan (the gate above) —
                // kept so this stays total rather than panicking.
                return PlanExecOutcome::Blocked {
                    model_key: model_key.clone(),
                    reason: planned.reason.clone(),
                };
            }
        }
    }
    PlanExecOutcome::Loaded
}

/// The refuse-fast gate (#2674): every Block first, then (#1135 class) every load past the model's
/// catalog maximum context, refused before an unload evicts anything.
fn refused_before_mutating(plan: &Plan, host: &mut dyn ModelHost) -> Option<PlanExecOutcome> {
    if let Some((model_key, reason)) = plan.actions.iter().find_map(|p| match &p.action {
        Action::Block { model_key, .. } => Some((model_key.clone(), p.reason.clone())),
        _ => None,
    }) {
        return Some(PlanExecOutcome::Blocked { model_key, reason });
    }
    plan.actions.iter().find_map(|p| match &p.action {
        Action::Load { model_key, identifier, min_ctx } => {
            darkmux_gestalt::check_context_limit(host, model_key, *min_ctx).err().map(|host_error| PlanExecOutcome::HostFailed {
                detail: format!("load refused for \"{model_key}\" (\"{identifier}\"): {host_error}"),
                host_error,
            })
        }
        _ => None,
    })
}

/// One planned unload, re-verified just before it runs (#3511); `Some` stops the plan.
fn run_unload(
    target: &darkmux_gestalt::OwnedTarget,
    precondition: &darkmux_gestalt::Precondition,
    host: &mut dyn ModelHost,
    deadline: Deadline,
    committed: &mut Vec<String>,
    held: &dyn Fn() -> Vec<String>,
) -> Option<PlanExecOutcome> {
    let identifier = target.identifier().to_string();
    if let darkmux_gestalt::Precondition::ResidentPresent { at_ctx, .. } = precondition {
        let residents = host.list_resident().unwrap_or_default();
        let present = residents.iter().any(|r| r.identifier == identifier && at_ctx.is_none_or(|c| r.ctx == c));
        if !present {
            return Some(PlanExecOutcome::Drifted { identifier, why: "it is no longer resident as planned".into() });
        }
    }
    // The leases last, nearest the unload.
    if held().contains(&identifier) {
        return Some(PlanExecOutcome::Drifted { identifier, why: "a running dispatch took it up".into() });
    }
    if let Err(host_error) = host.unload(target, deadline) {
        return Some(PlanExecOutcome::HostFailed { detail: format!("unload failed for \"{identifier}\": {host_error}"), host_error });
    }
    if is_darkmux_owned(&identifier) {
        committed.push(format!("unloaded \"{identifier}\""));
    }
    None
}

/// (#2674) What a failing wave changed on the host, described, never judged (#44).
fn partial_execution_note(committed: &[String]) -> String {
    if committed.is_empty() {
        return String::new();
    }
    format!(
        " — before giving up, this wave had already changed darkmux-owned residency: {} \
         (`darkmux machine status` lists what is resident now; darkmux-owned residents only — \
         user-loaded models were never touched)",
        committed.join(", ")
    )
}

/// Make one wave's placements resident before its jobs dispatch, on fresh facts (#1360), reconciling
/// Exclusive with every other holder's lease pinned (#1487, #2663). Never call from inside a `StepKind` (#2628).
pub(crate) fn ensure_wave_loaded(
    placements: &[Placement],
    est: &(dyn FootprintEstimator + Sync),
    host: &mut dyn ModelHost,
    lease: &residency_lease::LeaseGuard,
    utility_binding: Option<&str>,
    room: &crate::lms_room::ServerRoom<'_>,
) -> Result<()> {
    crate::step_stop::bail_if_stopped("the wave's model was not loaded")?;
    let unique = collapse_duplicates(placements);

    // (#1487, #2651) Write this guard's lease before planning, so a concurrent reconcile sees it pinned early.
    let own_models: Vec<String> = unique.iter().map(|p| p.identifier.clone()).collect();
    lease.write(&own_models)
        .map_err(|e| anyhow!("darkmux: could not write this wave's residency lease: {e}"))?;

    let wave = WaveLoad {
        unique: &unique,
        own_models: &own_models,
        est,
        lease,
        utility_binding,
        room,
        deadline: resolved_load_deadline(),
    };
    let mut attempt: u32 = 0;
    // (#2674) Committed mutations across attempts, reported only on a failing exit.
    let mut committed: Vec<String> = Vec::new();
    loop {
        attempt += 1;
        // (#3509) One decide-then-load step, read fresh each attempt: the
        // call a machine-wide residency lock wraps.
        let (outcome, pinned, starting) = wave.decide_and_load(host, &mut committed)?;
        if let PlanExecOutcome::Loaded = outcome {
            wave.mark_loaded(starting);
            return Ok(());
        }
        // A try that did not load ends its reservation.
        drop(starting);
        settle_attempt(outcome, attempt, &pinned, &committed)?;
        std::thread::sleep(BLOCKED_BY_HOLDER_RETRY_DELAY);
    }
}

/// (#3509) One try's reservation of its loads (ended when dropped) and the workers' footprint read before.
#[derive(Debug)]
struct Starting {
    reserved: darkmux_types::residency_reservation::Reserved,
    workers_before: Option<u64>,
}

struct WaveLoad<'a> {
    unique: &'a [Placement],
    own_models: &'a [String],
    est: &'a (dyn FootprintEstimator + Sync),
    lease: &'a residency_lease::LeaseGuard,
    utility_binding: Option<&'a str>,
    room: &'a crate::lms_room::ServerRoom<'a>,
    deadline: Deadline,
}

impl WaveLoad<'_> {
    /// One attempt: read, plan, make room, execute. (#3509) Under the residency lock, released right
    /// before the first `lms load` begins, never held across a load.
    fn decide_and_load(&self, host: &mut dyn ModelHost, committed: &mut Vec<String>) -> Result<(PlanExecOutcome, Vec<String>, Option<Starting>)> {
        let lock = match self.lock_unless_reused(host, committed)? {
            Ok(lock) => lock,
            Err(reused) => return Ok((PlanExecOutcome::Loaded, reused, None)),
        };
        let residents = host
            .list_resident()
            .map_err(|e| anyhow!("darkmux: could not read LMStudio residents (`lms ps`): {e}{}", partial_execution_note(committed)))?;
        // (#3508) The machine's reclaimable memory, as the engine path reads
        // it: free pages alone would evict on every dispatch.
        let pools = self.room.pools();
        let facts = Facts { residents, pools, utility_binding: self.utility_binding.map(str::to_string), ..Default::default() };

        // Every other holder's lease, read fresh each attempt (#2663), minus this wave's identifiers it
        // should lead while every holder is still only acquiring (#2672).
        let pinned = self.held();
        let opts = AcquireOpts { pinned: pinned.clone(), ..AcquireOpts::new(CallerIntent::Auto, AcquireScope::Exclusive) };
        // (#3508) Priced as `darkmux machine resources` prices a resident,
        // where the caller's estimator has no figure.
        let pricing = crate::lms_room::LoadPricing::for_placements(self.unique, &facts.residents, self.est, host);
        // (#3514) Planned on the commitment: the planner's refusals rest on
        // what a load takes when it is made, never on its potential.
        let plan = plan_acquire(self.unique, &facts, opts, &pricing.commitment());
        // (#3506) Idle engine servers count in the memory budget: stopped first, or the wave is refused.
        let evict = crate::lms_room::Evict { lease: self.lease, pinned: &pinned, loads: Vec::new() };
        crate::lms_room::make_room(&plan, &facts, &pricing, &evict, self.room, committed)
            .map_err(|refusal| room_refused(refusal, committed))?;
        let starting = self.reserve(&plan, &facts, &pricing)?;
        let mut lock = lock;
        // Watched while it loads: a load that returns onto a machine whose
        // memory pressure turned critical is unloaded again and refused.
        let (outcome, critical) = crate::lms_room::watching_pressure(self.room.machine, self.room.bounds.poll, || {
            execute_plan(&plan, host, self.deadline, committed, &|| self.held(), &mut || drop(lock.take()))
        });
        if let Some(reading) = critical.filter(|_| matches!(outcome, PlanExecOutcome::Loaded)) {
            return Err(self.cut_loads(&plan, &reading, host, committed));
        }
        Ok((outcome, pinned, starting))
    }

    /// Unload what `plan` just loaded and refuse `memory_in_use`; a load another dispatch took up stays.
    fn cut_loads(&self, plan: &Plan, reading: &str, host: &mut dyn ModelHost, committed: &[String]) -> anyhow::Error {
        let loaded: Vec<String> = plan
            .actions
            .iter()
            .filter_map(|a| match &a.action {
                Action::Load { identifier, .. } => Some(identifier.clone()),
                _ => None,
            })
            .collect();
        let held = |id: &str| self.held().iter().any(|h| h == id);
        let refusal = crate::lms_room::cut_for_pressure(&loaded, reading, &held, &mut |id| {
            let target = darkmux_gestalt::OwnedTarget::claim(id, Some(id)).map_err(|e| anyhow!("`{}` is not darkmux's to unload", e.identifier))?;
            host.unload(&target, self.deadline).map_err(|e| anyhow!("{e}"))
        });
        room_refused(refusal, committed)
    }

    /// (#3509, #3514) Reserve the loads' commitment under the lock, before they begin.
    fn reserve(&self, plan: &Plan, facts: &Facts, pricing: &crate::lms_room::LoadPricing<'_>) -> Result<Option<Starting>> {
        let Some(need) = darkmux_gestalt::plan_room(plan, facts, &pricing.commitment()) else { return Ok(None) };
        let reserved = darkmux_types::residency_reservation::Reserved::begin(need.need_bytes).map_err(|e| {
            wave_error(Some(ClientCode::ModelStartFailed), format!("could not record this wave's reservation ({e:#}); check that darkmux's home is writable"))
        })?;
        Ok(Some(Starting { reserved, workers_before: (self.room.workers)() }))
    }

    /// (#3514) The residency lock, or `Err` with the leases when the wave only reuses: a reuse never waits
    /// on the lock. A double host's loads take no memory, so it never takes the lock.
    fn lock_unless_reused(
        &self,
        host: &mut dyn ModelHost,
        committed: &[String],
    ) -> Result<std::result::Result<Option<darkmux_types::residency_lock::ResidencyLock>, Vec<String>>> {
        if !host.on_this_machine() {
            return Ok(Ok(None));
        }
        let unlocked = |e: anyhow::Error| {
            wave_error(Some(ClientCode::ModelStartFailed), format!("could not take darkmux's residency lock ({e:#}); check that darkmux's home is writable"))
        };
        if let Some(lock) = darkmux_types::residency_lock::try_acquire().map_err(unlocked)? {
            return Ok(Ok(Some(lock)));
        }
        if let Some(reused) = self.reuse_only(host, committed)? {
            return Ok(Err(reused));
        }
        darkmux_types::residency_lock::acquire().map(|l| Ok(Some(l))).map_err(unlocked)
    }

    /// (#3514) The leases, when the wave only reuses residents at its context; `None` when it must lock.
    fn reuse_only(&self, host: &mut dyn ModelHost, committed: &[String]) -> Result<Option<Vec<String>>> {
        let residents = host
            .list_resident()
            .map_err(|e| anyhow!("darkmux: could not read LMStudio residents (`lms ps`): {e}{}", partial_execution_note(committed)))?;
        let facts = reconcile_facts(residents, self.utility_binding.map(str::to_string));
        let pinned = self.held();
        let opts = AcquireOpts { pinned: pinned.clone(), ..AcquireOpts::new(CallerIntent::Auto, AcquireScope::Exclusive) };
        let plan = plan_acquire(self.unique, &facts, opts, self.est);
        let reuses = plan.actions.iter().all(|a| matches!(a.action, Action::Reuse { .. }));
        Ok(reuses.then_some(pinned))
    }

    /// What every other live darkmux dispatch holds, read now (the comment
    /// in [`Self::decide_and_load`] says which).
    fn held(&self) -> Vec<String> {
        let mut pinned = self.lease.all_live_leased_models();
        let led = self.lease.identifiers_i_should_lead(self.own_models);
        pinned.retain(|id| !led.contains(id));
        pinned
    }

    /// (#2672) Flip this guard's lease entry to loaded; best-effort, since the lease is never the truth.
    /// (#3509) A reserved wave keeps its reservation until its memory pages in.
    fn mark_loaded(&self, starting: Option<Starting>) {
        if let Some(st) = starting {
            (self.room.settle)(st.reserved, st.workers_before);
        }
        if let Err(e) = self.lease.mark_loaded(self.own_models) {
            eprintln!("darkmux: could not mark this wave's residency lease as loaded (non-fatal): {e}");
        }
    }
}

/// `Ok` to retry, or the wave's error, carrying its memory code (#3510).
fn settle_attempt(outcome: PlanExecOutcome, attempt: u32, pinned: &[String], committed: &[String]) -> Result<()> {
    let retries_left = attempt < BLOCKED_BY_HOLDER_RETRY_ATTEMPTS;
    match outcome {
        PlanExecOutcome::Loaded => Ok(()),
        PlanExecOutcome::Blocked { model_key, reason } => settle_blocked(&model_key, &reason, attempt, committed),
        PlanExecOutcome::Drifted { identifier, why } => {
            if retries_left {
                return Ok(());
            }
            let message = format!(
                "could not load for this wave after {attempt} attempt(s): \"{identifier}\" was to be unloaded, but {why}{}",
                partial_execution_note(committed)
            );
            Err(wave_error(Some(ClientCode::Busy), message))
        }
        PlanExecOutcome::HostFailed { detail, host_error } => settle_host_failed(&detail, &host_error, attempt, pinned, committed),
    }
}

/// [`settle_attempt`] for a planner refusal.
fn settle_blocked(model_key: &str, reason: &Reason, attempt: u32, committed: &[String]) -> Result<()> {
    // (#2669, #2672) Retry only a clearable claim; a same-plan collision regenerates the same Block.
    if matches!(reason, Reason::ClaimedResidentInsufficientCtx { clearable: true, .. })
        && attempt < BLOCKED_BY_HOLDER_RETRY_ATTEMPTS
    {
        return Ok(());
    }
    let message = format!(
        "cannot load \"{model_key}\" for this wave after {attempt} attempt(s) — {reason}{}",
        partial_execution_note(committed)
    );
    Err(wave_error(block_code(reason), message))
}

/// [`settle_attempt`] for a failed host call.
fn settle_host_failed(detail: &str, host_error: &HostError, attempt: u32, pinned: &[String], committed: &[String]) -> Result<()> {
    let insufficient = matches!(host_error, HostError::InsufficientResources { .. });
    if insufficient && !pinned.is_empty() {
        if attempt < BLOCKED_BY_HOLDER_RETRY_ATTEMPTS {
            return Ok(());
        }
        let message = format!(
            "could not load for this wave after {attempt} attempt(s) — \
             blocked by (a) concurrent live darkmux command holding {pinned:?} \
             ({detail}); this is transient contention, not a capacity failure — \
             retry once the other command frees its model{}",
            partial_execution_note(committed)
        );
        return Err(wave_error(Some(ClientCode::Busy), message));
    }
    let (code, why) = if insufficient {
        (ClientCode::MemoryInUse, "no concurrent darkmux command has this RAM pinned: memory something other than darkmux holds")
    } else {
        (ClientCode::ModelStartFailed, "the load failed")
    };
    Err(wave_error(Some(code), format!("could not load for this wave: {detail} ({why}){}", partial_execution_note(committed))))
}

/// (#3514) Each job's error for a wave that could not load, its refusal code kept.
fn wave_failure(e: &anyhow::Error, model_key: &str) -> anyhow::Error {
    let text = format!("darkmux: could not load \"{model_key}\" for this wave: {e:#}");
    match crate::engine_dispatch::refusal_code(e) {
        Some(code) => crate::engine_dispatch::RefusedRun { code, text }.into(),
        None => anyhow!(text),
    }
}

/// (#3514) A placement no wave can hold, as its job's error: with its code,
/// read by `refusal_code` and named on the step's `step.error`.
fn never_fits(model_key: &str, reason: &Reason) -> anyhow::Error {
    let text = format!("darkmux: \"{model_key}\" never fits a co-residency wave — {reason}");
    match block_code(reason) {
        Some(code) => crate::engine_dispatch::RefusedRun { code: code.as_str(), text: format!("{text} [{}]", code.as_str()) }.into(),
        None => anyhow!(text),
    }
}

/// (#3510) A planner refusal's stable client code; a same-plan collision has none.
fn block_code(reason: &Reason) -> Option<ClientCode> {
    match reason {
        Reason::ClaimedResidentInsufficientCtx { clearable: true, .. } => Some(ClientCode::Busy),
        Reason::ForeignDuplicateNoCapacity { .. } => Some(ClientCode::MemoryInUse),
        Reason::BudgetRefuse { .. } => Some(ClientCode::WontFit),
        // The utility binding frees when no dispatch needs it: retryable.
        Reason::UtilityHeldResident { .. } => Some(ClientCode::Busy),
        Reason::UnknownModelKey { .. } => Some(ClientCode::EngineUnavailable),
        _ => None,
    }
}

/// A wave's error: an `EngineRefusal` when it has a code, so
/// `refusal_code` reads it as it reads the engine path's.
fn wave_error(code: Option<ClientCode>, message: String) -> anyhow::Error {
    match code {
        Some(code) => anyhow::Error::new(crate::engine_dispatch::refuse(code, message)),
        None => anyhow!("darkmux: {message}"),
    }
}

/// (#1442) Collapse same-model placements to one at the max `min_ctx`: a duplicated stale-ctx
/// reconcile would unload twice and fail the wave.
fn collapse_duplicates(placements: &[Placement]) -> Vec<Placement> {
    let mut unique: Vec<Placement> = Vec::with_capacity(placements.len());
    for p in placements {
        match unique.iter_mut().find(|u| u.model_key == p.model_key && u.identifier == p.identifier) {
            Some(u) => u.min_ctx = u.min_ctx.max(p.min_ctx),
            None => unique.push(p.clone()),
        }
    }
    unique
}

/// (#3506) A wave the machine's memory cannot hold, as its refusal under what it already changed.
fn room_refused(refusal: crate::engine_dispatch::EngineRefusal, committed: &[String]) -> anyhow::Error {
    anyhow::Error::new(refusal)
        .context(format!("darkmux: this wave's LM Studio load was refused{}", partial_execution_note(committed)))
}

/// (#3035) One unmanaged endpoint's queued jobs and the slot they claimed.
struct EndpointBatch<T> {
    slot: EndpointSlot,
    jobs: Vec<(usize, DispatchJob<T>)>,
}

impl<T> EndpointBatch<T> {
    fn new(slot: EndpointSlot) -> Self {
        Self { slot, jobs: Vec::new() }
    }
}

/// (#3035) Once per endpoint per process, say that an endpoint with no `limits.concurrent_calls` runs
/// serially. Serial is per process, never across processes.
fn note_serial_endpoint(slot: &EndpointSlot, queued: usize) {
    static NOTED: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    let noted = NOTED.get_or_init(|| Mutex::new(HashSet::new()));
    note_serial_endpoint_in(slot, queued, noted, &mut |line| {
        #[cfg(test)]
        SAID.with(|said| said.borrow_mut().push(line.to_string()));
        eprintln!("{line}")
    });
}

#[cfg(test)]
thread_local! {
    /// What [`note_serial_endpoint`] said on this thread (a test reads it).
    static SAID: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// [`note_serial_endpoint`] against an explicit "already said" set and sink.
fn note_serial_endpoint_in(
    slot: &EndpointSlot,
    queued: usize,
    noted: &Mutex<HashSet<String>>,
    say: &mut dyn FnMut(&str),
) {
    if slot.declared().is_some() || queued < 2 || !slot.is_endpoint() {
        return;
    }
    if !noted.lock().unwrap_or_else(|p| p.into_inner()).insert(slot.key().to_string()) {
        return;
    }
    say(&format!(
        "darkmux: endpoint {} has no limits.concurrent_calls; its calls run one at a time. \
         Set it to run them in parallel.",
        slot.label()
    ));
}

fn run_capped_batches<T: Send + 'static>(
    mut capped_jobs: Vec<(usize, DispatchJob<T>)>,
    cap: usize,
    out: &TrackOut<'_, T>,
) {
    let width = darkmux_types::config_access::jobs_at_once(cap);
    // (#3195) Every job past the first batch waits for a slot: say so
    // now, before any of them runs.
    for (index, _) in capped_jobs.iter().skip(width) {
        (out.hooks.on_queued)(*index);
    }
    let results = out.results;
    for batch in capped_jobs.chunks_mut(width) {
        // A panicked batch must not end the track: the queued jobs still run (#3035); `run_bounded`
        // reconciles the panicked index (#1452).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::thread::scope(|batch_scope| {
                for (index, job) in batch.iter_mut() {
                    let index = *index;
                    // Swap the job out of its `chunks_mut` slot so the closure can own it.
                    let job: DispatchJob<T> = std::mem::replace(job, Box::new(|| unreachable!()));
                    spawn_scoped_named(batch_scope, move || {
                        let outcome = job();
                        results.lock().expect("results mutex poisoned").push((index, outcome));
                    });
                }
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_gestalt::{mock::MockHost, Budget, FixedEstimator, ResidentFact};
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;

    #[test]
    #[serial_test::serial]
    fn lms_host_factory_lists_residents_through_the_local_engine() {
        let tmp = TempDir::new().unwrap();
        let bin = tmp.path().join("lms");
        std::fs::write(
            &bin,
            "#!/bin/sh\n[ \"$1\" = ps ] || exit 1\n\
             echo '[{\"identifier\":\"darkmux:m\",\"modelKey\":\"m\",\"status\":\"idle\",\"sizeBytes\":1000000000,\"contextLength\":4096}]'\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };

        let listed = lms_host_factory().list_resident();

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        let ids: Vec<String> = listed.expect("the fake `lms ps` answers").into_iter().map(|r| r.identifier).collect();
        assert_eq!(ids, vec!["darkmux:m".to_string()]);
    }

    /// (#2663) Production `pinned` must come from `LeaseGuard::all_live_leased_models`, never the bare
    /// free function, which misses same-process siblings.
    #[test]
    fn no_production_pinned_computation_bypasses_all_live_leased_models() {
        for (name, src) in [
            ("concurrent_dispatch.rs", include_str!("concurrent_dispatch.rs")),
            ("engine_dispatch.rs", include_str!("engine_dispatch.rs")),
            ("lms_room.rs", include_str!("lms_room.rs")),
        ] {
            let production = src.split("\nmod tests").next().unwrap_or(src);
            // Why: #3142. A file with no such call no longer computes `pinned`.
            let mut computed = 0;
            for (line_no, line) in production.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue; // doc/line comments reference the free function by name
                }
                if let Some(idx) = line.find("live_leased_models(") {
                    computed += 1;
                    let prefix = &line[..idx];
                    assert!(
                        prefix.ends_with("all_"),
                        "{name}:{}: production code calls the bare `live_leased_models` \
                         free function directly — every `AcquireOpts.pinned` computation \
                         must go through `LeaseGuard::all_live_leased_models` instead \
                         (#2663): {line:?}",
                        line_no + 1,
                    );
                }
            }
            assert!(computed > 0, "{name} computes no `pinned` set: name the file that does now");
        }
    }

    /// Hermetic host for synthetic fixtures; `ensure_wave_loaded`'s host is injected for this (#1360).
    fn mock_host_factory() -> Box<dyn ModelHost> {
        Box::new(MockHost::new())
    }

    /// [`super::run_bounded`] with no machine: these tests plan on the facts
    /// they set.
    fn run_bounded<T: Send + 'static>(
        jobs: Vec<QueuedJob<T>>,
        facts: &Facts,
        est: &(dyn FootprintEstimator + Sync),
        dispatch_free_cap: usize,
        host_factory: &(dyn Fn() -> Box<dyn ModelHost> + Sync),
    ) -> Result<Vec<(usize, JobOutcome<T>)>> {
        super::run_bounded(jobs, facts, est, dispatch_free_cap, host_factory, Some(&crate::lms_room::ServerRoom::without_machine()), JobHooks::NONE)
    }

    /// [`super::ensure_wave_loaded`] in its host's room: a double's loads
    /// take none of this machine's memory, so nothing here reads it.
    fn ensure_wave_loaded(
        placements: &[Placement],
        est: &(dyn FootprintEstimator + Sync),
        host: &mut dyn ModelHost,
        lease: &residency_lease::LeaseGuard,
        utility_binding: Option<&str>,
    ) -> Result<()> {
        let room = crate::lms_room::ServerRoom::for_host(&*host);
        super::ensure_wave_loaded(placements, est, host, lease, utility_binding, &room)
    }

    /// Points `DARKMUX_HOME` at a tempdir for the lease; pair with `#[serial_test::serial]`.
    struct LeaseTestEnv {
        _tmp: TempDir,
        prev: Option<String>,
    }
    impl LeaseTestEnv {
        fn new() -> Self {
            let tmp = TempDir::new().expect("tempdir for DARKMUX_HOME");
            let prev = std::env::var("DARKMUX_HOME").ok();
            unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
            Self { _tmp: tmp, prev }
        }
        fn home(&self) -> &Path {
            self._tmp.path()
        }
    }
    impl Drop for LeaseTestEnv {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    fn placement(model_key: &str, min_ctx: u32) -> Placement {
        Placement {
            model_key: model_key.to_string(),
            identifier: format!("darkmux:{model_key}"),
            min_ctx,
            seat: "probe".to_string(),
        }
    }

    fn ok_job(index: usize, marker: Arc<AtomicU32>) -> DispatchJob<usize> {
        Box::new(move || {
            marker.fetch_add(1, Ordering::SeqCst);
            Ok((index, vec![]))
        })
    }

    /// High-water-mark tracker: counts jobs in flight at once instead of timing them, which flaked under
    /// coverage and mutation runs (#2772).
    #[derive(Default)]
    struct Concurrency {
        current: AtomicUsize,
        max: AtomicUsize,
    }

    impl Concurrency {
        fn enter(self: &Arc<Self>) -> ConcurrencyGuard {
            let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(now, Ordering::SeqCst);
            ConcurrencyGuard { tracker: self.clone() }
        }
        fn max_observed(&self) -> usize {
            self.max.load(Ordering::SeqCst)
        }
    }

    struct ConcurrencyGuard {
        tracker: Arc<Concurrency>,
    }

    impl Drop for ConcurrencyGuard {
        fn drop(&mut self) {
            self.tracker.current.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Why: #3763.
    #[serial_test::serial]
    #[test]
    fn no_wave_loads_its_model_once_its_phase_was_aborted() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new().cataloged("m", 1_000);
        let wave = [Placement { model_key: "m".into(), identifier: "darkmux:m".into(), min_ctx: 4_096, seat: "step:s".into() }];
        let lease_guard = residency_lease::LeaseGuard::acquire();
        crate::step_stop::tests::abort_phase(&crate::test_run(), "p1");
        let mut load = || ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None);
        let err = crate::step_stop::within(&crate::test_run(), "p1", &mut load).unwrap_err().to_string();
        assert!(err.contains("darkmux mission abort --phase"), "{err}");
        crate::step_stop::within(&crate::test_run(), "p2", &mut load).unwrap();
        let loads = host.ops.iter().filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::Load { .. })).count();
        assert_eq!(loads, 1, "only the phase that goes on loads it: {:?}", host.ops);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_collapses_duplicate_placements_before_planning() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:m", "m", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![
            Placement { model_key: "m".into(), identifier: "darkmux:m".into(), min_ctx: 68_000, seat: "step:probe-0".into() },
            Placement { model_key: "m".into(), identifier: "darkmux:m".into(), min_ctx: 64_000, seat: "step:probe-1".into() },
        ];
        let lease_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None)
            .expect("duplicate placements reconcile once, never a second NotResident unload");

        let unloads: Vec<_> = host
            .ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::Unload { .. }))
            .collect();
        assert_eq!(unloads.len(), 1, "one unload for the stale resident: {:?}", host.ops);
        let loads: Vec<_> = host
            .ops
            .iter()
            .filter_map(|op| match op {
                darkmux_gestalt::mock::HostOp::Load { min_ctx, .. } => Some(*min_ctx),
                _ => None,
            })
            .collect();
        assert_eq!(loads, vec![68_000], "one load, at the duplicates' MAX min_ctx: {:?}", host.ops);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_evicts_a_darkmux_owned_orphan_not_in_the_desired_set() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:orphan", "orphan", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 8_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None).expect("the wanted model loads");

        assert_eq!(
            host.ops,
            vec![
                darkmux_gestalt::mock::HostOp::ListResident,
                // Re-read right before the unload (#3511).
                darkmux_gestalt::mock::HostOp::ListResident,
                darkmux_gestalt::mock::HostOp::Unload { identifier: "darkmux:orphan".to_string() },
                darkmux_gestalt::mock::HostOp::Load {
                    model_key: "m".to_string(),
                    identifier: "darkmux:m".to_string(),
                    min_ctx: 8_000,
                },
            ],
            "the stale orphan is evicted (pass 1) before the desired model loads"
        );
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_keeps_the_standing_utility_binding_resident() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:util-4b", "util-4b", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 8_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, Some("darkmux:util-4b"))
            .expect("the wanted model loads");

        assert_eq!(
            host.ops,
            vec![
                darkmux_gestalt::mock::HostOp::ListResident,
                darkmux_gestalt::mock::HostOp::Load {
                    model_key: "m".to_string(),
                    identifier: "darkmux:m".to_string(),
                    min_ctx: 8_000,
                },
            ],
            "the utility binding is never unloaded by a dispatch that does not name it"
        );
    }

    #[test]
    fn standing_utility_binding_is_the_namespaced_identifier() {
        let dir = tempfile::tempdir().unwrap();
        for (spelling, expected) in [("qwen/qwen3-4b-2507", "darkmux:qwen/qwen3-4b-2507"), ("darkmux:util-4b", "darkmux:util-4b")] {
            let path = dir.path().join("profiles.json");
            std::fs::write(
                &path,
                format!(r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":8000}}]}}}},"internal":{{"utility":{{"id":"{spelling}","n_ctx":32000}}}}}}"#),
            )
            .unwrap();
            assert_eq!(standing_utility_binding(path.to_str()).as_deref(), Some(expected));
        }
        let none = dir.path().join("none.json");
        std::fs::write(&none, r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8000}]}}}"#).unwrap();
        assert_eq!(standing_utility_binding(none.to_str()), None);
        // (#3207) A binding on an unmanaged endpoint: nothing here to hold.
        let unmanaged = dir.path().join("unmanaged.json");
        std::fs::write(
            &unmanaged,
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8000}]}},"endpoints":{"mlx":{"url":"http://h/v1"}},
                "internal":{"utility":{"id":"u","n_ctx":8000,"endpoint":"mlx"}}}"#,
        )
        .unwrap();
        assert_eq!(standing_utility_binding(unmanaged.to_str()), None);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_never_evicts_a_model_pinned_by_a_live_external_lease() {
        let env = LeaseTestEnv::new();
        // A live OTHER process: this test's own pid is excluded from the pinned read.
        let mut holder = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawning a short-lived holder process");
        let holder_pid = holder.id();
        let residency_dir = env.home().join("residency");
        std::fs::create_dir_all(&residency_dir).unwrap();
        std::fs::write(
            residency_dir.join(format!("{holder_pid}.lease")),
            format!(r#"{{"pid":{holder_pid},"models":["darkmux:orphan"]}}"#),
        )
        .expect("hand-writing a lease for the external holder pid");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:orphan", "orphan", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 8_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None).expect("the wanted model loads");

        let unloads: Vec<_> = host
            .ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::Unload { .. }))
            .collect();
        assert!(unloads.is_empty(), "a pinned resident must never be evicted: {:?}", host.ops);
        assert!(
            host.residents.iter().any(|r| r.identifier == "darkmux:orphan"),
            "the pinned orphan must still be resident afterward: {:?}",
            host.residents
        );
        assert!(
            host.ops.iter().any(|op| matches!(
                op,
                darkmux_gestalt::mock::HostOp::Load { identifier, .. } if identifier == "darkmux:m"
            )),
            "the wave's own desired model still loads: {:?}",
            host.ops
        );

        let _ = holder.kill();
        let _ = holder.wait();
    }


    /// The sibling marks loaded (#2672), so it stays pinned whichever token is lower.
    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_never_reconciles_over_a_live_same_process_sibling_at_insufficient_ctx_2669(
    ) {
        let _env = LeaseTestEnv::new();

        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:m".to_string()]).expect("sibling writes its lease");
        sibling_guard
            .mark_loaded(&["darkmux:m".to_string()])
            .expect("sibling confirms it is genuinely resident, not merely acquiring");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:m", "m", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 68_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None)
            .expect_err("a live sibling's model at insufficient ctx must Block, not reconcile");

        assert!(
            host.ops.iter().all(|op| !matches!(op, darkmux_gestalt::mock::HostOp::Unload { .. })),
            "the pinned sibling's model must never be unloaded: {:?}",
            host.ops
        );
        assert!(
            host.residents.iter().any(|r| r.identifier == "darkmux:m" && r.ctx == 32_000),
            "the pinned sibling's model must still be resident, at its original ctx, afterward: \
             {:?}",
            host.residents
        );
        assert!(err.to_string().contains("darkmux:m"), "the error names the claimed model: {err:#}");

        drop(sibling_guard);
        drop(own_guard);
    }

    /// Loaded as well as leased (#2672), so it stays pinned whichever pid is lower.
    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_never_reconciles_over_a_live_external_process_lease_at_insufficient_ctx_2669(
    ) {
        let env = LeaseTestEnv::new();
        let mut holder = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawning a short-lived holder process");
        let holder_pid = holder.id();
        let residency_dir = env.home().join("residency");
        std::fs::create_dir_all(&residency_dir).unwrap();
        std::fs::write(
            residency_dir.join(format!("{holder_pid}.lease")),
            format!(r#"{{"pid":{holder_pid},"models":["darkmux:m"],"loaded":["darkmux:m"]}}"#),
        )
        .expect("hand-writing a lease for the external holder pid");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:m", "m", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 68_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None).expect_err(
            "a live EXTERNAL process's pinned model at insufficient ctx must Block, not reconcile",
        );

        assert!(
            host.ops.iter().all(|op| !matches!(op, darkmux_gestalt::mock::HostOp::Unload { .. })),
            "the externally-pinned model must never be unloaded: {:?}",
            host.ops
        );
        assert!(
            host.residents.iter().any(|r| r.identifier == "darkmux:m" && r.ctx == 32_000),
            "the externally-pinned model must still be resident, at its original ctx, afterward: \
             {:?}",
            host.residents
        );
        assert!(err.to_string().contains("darkmux:m"), "the error names the claimed model: {err:#}");

        let _ = holder.kill();
        let _ = holder.wait();
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_still_reconciles_an_unpinned_stale_resident_2669() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:m", "m", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 68_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None)
            .expect("an unpinned stale resident still reconciles");

        assert_eq!(
            host.ops,
            vec![
                darkmux_gestalt::mock::HostOp::ListResident,
                // Re-read right before the unload (#3511).
                darkmux_gestalt::mock::HostOp::ListResident,
                darkmux_gestalt::mock::HostOp::Unload { identifier: "darkmux:m".to_string() },
                darkmux_gestalt::mock::HostOp::Load {
                    model_key: "m".to_string(),
                    identifier: "darkmux:m".to_string(),
                    min_ctx: 68_000,
                },
            ],
            "the #2669 guard must not block a routine, un-pinned reconcile"
        );
    }

    // #2674 refuse-fast: the first two tests hand-build plans with a mutation ahead of the Block.

    fn owned(identifier: &str) -> darkmux_gestalt::OwnedTarget {
        darkmux_gestalt::OwnedTarget::claim(identifier, None).expect("namespaced target")
    }

    fn claimed_block(model_key: &str, identifier: &str) -> darkmux_gestalt::PlannedAction {
        darkmux_gestalt::PlannedAction {
            action: Action::Block {
                model_key: model_key.to_string(),
                resident_identifier: Some(identifier.to_string()),
            },
            reason: Reason::ClaimedResidentInsufficientCtx {
                identifier: identifier.to_string(),
                resident_ctx: 32_000,
                min_ctx: 68_000,
                clearable: true,
            },
            precondition: darkmux_gestalt::Precondition::None,
        }
    }

    #[test]
    fn execute_plan_refuses_before_committing_a_preceding_unload_2674() {
        let plan = Plan {
            actions: vec![
                darkmux_gestalt::PlannedAction {
                    action: Action::Unload { target: owned("darkmux:orphan") },
                    reason: Reason::NoLongerDesired,
                    precondition: darkmux_gestalt::Precondition::ResidentPresent {
                        identifier: "darkmux:orphan".into(),
                        at_ctx: Some(8_000),
                    },
                },
                claimed_block("m", "darkmux:m"),
            ],
            ..Default::default()
        };
        let mut host = MockHost::new()
            .resident("darkmux:orphan", "orphan", 8_000, Some(1_000))
            .resident("darkmux:m", "m", 32_000, Some(1_000));
        let mut committed = Vec::new();
        let outcome =
            execute_plan(&plan, &mut host, Deadline::from_secs(1), &mut committed, &Vec::new, &mut || {});

        assert!(matches!(outcome, PlanExecOutcome::Blocked { .. }), "the plan refuses");
        assert!(
            host.ops.is_empty(),
            "a refused plan must dispatch ZERO host calls — the pass-1 unload ahead of the \
             Block must never commit (#2674): {:?}",
            host.ops
        );
        assert!(committed.is_empty(), "nothing committed: {committed:?}");
        assert_eq!(host.residents.len(), 2, "residency is untouched: {:?}", host.residents);
    }

    #[test]
    fn execute_plan_refuses_before_committing_a_preceding_load_2674() {
        let plan = Plan {
            actions: vec![
                darkmux_gestalt::PlannedAction {
                    action: Action::Load {
                        model_key: "fresh".into(),
                        identifier: "darkmux:fresh".into(),
                        min_ctx: 8_000,
                    },
                    reason: Reason::NoResident,
                    precondition: darkmux_gestalt::Precondition::NoResidentForModelKey {
                        model_key: "fresh".into(),
                    },
                },
                claimed_block("m", "darkmux:m"),
            ],
            ..Default::default()
        };
        let mut host = MockHost::new().resident("darkmux:m", "m", 32_000, Some(1_000));
        let mut committed = Vec::new();
        let outcome =
            execute_plan(&plan, &mut host, Deadline::from_secs(1), &mut committed, &Vec::new, &mut || {});

        assert!(matches!(outcome, PlanExecOutcome::Blocked { .. }), "the plan refuses");
        assert!(
            host.ops.is_empty(),
            "a refused plan must dispatch ZERO host calls (#2674): {:?}",
            host.ops
        );
        assert!(committed.is_empty(), "nothing committed: {committed:?}");
    }

    /// An unload of the orphan, then a load of `fresh`.
    fn unload_then_load(at_ctx: Option<u64>) -> Plan {
        Plan {
            actions: vec![
                darkmux_gestalt::PlannedAction {
                    action: Action::Unload { target: owned("darkmux:orphan") },
                    reason: Reason::NoLongerDesired,
                    precondition: darkmux_gestalt::Precondition::ResidentPresent { identifier: "darkmux:orphan".into(), at_ctx },
                },
                darkmux_gestalt::PlannedAction {
                    action: Action::Load { model_key: "fresh".into(), identifier: "darkmux:fresh".into(), min_ctx: 8_000 },
                    reason: Reason::NoResident,
                    precondition: darkmux_gestalt::Precondition::NoResidentForModelKey { model_key: "fresh".into() },
                },
            ],
            ..Default::default()
        }
    }

    fn unloaded_anything(host: &MockHost) -> bool {
        host.ops.iter().any(|op| matches!(op, darkmux_gestalt::mock::HostOp::Unload { .. }))
    }

    #[test]
    fn execute_plan_never_unloads_a_resident_a_dispatch_took_up_since_the_plan() {
        let mut host = MockHost::new().resident("darkmux:orphan", "orphan", 8_000, Some(1_000));
        let mut committed = Vec::new();
        let held = || vec!["darkmux:orphan".to_string()];
        let outcome = execute_plan(&unload_then_load(Some(8_000)), &mut host, Deadline::from_secs(1), &mut committed, &held, &mut || {});
        assert!(matches!(&outcome, PlanExecOutcome::Drifted { identifier, .. } if identifier == "darkmux:orphan"));
        assert!(!unloaded_anything(&host) && !host.ops.iter().any(|op| matches!(op, darkmux_gestalt::mock::HostOp::Load { .. })), "{:?}", host.ops);
        assert!(committed.is_empty());
    }

    #[test]
    fn execute_plan_checks_an_unloads_precondition_right_before_it() {
        for (resident_ctx, at_ctx, drifts) in [(8_000, Some(8_000), false), (16_000, Some(8_000), true), (16_000, None, false)] {
            let mut host = MockHost::new().resident("darkmux:orphan", "orphan", resident_ctx, Some(1_000));
            let outcome = execute_plan(&unload_then_load(at_ctx), &mut host, Deadline::from_secs(1), &mut Vec::new(), &Vec::new, &mut || {});
            assert_eq!(matches!(outcome, PlanExecOutcome::Drifted { .. }), drifts, "resident at {resident_ctx}, planned at {at_ctx:?}");
            assert_eq!(unloaded_anything(&host), !drifts);
        }
        let mut gone = MockHost::new();
        let outcome = execute_plan(&unload_then_load(None), &mut gone, Deadline::from_secs(1), &mut Vec::new(), &Vec::new, &mut || {});
        assert!(matches!(outcome, PlanExecOutcome::Drifted { .. }), "a resident that left is not unloaded");
    }

    #[test]
    fn a_drift_replans_and_only_then_is_busy() {
        let drift = || PlanExecOutcome::Drifted { identifier: "darkmux:x".into(), why: "a running dispatch took it up".into() };
        settle_attempt(drift(), 1, &[], &[]).expect("the first drift replans");
        let err = settle_attempt(drift(), BLOCKED_BY_HOLDER_RETRY_ATTEMPTS, &[], &[]).expect_err("spent");
        assert_eq!(crate::engine_dispatch::refusal_code(&err), Some("busy"), "{err:#}");
    }

    /// A host that loads every model at `at` context, whatever was asked,
    /// and says so in its report (LM Studio capping `--context-length`).
    struct LoadsAt {
        inner: MockHost,
        at: u64,
    }

    impl ModelHost for LoadsAt {
        fn list_resident(&mut self) -> Result<Vec<ResidentFact>, HostError> {
            self.inner.list_resident()
        }
        fn list_catalog(&mut self) -> Result<Vec<darkmux_gestalt::CatalogFact>, HostError> {
            self.inner.list_catalog()
        }
        fn load(&mut self, model_key: &str, identifier: &str, min_ctx: u32, deadline: Deadline) -> Result<darkmux_gestalt::LoadReport, HostError> {
            self.inner.load(model_key, identifier, min_ctx, deadline)?;
            Ok(darkmux_gestalt::LoadReport { resolved_ctx: Some(self.at), ..Default::default() })
        }
        fn unload(&mut self, target: &darkmux_gestalt::OwnedTarget, deadline: Deadline) -> Result<(), HostError> {
            self.inner.unload(target, deadline)
        }
    }

    #[test]
    fn execute_plan_fails_a_load_that_lands_below_its_context() {
        // The load of `fresh` at 8000 alone.
        let plan = Plan { actions: unload_then_load(None).actions.split_off(1), ..Default::default() };
        let mut host = LoadsAt { inner: MockHost::new(), at: 4_096 };
        let outcome = execute_plan(&plan, &mut host, Deadline::from_secs(1), &mut Vec::new(), &Vec::new, &mut || {});
        let PlanExecOutcome::HostFailed { detail, .. } = &outcome else { panic!("the load at 4096 was not a failure") };
        for part in ["darkmux:fresh", "4096", "8000", "n_ctx"] {
            assert!(detail.contains(part), "names {part}: {detail}");
        }
        let mut at_ctx = LoadsAt { inner: MockHost::new(), at: 8_000 };
        let outcome = execute_plan(&plan, &mut at_ctx, Deadline::from_secs(1), &mut Vec::new(), &Vec::new, &mut || {});
        assert!(matches!(outcome, PlanExecOutcome::Loaded), "a load at the asked context loads");
    }

    #[test]
    fn execute_plan_refuses_a_load_beyond_the_models_context_before_any_unload() {
        let mut host = MockHost::new().resident("darkmux:orphan", "orphan", 8_000, Some(1_000)).context_limited("fresh", 4_096);
        let mut committed = Vec::new();
        let outcome = execute_plan(&unload_then_load(Some(8_000)), &mut host, Deadline::from_secs(1), &mut committed, &Vec::new, &mut || {});
        let PlanExecOutcome::HostFailed { detail, host_error } = outcome else { panic!("the load beyond 4096 was not refused") };
        assert!(matches!(host_error, HostError::ContextBeyondModel { limit: 4_096, asked: 8_000, .. }), "{host_error:?}");
        assert!(host.ops.is_empty(), "nothing unloaded or loaded: {:?}", host.ops);
        assert!(committed.is_empty());
        let err = settle_attempt(PlanExecOutcome::HostFailed { detail, host_error }, 1, &[], &[]).expect_err("never retried");
        assert_eq!(crate::engine_dispatch::refusal_code(&err), Some("model_start_failed"), "{err:#}");
        assert!(format!("{err:#}").contains("`n_ctx` to 4096 or less"), "{err:#}");

        let mut roomy = MockHost::new().resident("darkmux:orphan", "orphan", 8_000, Some(1_000)).context_limited("fresh", 8_000);
        let outcome = execute_plan(&unload_then_load(Some(8_000)), &mut roomy, Deadline::from_secs(1), &mut Vec::new(), &Vec::new, &mut || {});
        assert!(matches!(outcome, PlanExecOutcome::Loaded), "a model that takes 8000 loads at 8000");
    }

    /// A host whose second `lms ps` (the re-read before the first unload)
    /// is when another dispatch takes the orphan up.
    struct TakenUpMidPlan {
        inner: MockHost,
        lists: u32,
        sibling: Option<residency_lease::LeaseGuard>,
    }

    impl ModelHost for TakenUpMidPlan {
        fn list_resident(&mut self) -> Result<Vec<ResidentFact>, HostError> {
            self.lists += 1;
            if self.lists == 2 {
                let g = residency_lease::LeaseGuard::acquire();
                g.write(&["darkmux:orphan".to_string()]).unwrap();
                g.mark_loaded(&["darkmux:orphan".to_string()]).unwrap();
                self.sibling = Some(g);
            }
            self.inner.list_resident()
        }
        fn list_catalog(&mut self) -> Result<Vec<darkmux_gestalt::CatalogFact>, HostError> {
            self.inner.list_catalog()
        }
        fn load(&mut self, model_key: &str, identifier: &str, min_ctx: u32, deadline: Deadline) -> Result<darkmux_gestalt::LoadReport, HostError> {
            self.inner.load(model_key, identifier, min_ctx, deadline)
        }
        fn unload(&mut self, target: &darkmux_gestalt::OwnedTarget, deadline: Deadline) -> Result<(), HostError> {
            self.inner.unload(target, deadline)
        }
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_replans_around_a_resident_taken_up_mid_plan() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let inner = MockHost::new().resident("darkmux:orphan", "orphan", 8_000, Some(1_000));
        let mut host = TakenUpMidPlan { inner, lists: 0, sibling: None };
        let lease_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&[placement("m", 8_000)], &est, &mut host, &lease_guard, None).expect("loads beside it");
        let unloaded = host.inner.ops.iter().any(|op| matches!(op, darkmux_gestalt::mock::HostOp::Unload { .. }));
        assert!(!unloaded, "the orphan a dispatch took up was never unloaded: {:?}", host.inner.ops);
        drop(host.sibling.take());
    }

    #[test]
    fn an_lm_studio_shortfall_carries_a_stable_code() {
        let code = |outcome, pinned: &[String]| {
            crate::engine_dispatch::refusal_code(&settle_attempt(outcome, BLOCKED_BY_HOLDER_RETRY_ATTEMPTS, pinned, &[]).unwrap_err())
        };
        let short = || PlanExecOutcome::HostFailed {
            detail: "x".into(),
            host_error: HostError::InsufficientResources { detail: "no RAM".into() },
        };
        assert_eq!(code(short(), &[]), Some("memory_in_use"), "LM Studio's guardrail with nothing of darkmux's held");
        assert_eq!(code(short(), &["darkmux:other".to_string()]), Some("busy"));
        let foreign = PlanExecOutcome::Blocked {
            model_key: "m".into(),
            reason: Reason::ForeignDuplicateNoCapacity { foreign_identifier: "m".into(), foreign_bytes: None, est_bytes: 2, limit_bytes: 1 },
        };
        assert_eq!(code(foreign, &[]), Some("memory_in_use"));
        let budget = PlanExecOutcome::Blocked { model_key: "m".into(), reason: Reason::BudgetRefuse { est_bytes: 2, budget_bytes: 1 } };
        assert_eq!(code(budget, &[]), Some("wont_fit"));
        let utility = PlanExecOutcome::Blocked {
            model_key: "m".into(),
            reason: Reason::UtilityHeldResident { identifier: "darkmux:u".into(), held_bytes: 1, est_bytes: 2, over_bytes: 1, budget_bytes: 2 },
        };
        assert_eq!(code(utility, &[]), Some("busy"), "the utility binding frees when no dispatch needs it");
        let collision = PlanExecOutcome::Blocked {
            model_key: "m".into(),
            reason: Reason::ClaimedResidentInsufficientCtx { identifier: "darkmux:m".into(), resident_ctx: 1, min_ctx: 2, clearable: false },
        };
        assert_eq!(code(collision, &[]), None, "a same-plan collision is no memory shortfall");
    }

    #[test]
    fn execute_plan_still_runs_a_plan_with_no_refusal_2674() {
        let plan = Plan {
            actions: vec![
                darkmux_gestalt::PlannedAction {
                    action: Action::Unload { target: owned("darkmux:orphan") },
                    reason: Reason::NoLongerDesired,
                    precondition: darkmux_gestalt::Precondition::ResidentPresent {
                        identifier: "darkmux:orphan".into(),
                        at_ctx: Some(8_000),
                    },
                },
                darkmux_gestalt::PlannedAction {
                    action: Action::Load {
                        model_key: "fresh".into(),
                        identifier: "darkmux:fresh".into(),
                        min_ctx: 8_000,
                    },
                    reason: Reason::NoResident,
                    precondition: darkmux_gestalt::Precondition::NoResidentForModelKey {
                        model_key: "fresh".into(),
                    },
                },
            ],
            ..Default::default()
        };
        let mut host = MockHost::new().resident("darkmux:orphan", "orphan", 8_000, Some(1_000));
        let mut committed = Vec::new();
        let outcome =
            execute_plan(&plan, &mut host, Deadline::from_secs(1), &mut committed, &Vec::new, &mut || {});

        assert!(matches!(outcome, PlanExecOutcome::Loaded), "a Block-free plan still runs");
        assert_eq!(
            host.ops,
            vec![
                // The unload's re-read of the residents (#3511).
                darkmux_gestalt::mock::HostOp::ListResident,
                darkmux_gestalt::mock::HostOp::Unload { identifier: "darkmux:orphan".to_string() },
                darkmux_gestalt::mock::HostOp::Load {
                    model_key: "fresh".to_string(),
                    identifier: "darkmux:fresh".to_string(),
                    min_ctx: 8_000,
                },
            ],
        );
        assert_eq!(
            committed,
            vec![
                "unloaded \"darkmux:orphan\"".to_string(),
                "loaded \"darkmux:fresh\" at 8000 context".to_string(),
            ],
        );
    }

    #[test]
    fn execute_plan_records_committed_effects_before_a_genuine_host_failure_2674() {
        // A live host error is not a decided refusal: the committed unload stays, and is recorded (#2674).
        let plan = Plan {
            actions: vec![
                darkmux_gestalt::PlannedAction {
                    action: Action::Unload { target: owned("darkmux:m") },
                    reason: Reason::InsufficientCtx,
                    precondition: darkmux_gestalt::Precondition::ResidentPresent {
                        identifier: "darkmux:m".into(),
                        at_ctx: Some(32_000),
                    },
                },
                darkmux_gestalt::PlannedAction {
                    action: Action::Load {
                        model_key: "m".into(),
                        identifier: "darkmux:m".into(),
                        min_ctx: 68_000,
                    },
                    reason: Reason::InsufficientCtx,
                    precondition: darkmux_gestalt::Precondition::NoOwnedResidentForModelKey {
                        model_key: "m".into(),
                        identifier: "darkmux:m".into(),
                    },
                },
            ],
            ..Default::default()
        };
        let mut host = MockHost::new().resident("darkmux:m", "m", 32_000, Some(1_000));
        host.fail_next_load =
            Some(HostError::InsufficientResources { detail: "not enough RAM".into() });
        let mut committed = Vec::new();
        let outcome =
            execute_plan(&plan, &mut host, Deadline::from_secs(1), &mut committed, &Vec::new, &mut || {});

        assert!(
            matches!(outcome, PlanExecOutcome::HostFailed { .. }),
            "a live host error is still a host failure, not a refusal"
        );
        assert_eq!(
            committed,
            vec!["unloaded \"darkmux:m\"".to_string()],
            "the unload that DID commit is recorded so the caller can report it"
        );
        assert!(
            partial_execution_note(&committed).contains("darkmux:m"),
            "the operator-facing note names the darkmux-owned instance that changed"
        );
    }

    #[test]
    fn partial_execution_note_is_empty_when_nothing_committed_2674() {
        assert_eq!(partial_execution_note(&[]), "");
    }

    #[test]
    fn execute_plan_records_only_darkmux_namespaced_mutations_2674() {
        // Explicit aliases are the only non-namespaced identifiers a mutating action can carry, so they
        // red-prove both `committed.push` namespace guards (#1274).
        let plan = Plan {
            actions: vec![
                darkmux_gestalt::PlannedAction {
                    action: Action::Unload {
                        target: darkmux_gestalt::OwnedTarget::claim("my-alias", Some("my-alias"))
                            .expect("an explicit alias is this call's own load"),
                    },
                    reason: Reason::NoLongerDesired,
                    precondition: darkmux_gestalt::Precondition::ResidentPresent {
                        identifier: "my-alias".into(),
                        at_ctx: Some(8_000),
                    },
                },
                darkmux_gestalt::PlannedAction {
                    action: Action::Unload { target: owned("darkmux:orphan") },
                    reason: Reason::NoLongerDesired,
                    precondition: darkmux_gestalt::Precondition::ResidentPresent {
                        identifier: "darkmux:orphan".into(),
                        at_ctx: Some(8_000),
                    },
                },
                darkmux_gestalt::PlannedAction {
                    action: Action::Load {
                        model_key: "aliased".into(),
                        identifier: "another-alias".into(),
                        min_ctx: 8_000,
                    },
                    reason: Reason::NoResident,
                    precondition: darkmux_gestalt::Precondition::NoResidentForModelKey {
                        model_key: "aliased".into(),
                    },
                },
                darkmux_gestalt::PlannedAction {
                    action: Action::Load {
                        model_key: "fresh".into(),
                        identifier: "darkmux:fresh".into(),
                        min_ctx: 8_000,
                    },
                    reason: Reason::NoResident,
                    precondition: darkmux_gestalt::Precondition::NoResidentForModelKey {
                        model_key: "fresh".into(),
                    },
                },
            ],
            ..Default::default()
        };
        let mut host = MockHost::new()
            .resident("my-alias", "aliased", 8_000, Some(1_000))
            .resident("darkmux:orphan", "orphan", 8_000, Some(1_000));
        let mut committed = Vec::new();
        let outcome = execute_plan(&plan, &mut host, Deadline::from_secs(1), &mut committed, &Vec::new, &mut || {});

        assert!(matches!(outcome, PlanExecOutcome::Loaded), "every action succeeds");
        // Each unload is preceded by its re-read of the residents (#3511).
        assert_eq!(host.ops.len(), 6, "all four mutations dispatched: {:?}", host.ops);
        assert_eq!(
            committed,
            vec![
                "unloaded \"darkmux:orphan\"".to_string(),
                "loaded \"darkmux:fresh\" at 8000 context".to_string(),
            ],
            "only darkmux-NAMESPACED mutations are recorded — an explicit alias is darkmux's \
             own load but is not a `darkmux:*` instance, and the note claims only the \
             namespaced subset (#1274): {committed:?}"
        );
        let note = partial_execution_note(&committed);
        assert!(
            !note.contains("my-alias") && !note.contains("another-alias"),
            "no non-namespaced identifier may reach the operator-facing note: {note}"
        );
        assert!(
            note.contains("darkmux:orphan") && note.contains("darkmux:fresh"),
            "the namespaced ones do: {note}"
        );
        // Pins the note's darkmux-owned-only close and its read-only pointer (#44, #2674).
        assert!(
            note.contains("darkmux-owned residents only")
                && note.contains("user-loaded models were never touched"),
            "the note must close on the clause that scopes its claim to the darkmux \
             namespace — the stated reason an aliased placement's mutation is documented \
             rather than reported (#1274, #2674): {note}"
        );
        assert!(
            note.contains("`darkmux machine status`"),
            "and must point at the READ-ONLY verb rather than prescribing a repair \
             (operator sovereignty, #44): {note}"
        );
    }

    #[test]
    fn execute_plan_reports_the_first_refusal_in_action_order_2674() {
        // The first refusal in action order decides the retry; mutation pinned: `.rev()` before `find_map`.
        let plan = Plan {
            actions: vec![
                claimed_block("first", "darkmux:first"),
                darkmux_gestalt::PlannedAction {
                    action: Action::Unload { target: owned("darkmux:orphan") },
                    reason: Reason::NoLongerDesired,
                    precondition: darkmux_gestalt::Precondition::ResidentPresent {
                        identifier: "darkmux:orphan".into(),
                        at_ctx: Some(8_000),
                    },
                },
                darkmux_gestalt::PlannedAction {
                    action: Action::Block {
                        model_key: "second".into(),
                        resident_identifier: Some("darkmux:second".into()),
                    },
                    reason: Reason::ClaimedResidentInsufficientCtx {
                        identifier: "darkmux:second".into(),
                        resident_ctx: 32_000,
                        min_ctx: 68_000,
                        // The other `clearable`, so the wrong refusal changes the retry decision.
                        clearable: false,
                    },
                    precondition: darkmux_gestalt::Precondition::None,
                },
            ],
            ..Default::default()
        };
        let mut host = MockHost::new().resident("darkmux:orphan", "orphan", 8_000, Some(1_000));
        let mut committed = Vec::new();
        let outcome = execute_plan(&plan, &mut host, Deadline::from_secs(1), &mut committed, &Vec::new, &mut || {});

        match outcome {
            PlanExecOutcome::Blocked { model_key, reason } => {
                assert_eq!(model_key, "first", "the FIRST refusal in action order is reported");
                assert!(
                    matches!(
                        reason,
                        Reason::ClaimedResidentInsufficientCtx { clearable: true, .. }
                    ),
                    "with the first refusal's own reason — the field `ensure_wave_loaded` \
                     gates its bounded retry-hold on: {reason:?}"
                );
            }
            _ => panic!("the plan refuses"),
        }
        assert!(host.ops.is_empty(), "and nothing mutated: {:?}", host.ops);
    }

    #[test]
    fn execute_plan_reports_the_refusal_even_when_a_host_call_would_also_have_failed_2674() {
        let plan = Plan {
            actions: vec![
                darkmux_gestalt::PlannedAction {
                    action: Action::Unload { target: owned("darkmux:orphan") },
                    reason: Reason::NoLongerDesired,
                    precondition: darkmux_gestalt::Precondition::ResidentPresent {
                        identifier: "darkmux:orphan".into(),
                        at_ctx: Some(8_000),
                    },
                },
                claimed_block("m", "darkmux:m"),
            ],
            ..Default::default()
        };
        let mut host = MockHost::new()
            .resident("darkmux:orphan", "orphan", 8_000, Some(1_000))
            .resident("darkmux:m", "m", 32_000, Some(1_000));
        host.fail_next_unload = Some(HostError::CommandFailed { detail: "lms is wedged".into() });
        let mut committed = Vec::new();
        let outcome = execute_plan(&plan, &mut host, Deadline::from_secs(1), &mut committed, &Vec::new, &mut || {});

        assert!(
            matches!(outcome, PlanExecOutcome::Blocked { .. }),
            "the refusal wins over a host call that would also have failed"
        );
        assert!(
            host.ops.is_empty(),
            "the failing host call is never attempted — which is the point: {:?}",
            host.ops
        );
    }

    /// A host whose residency changes between calls and whose loads always fail, which `MockHost` cannot do.
    struct ScriptedHost {
        inner: MockHost,
        /// Residency installed before the Nth `list_resident`; past the end it stays, so the last repeats.
        scripted: Vec<Vec<ResidentFact>>,
        list_calls: usize,
        always_fail_load: Option<HostError>,
        fail_list_at: Option<(usize, HostError)>,
    }

    impl ScriptedHost {
        fn new(scripted: Vec<Vec<ResidentFact>>, always_fail_load: Option<HostError>) -> Self {
            Self { inner: MockHost::new(), scripted, list_calls: 0, always_fail_load, fail_list_at: None }
        }

        fn with_list_failure(mut self, call_index: usize, err: HostError) -> Self {
            self.fail_list_at = Some((call_index, err));
            self
        }
    }

    impl ModelHost for ScriptedHost {
        fn list_resident(&mut self) -> Result<Vec<ResidentFact>, HostError> {
            let current = self.list_calls;
            self.list_calls += 1;
            if let Some((idx, ref err)) = self.fail_list_at {
                if idx == current {
                    return Err(err.clone());
                }
            }
            if let Some(next) = self.scripted.get(current) {
                self.inner.residents = next.clone();
            }
            self.inner.list_resident()
        }

        fn list_catalog(&mut self) -> Result<Vec<darkmux_gestalt::CatalogFact>, HostError> {
            self.inner.list_catalog()
        }

        fn load(
            &mut self,
            model_key: &str,
            identifier: &str,
            min_ctx: u32,
            deadline: Deadline,
        ) -> Result<darkmux_gestalt::LoadReport, HostError> {
            if let Some(err) = self.always_fail_load.clone() {
                self.inner.ops.push(darkmux_gestalt::mock::HostOp::Load {
                    model_key: model_key.to_string(),
                    identifier: identifier.to_string(),
                    min_ctx,
                });
                return Err(err);
            }
            self.inner.load(model_key, identifier, min_ctx, deadline)
        }

        fn unload(
            &mut self,
            target: &darkmux_gestalt::OwnedTarget,
            deadline: Deadline,
        ) -> Result<(), HostError> {
            self.inner.unload(target, deadline)
        }
    }

    fn resident_fact(identifier: &str, model_key: &str, ctx: u64) -> ResidentFact {
        ResidentFact {
            identifier: identifier.to_string(),
            model_key: model_key.to_string(),
            ctx,
            est_bytes: Some(1_000),
            parallel: 0,
        }
    }

    /// Pins `committed` outside the retry loop and the note in the pinned-holder `HostFailed` bail.
    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_reports_an_earlier_attempts_commits_on_a_host_failure_2674() {
        let _env = LeaseTestEnv::new();

        // A non-empty pinned set routes the host failure to hold-and-retry.
        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:sibling".to_string()]).expect("sibling writes its lease");
        sibling_guard
            .mark_loaded(&["darkmux:sibling".to_string()])
            .expect("the sibling is genuinely mid-generation");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = ScriptedHost::new(
            vec![vec![
                resident_fact("darkmux:orphan", "orphan", 8_000),
                resident_fact("darkmux:m", "m", 32_000),
            ]],
            Some(HostError::InsufficientResources { detail: "not enough RAM".into() }),
        );
        let wave = vec![placement("m", 68_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None)
            .expect_err("every reload attempt fails");

        let msg = err.to_string();
        assert!(
            msg.contains("blocked by (a) concurrent live darkmux command"),
            "a pin explains the shortfall, so this is the hold-and-retry bail: {msg}"
        );
        assert!(
            msg.contains("already changed darkmux-owned residency"),
            "the pinned-holder bail carries the partial-execution note too — it is not the \
             uncovered call site it was (#2674): {msg}"
        );
        assert!(
            msg.contains("unloaded \"darkmux:orphan\"") && msg.contains("unloaded \"darkmux:m\""),
            "and names BOTH mutations attempt 1 committed, even though the attempt that \
             finally gave up committed nothing itself: {msg}"
        );

        drop(sibling_guard);
        drop(own_guard);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_reports_an_earlier_attempts_commits_when_a_later_attempt_fails_list_resident_3074() {
        let _env = LeaseTestEnv::new();

        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:sibling".to_string()]).expect("sibling writes its lease");
        sibling_guard
            .mark_loaded(&["darkmux:sibling".to_string()])
            .expect("the sibling is genuinely mid-generation");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = ScriptedHost::new(
            vec![vec![
                resident_fact("darkmux:orphan", "orphan", 8_000),
                resident_fact("darkmux:m", "m", 32_000),
            ]],
            Some(HostError::InsufficientResources { detail: "not enough RAM".into() }),
        )
        // Calls 0-2 are attempt 1's plan and its re-reads before its two
        // unloads (#3511); call 3 is attempt 2's plan.
        .with_list_failure(3, HostError::CommandFailed { detail: "lms ps crashed".into() });
        let wave = vec![placement("m", 68_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None)
            .expect_err("second attempt's list_resident fails");

        let msg = err.to_string();
        assert!(
            msg.contains("could not read LMStudio residents (`lms ps`)"),
            "reports the list_resident error: {msg}"
        );
        assert!(
            msg.contains("already changed darkmux-owned residency"),
            "still carries the partial execution note: {msg}"
        );
        assert!(
            msg.contains("unloaded \"darkmux:orphan\""),
            "names the unload attempt 1 committed: {msg}"
        );

        drop(sibling_guard);
        drop(own_guard);
    }

    /// Pins `committed` outside the retry loop and the note in the `Blocked` bail.
    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_reports_an_earlier_attempts_commits_when_a_later_attempt_blocks_2674() {
        let _env = LeaseTestEnv::new();

        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:m".to_string()]).expect("sibling writes its lease");
        sibling_guard
            .mark_loaded(&["darkmux:m".to_string()])
            .expect("the sibling is genuinely mid-generation, not merely acquiring");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = ScriptedHost::new(
            vec![
                // Attempt 1: the sibling's load has not landed, so the wave plans a fresh load after evicting the orphan.
                vec![resident_fact("darkmux:orphan", "orphan", 8_000)],
                // Attempt 1's re-read right before it unloads the orphan
                // (#3511): still as planned.
                vec![resident_fact("darkmux:orphan", "orphan", 8_000)],
                // Attempt 2 on: the sibling's load landed too small, a claimed resident, so the wave refuses.
                vec![resident_fact("darkmux:m", "m", 32_000)],
            ],
            Some(HostError::InsufficientResources { detail: "not enough RAM".into() }),
        );
        let wave = vec![placement("m", 68_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None)
            .expect_err("the claimed resident blocks this wave");

        let msg = err.to_string();
        assert!(
            msg.contains("cannot load \"m\" for this wave"),
            "this is the Blocked bail, not the HostFailed one: {msg}"
        );
        assert!(
            msg.contains("already claimed"),
            "the refusal reason is still what leads the error: {msg}"
        );
        assert!(
            msg.contains("already changed darkmux-owned residency")
                && msg.contains("unloaded \"darkmux:orphan\""),
            "and an EARLIER attempt's committed unload is still reported on a Blocked exit — \
             refuse-fast makes the refusing attempt commit nothing, which is exactly why the \
             accumulation cannot be scoped to one attempt (#2674): {msg}"
        );

        drop(sibling_guard);
        drop(own_guard);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_commits_nothing_when_a_pass_1_unload_precedes_a_block_2674() {
        let _env = LeaseTestEnv::new();

        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:m".to_string()]).expect("sibling writes its lease");
        sibling_guard
            .mark_loaded(&["darkmux:m".to_string()])
            .expect("the sibling is genuinely mid-generation, not merely acquiring");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:orphan", "orphan", 8_000, Some(1_000))
            .resident("darkmux:m", "m", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 68_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None)
            .expect_err("the claimed resident blocks this wave");

        assert!(
            host.ops.iter().all(|op| matches!(op, darkmux_gestalt::mock::HostOp::ListResident)),
            "a wave that refuses must commit NOTHING — not even the pass-1 unload of the \
             undesired orphan that `plan_acquire` folds in ahead of the Block (#2674): {:?}",
            host.ops
        );
        assert_eq!(
            host.residents.len(),
            2,
            "both residents survive untouched: {:?}",
            host.residents
        );
        assert!(
            !err.to_string().contains("already changed darkmux-owned residency"),
            "nothing committed, so the error carries no partial-execution note: {err:#}"
        );

        drop(sibling_guard);
        drop(own_guard);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_commits_nothing_when_an_earlier_reconcile_precedes_a_block_2674() {
        let _env = LeaseTestEnv::new();

        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:b".to_string()]).expect("sibling writes its lease");
        sibling_guard
            .mark_loaded(&["darkmux:b".to_string()])
            .expect("the sibling is genuinely mid-generation, not merely acquiring");

        let est = FixedEstimator(BTreeMap::from([
            ("a".to_string(), 1_000u64),
            ("b".to_string(), 1_000u64),
        ]));
        let mut host = MockHost::new()
            .resident("darkmux:a", "a", 32_000, Some(1_000))
            .resident("darkmux:b", "b", 32_000, Some(1_000))
            .cataloged("a", 1_000)
            .cataloged("b", 1_000);
        let wave = vec![placement("a", 68_000), placement("b", 68_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None)
            .expect_err("the claimed resident blocks this wave");

        assert!(
            host.ops.iter().all(|op| matches!(op, darkmux_gestalt::mock::HostOp::ListResident)),
            "the EARLIER placement's reconcile must not commit when a LATER placement in the \
             same wave refuses (#2674): {:?}",
            host.ops
        );
        assert!(
            host.residents.iter().any(|r| r.identifier == "darkmux:a" && r.ctx == 32_000),
            "\"darkmux:a\" is left exactly as it was, never unloaded-and-reloaded for a wave \
             that was always going to fail: {:?}",
            host.residents
        );
        assert!(err.to_string().contains("darkmux:b"), "the error names the claimed model: {err:#}");

        drop(sibling_guard);
        drop(own_guard);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_reports_what_a_failed_attempt_actually_changed_2674() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:m", "m", 32_000, Some(1_000))
            .resident("someones-own-model", "other", 8_000, Some(1_000))
            .cataloged("m", 1_000);
        // The reconcile's unload succeeds; its reload does not. No pin
        // explains the shortfall, so this fails on the first attempt.
        host.fail_next_load =
            Some(HostError::InsufficientResources { detail: "not enough RAM".into() });
        let wave = vec![placement("m", 68_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None)
            .expect_err("the reload fails");

        let msg = err.to_string();
        assert!(
            msg.contains("already changed darkmux-owned residency"),
            "a partially-executed attempt must say what it changed rather than leaving the \
             operator to meet the drift at the next `lms ps` (#2674): {msg}"
        );
        assert!(msg.contains("unloaded \"darkmux:m\""), "the note names the instance: {msg}");
        // A backstop only: a foreign resident is never a pass-1 target; the namespace test above red-proves the guards.
        assert!(
            !msg.contains("someones-own-model"),
            "the note names ONLY darkmux-owned instances — user state is never darkmux's to \
             claim, touched or otherwise (#1274): {msg}"
        );
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_retries_a_permanently_claimed_reconcile_before_failing_loud_2669() {
        let _env = LeaseTestEnv::new();

        // (#2672) Marked loaded, so the claim stays pinned whatever the token order.
        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:m".to_string()]).expect("sibling writes its lease");
        sibling_guard
            .mark_loaded(&["darkmux:m".to_string()])
            .expect("sibling confirms it is genuinely resident, not merely acquiring");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:m", "m", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 68_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None)
            .expect_err("a permanently claimed resident never becomes reconcilable");

        let list_attempts = host
            .ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::ListResident))
            .count();
        assert_eq!(
            list_attempts as u32, BLOCKED_BY_HOLDER_RETRY_ATTEMPTS,
            "the claimed-reconcile Block retries the same bounded budget as the analogous \
             HostFailed+pinned shortfall before giving up: {:?}",
            host.ops
        );
        assert!(
            host.ops.iter().all(|op| !matches!(op, darkmux_gestalt::mock::HostOp::Unload { .. })),
            "the claimed resident must never be unloaded across any attempt: {:?}",
            host.ops
        );
        assert!(err.to_string().contains("darkmux:m"), "{err:#}");

        drop(sibling_guard);
        drop(own_guard);
    }

    // #2672: two racing acquirers of one identifier must not both Block; one leads, the other retries and reuses.

    /// One `MockHost` both threads share, as two callers share one LM Studio server: the follower's reuse
    /// depends on seeing the leader's reconcile.
    #[derive(Clone)]
    struct SharedMockHost(Arc<Mutex<MockHost>>);

    impl ModelHost for SharedMockHost {
        fn list_resident(&mut self) -> std::result::Result<Vec<ResidentFact>, HostError> {
            self.0.lock().expect("shared mock host mutex poisoned").list_resident()
        }
        fn list_catalog(&mut self) -> std::result::Result<Vec<darkmux_gestalt::CatalogFact>, HostError> {
            self.0.lock().expect("shared mock host mutex poisoned").list_catalog()
        }
        fn load(
            &mut self,
            model_key: &str,
            identifier: &str,
            min_ctx: u32,
            deadline: Deadline,
        ) -> std::result::Result<darkmux_gestalt::LoadReport, HostError> {
            self.0
                .lock()
                .expect("shared mock host mutex poisoned")
                .load(model_key, identifier, min_ctx, deadline)
        }
        fn unload(
            &mut self,
            target: &darkmux_gestalt::OwnedTarget,
            deadline: Deadline,
        ) -> std::result::Result<(), HostError> {
            self.0.lock().expect("shared mock host mutex poisoned").unload(target, deadline)
        }
    }

    /// The reviewer's probe: both sides write their lease, meet at a barrier, and must both succeed every run (#2672).
    #[serial_test::serial]
    #[test]
    fn two_concurrent_same_process_acquirers_of_the_same_identifier_both_succeed_2672() {
        for run in 0..5 {
            let _env = LeaseTestEnv::new();
            let shared_host =
                SharedMockHost(Arc::new(Mutex::new(MockHost::new()
                    .resident("darkmux:m", "m", 32_000, Some(1_000))
                    .cataloged("m", 1_000))));
            let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
            let wave = vec![placement("m", 68_000)];

            // Acquired before spawning: either side may lead, so the assertion is symmetric.
            let guard_a = residency_lease::LeaseGuard::acquire();
            let guard_b = residency_lease::LeaseGuard::acquire();

            // Each side writes its lease first so the barrier makes both visible before either plans.
            let own_models = vec!["darkmux:m".to_string()];
            guard_a.write(&own_models).expect("A writes its lease");
            guard_b.write(&own_models).expect("B writes its lease");
            let barrier = Barrier::new(2);

            let result = std::thread::scope(|scope| {
                let host_a = shared_host.clone();
                let host_b = shared_host.clone();
                let wave_a = wave.clone();
                let wave_b = wave.clone();
                let est_ref = &est;
                let barrier_ref = &barrier;
                let guard_a_ref = &guard_a;
                let guard_b_ref = &guard_b;

                // Named threads so the env-read audit attributes these reads (#2643).
                let handle_a = spawn_scoped_named(scope, move || {
                    let mut host_a = host_a;
                    barrier_ref.wait();
                    ensure_wave_loaded(&wave_a, est_ref, &mut host_a, guard_a_ref, None)
                });
                let handle_b = spawn_scoped_named(scope, move || {
                    let mut host_b = host_b;
                    barrier_ref.wait();
                    ensure_wave_loaded(&wave_b, est_ref, &mut host_b, guard_b_ref, None)
                });

                (handle_a.join().expect("thread A joins"), handle_b.join().expect("thread B joins"))
            });

            drop(guard_a);
            drop(guard_b);

            let (a, b) = result;
            assert!(a.is_ok(), "run {run}: sibling A must succeed: {:?}", a.err());
            assert!(b.is_ok(), "run {run}: sibling B must succeed: {:?}", b.err());

            let residents = shared_host.0.lock().expect("shared mock host mutex poisoned").residents.clone();
            assert!(
                residents
                    .iter()
                    .any(|r| r.identifier == "darkmux:m" && r.ctx >= 68_000),
                "run {run}: darkmux:m must end up resident at a sufficient ctx: {residents:?}"
            );
        }
    }


    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_never_evicts_a_live_same_process_sibling_lease() {
        let _env = LeaseTestEnv::new();

        let sibling_guard = residency_lease::LeaseGuard::acquire();
        sibling_guard.write(&["darkmux:sibling".to_string()]).expect("sibling writes its lease");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:sibling", "sibling", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 8_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None).expect("the wanted model loads");

        let unloads: Vec<_> = host
            .ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::Unload { .. }))
            .collect();
        assert!(
            unloads.is_empty(),
            "a live SAME-PROCESS sibling's model must never be evicted by this process's own \
             reconcile: {:?}",
            host.ops
        );
        assert!(
            host.residents.iter().any(|r| r.identifier == "darkmux:sibling"),
            "the sibling's model must still be resident afterward: {:?}",
            host.residents
        );
        assert!(
            host.ops.iter().any(|op| matches!(
                op,
                darkmux_gestalt::mock::HostOp::Load { identifier, .. } if identifier == "darkmux:m"
            )),
            "the wave's own desired model still loads: {:?}",
            host.ops
        );

        drop(sibling_guard);
        drop(own_guard);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_evicts_a_same_process_orphan_once_its_holder_has_dropped() {
        let _env = LeaseTestEnv::new();

        {
            let withdrawn_guard = residency_lease::LeaseGuard::acquire();
            withdrawn_guard
                .write(&["darkmux:withdrawn".to_string()])
                .expect("the withdrawing guard writes its lease");
            // Guard drops here — its dispatch is over, its contribution
            // must be released (Drop-only release, #2651).
        }

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:withdrawn", "withdrawn", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 8_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None).expect("the wanted model loads");

        assert!(
            host.ops.iter().any(|op| matches!(
                op,
                darkmux_gestalt::mock::HostOp::Unload { identifier } if identifier == "darkmux:withdrawn"
            )),
            "a withdrawn (dropped) same-process holder's model must not stay pinned forever — \
             it must be evicted as an orphan: {:?}",
            host.ops
        );
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_after_a_same_process_sibling_panics_protects_the_survivor_and_frees_the_doomed(
    ) {
        let _env = LeaseTestEnv::new();

        let survivor_guard = residency_lease::LeaseGuard::acquire();
        survivor_guard.write(&["darkmux:survivor".to_string()]).expect("survivor writes its lease");

        let unwound = std::panic::catch_unwind(|| {
            let doomed_guard = residency_lease::LeaseGuard::acquire();
            doomed_guard.write(&["darkmux:doomed".to_string()]).expect("doomed writes its lease");
            panic!("simulated mid-dispatch panic (#2663 panic-path proof)");
        });
        assert!(unwound.is_err(), "precondition: the simulated panic must actually have unwound");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:survivor", "survivor", 32_000, Some(1_000))
            .resident("darkmux:doomed", "doomed", 32_000, Some(1_000))
            .cataloged("m", 1_000);
        let wave = vec![placement("m", 8_000)];

        let own_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &own_guard, None).expect("the wanted model loads");

        let unloaded: Vec<String> = host
            .ops
            .iter()
            .filter_map(|op| match op {
                darkmux_gestalt::mock::HostOp::Unload { identifier } => Some(identifier.clone()),
                _ => None,
            })
            .collect();
        assert!(
            !unloaded.contains(&"darkmux:survivor".to_string()),
            "the genuinely live survivor must never be evicted by this process's own reconcile: \
             {unloaded:?}"
        );
        assert!(
            unloaded.contains(&"darkmux:doomed".to_string()),
            "the panicked holder's model must be evicted once its Drop released it during unwind \
             — never wrongfully pinned forever: {unloaded:?}"
        );

        drop(survivor_guard);
        drop(own_guard);
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_writes_its_own_lease_for_the_wave() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new().cataloged("m", 1_000);
        let wave = vec![placement("m", 8_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None).expect("the model loads");

        // Read back as another pid: this test checks only the content written.
        let other_own_pid = std::process::id().wrapping_add(1);
        let leased = residency_lease::live_leased_models(other_own_pid);
        assert_eq!(
            leased,
            vec!["darkmux:m".to_string()],
            "this wave's own lease names exactly its (deduplicated) desired models"
        );
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_retries_past_a_transient_shortfall_when_a_holder_is_pinned() {
        let env = LeaseTestEnv::new();
        let mut holder = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawning a short-lived holder process");
        let holder_pid = holder.id();
        let residency_dir = env.home().join("residency");
        std::fs::create_dir_all(&residency_dir).unwrap();
        std::fs::write(
            residency_dir.join(format!("{holder_pid}.lease")),
            format!(r#"{{"pid":{holder_pid},"models":["darkmux:busy-elsewhere"]}}"#),
        )
        .expect("hand-writing a lease for the external holder pid");

        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new().cataloged("m", 1_000);
        host.fail_next_load = Some(HostError::InsufficientResources { detail: "no room right now".into() });
        let wave = vec![placement("m", 8_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None)
            .expect("a pinned-external shortfall retries past the scripted failure and succeeds");

        let load_attempts = host
            .ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::Load { .. }))
            .count();
        assert_eq!(load_attempts, 2, "one failed attempt, one successful retry: {:?}", host.ops);

        let _ = holder.kill();
        let _ = holder.wait();
    }

    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_fails_immediately_with_no_pinned_holder_to_blame() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let mut host = MockHost::new().cataloged("m", 1_000);
        host.fail_next_load = Some(HostError::InsufficientResources { detail: "too big alone".into() });
        let wave = vec![placement("m", 8_000)];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None)
            .expect_err("no pinned holder explains the shortfall — this can never be transient");
        assert!(
            err.to_string().contains("no concurrent darkmux"),
            "the error must name that no concurrent holder is pinned: {err:#}"
        );

        let load_attempts = host
            .ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::Load { .. }))
            .count();
        assert_eq!(load_attempts, 1, "no retry when nothing explains the shortfall as transient: {:?}", host.ops);
    }

    /// (#2672) Pins the `clearable: true` sub-pattern: a widened match would retry this same-plan collision.
    #[serial_test::serial]
    #[test]
    fn ensure_wave_loaded_never_retries_a_same_plan_collision_2672() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("shared".to_string(), 1_000u64)]));
        let mut host = MockHost::new()
            .resident("darkmux:shared", "shared", 4_096, Some(1_000))
            .cataloged("shared", 1_000);
        // Same model_key, different identifiers: dedup collapses only an exact pair, so both reach `plan_acquire`.
        let wave = vec![
            Placement {
                model_key: "shared".into(),
                identifier: "custom-first".into(),
                min_ctx: 8_000,
                seat: "probe-a".into(),
            },
            Placement {
                model_key: "shared".into(),
                identifier: "custom-alias".into(),
                min_ctx: 68_000,
                seat: "probe-b".into(),
            },
        ];

        let lease_guard = residency_lease::LeaseGuard::acquire();
        let err = ensure_wave_loaded(&wave, &est, &mut host, &lease_guard, None)
            .expect_err("a same-plan collision is never satisfiable by waiting");
        assert!(
            err.to_string().contains("never resolve by waiting"),
            "the error must name the real (non-clearable) reason: {err:#}"
        );

        let list_attempts = host
            .ops
            .iter()
            .filter(|op| matches!(op, darkmux_gestalt::mock::HostOp::ListResident))
            .count();
        assert_eq!(
            list_attempts, 1,
            "a same-plan (clearable: false) collision must fail on the very first attempt, \
             never retried: {:?}",
            host.ops
        );
    }

    #[serial_test::serial]
    #[test]
    fn run_bounded_respects_wave_partitioning_under_budget() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([
            ("small-a".to_string(), 10_000_000_000),
            ("small-b".to_string(), 10_000_000_000),
            ("big-c".to_string(), 10_000_000_000),
        ]));
        // Budget fits any two of the three (20GB) but not all three (30GB).
        let facts = Facts { budget: Budget { max_darkmux_bytes: Some(20_000_000_000) }, ..Default::default() };
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = vec![
            QueuedJob { index: 0, seat: SeatClaim::LocalModel(placement("small-a", 8_000)), job: ok_job(0, marker.clone()) },
            QueuedJob { index: 1, seat: SeatClaim::LocalModel(placement("small-b", 8_000)), job: ok_job(1, marker.clone()) },
            QueuedJob { index: 2, seat: SeatClaim::LocalModel(placement("big-c", 8_000)), job: ok_job(2, marker.clone()) },
        ];
        let results = run_bounded(jobs, &facts, &est, 4, &mock_host_factory).expect("planning never fails under Auto");
        assert_eq!(results.len(), 3, "every job ran (none refused — pool-less budget-only case never blocks)");
        assert_eq!(marker.load(Ordering::SeqCst), 3, "every job's body actually executed");
        let mut indices: Vec<usize> = results.iter().map(|(i, _)| *i).collect();
        indices.sort_unstable();
        assert_eq!(indices, vec![0, 1, 2], "every original index is accounted for exactly once");
        for (_, r) in &results {
            assert!(r.is_ok(), "no job should fail in this fixture");
        }
    }

    #[serial_test::serial]
    #[test]
    fn on_queued_names_every_local_job_before_its_wave_loads() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([
            ("small-a".to_string(), 10_000_000_000),
            ("small-b".to_string(), 10_000_000_000),
            ("big-c".to_string(), 10_000_000_000),
            ("too-big".to_string(), 50_000_000_000),
        ]));
        // Two of the three fit at once (20 GB), so they run in two waves.
        let facts = Facts { budget: Budget { max_darkmux_bytes: Some(20_000_000_000) }, ..Default::default() };
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = vec![
            QueuedJob { index: 0, seat: SeatClaim::LocalModel(placement("small-a", 8_000)), job: ok_job(0, marker.clone()) },
            QueuedJob { index: 1, seat: SeatClaim::LocalModel(placement("small-b", 8_000)), job: ok_job(1, marker.clone()) },
            QueuedJob { index: 2, seat: SeatClaim::LocalModel(placement("big-c", 8_000)), job: ok_job(2, marker.clone()) },
            QueuedJob { index: 3, seat: SeatClaim::LocalModel(placement("too-big", 8_000)), job: ok_job(3, marker.clone()) },
            // A second job on `small-a`'s one slot, queued behind index 0
            // within its wave too: still told only once.
            QueuedJob { index: 4, seat: SeatClaim::LocalModel(placement("small-a", 8_000)), job: ok_job(4, marker.clone()) },
        ];
        let told = Mutex::new(Vec::new());
        let ran_before_told = AtomicU32::new(0);
        let on_queued = |i: usize| {
            ran_before_told.fetch_max(marker.load(Ordering::SeqCst), Ordering::SeqCst);
            told.lock().unwrap().push(i);
        };
        let results = super::run_bounded(jobs, &facts, &est, 4, &mock_host_factory, Some(&crate::lms_room::ServerRoom::without_machine()), JobHooks { on_queued: &on_queued, ..JobHooks::NONE }).expect("planned");
        assert_eq!(results.len(), 5);
        let mut told = told.into_inner().unwrap();
        told.sort_unstable();
        assert_eq!(told, vec![0, 1, 2, 4], "every local job that runs waits for its wave, told once; the refused one is not");
        assert_eq!(ran_before_told.load(Ordering::SeqCst), 0, "told before any local job ran");
    }

    #[serial_test::serial]
    #[test]
    fn run_bounded_never_runs_a_refused_placement() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([
            ("fits".to_string(), 5_000_000_000),
            ("too-big".to_string(), 50_000_000_000),
        ]));
        let facts = Facts { budget: Budget { max_darkmux_bytes: Some(10_000_000_000) }, ..Default::default() };
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = vec![
            QueuedJob { index: 0, seat: SeatClaim::LocalModel(placement("fits", 8_000)), job: ok_job(0, marker.clone()) },
            QueuedJob { index: 1, seat: SeatClaim::LocalModel(placement("too-big", 8_000)), job: ok_job(1, marker.clone()) },
        ];
        let results = run_bounded(jobs, &facts, &est, 4, &mock_host_factory).expect("planning never fails under Auto");
        assert_eq!(results.len(), 2);
        assert_eq!(marker.load(Ordering::SeqCst), 1, "only the fitting job's body ran");
        let refused = results.iter().find(|(i, _)| *i == 1).expect("index 1 present");
        assert!(refused.1.is_err(), "the too-big placement is refused, never run");
        let fitting = results.iter().find(|(i, _)| *i == 0).expect("index 0 present");
        assert!(fitting.1.is_ok(), "the other job still completes");
    }

    #[serial_test::serial]
    #[test]
    fn run_bounded_runs_both_jobs_sharing_one_resident_placement() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator::default();
        let facts = Facts {
            residents: vec![ResidentFact {
                identifier: "darkmux:shared".to_string(),
                model_key: "shared".to_string(),
                ctx: 32_000,
                est_bytes: Some(1_000),
                parallel: 0,
            }],
            ..Default::default()
        };
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = vec![
            QueuedJob { index: 0, seat: SeatClaim::LocalModel(placement("shared", 8_000)), job: ok_job(0, marker.clone()) },
            QueuedJob { index: 1, seat: SeatClaim::LocalModel(placement("shared", 8_000)), job: ok_job(1, marker.clone()) },
        ];
        let results = run_bounded(jobs, &facts, &est, 4, &mock_host_factory).expect("planning never fails under Auto");
        assert_eq!(results.len(), 2);
        assert_eq!(marker.load(Ordering::SeqCst), 2, "both jobs ran despite sharing one resident placement");
    }

    /// (#2772) Four jobs on one `parallel: 1` resident never overlap; one job could not show contention.
    #[serial_test::serial]
    #[test]
    fn local_dispatch_respects_declared_parallel_of_one() {
        let _env = LeaseTestEnv::new();
        // No override: this tests the default from the resident's declared `parallel`.
        unsafe { std::env::remove_var("DARKMUX_LOCAL_DISPATCH_CONCURRENCY") };
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let facts = Facts {
            residents: vec![ResidentFact {
                identifier: "darkmux:m".to_string(),
                model_key: "m".to_string(),
                ctx: 32_000,
                est_bytes: Some(1_000),
                parallel: 1,
            }],
            ..Default::default()
        };
        fn host_factory_parallel_one() -> Box<dyn ModelHost> {
            let mut host = MockHost::new().resident("darkmux:m", "m", 32_000, Some(1_000)).cataloged("m", 1_000);
            host.residents[0].parallel = 1;
            Box::new(host)
        }
        let marker = Arc::new(AtomicU32::new(0));
        let tracker = Arc::new(Concurrency::default());
        let jobs = (0..4)
            .map(|i| QueuedJob {
                index: i,
                seat: SeatClaim::LocalModel(placement("m", 8_000)),
                job: {
                    let marker = marker.clone();
                    let tracker = tracker.clone();
                    Box::new(move || {
                        let _guard = tracker.enter();
                        // Gives the tracker an overlap window; never asserted on.
                        std::thread::sleep(Duration::from_millis(30));
                        marker.fetch_add(1, Ordering::SeqCst);
                        Ok((i, vec![]))
                    })
                },
            })
            .collect();
        let results = run_bounded(jobs, &facts, &est, 4, &host_factory_parallel_one)
            .expect("planning never fails under Auto");
        assert_eq!(results.len(), 4);
        assert_eq!(marker.load(Ordering::SeqCst), 4, "every job still completes — starved, not lost");
        assert_eq!(
            tracker.max_observed(),
            1,
            "PARALLEL: 1 must never let more than 1 of these four jobs be in flight at once — \
             an unbounded local track (today's #2772 bug) would let all 4 overlap"
        );
    }

    /// (#2772) Asserts both `<= 4` and `> 1`: a hardcoded cap of 1 also satisfies the upper bound.
    #[serial_test::serial]
    #[test]
    fn local_dispatch_honors_a_higher_declared_parallel() {
        let _env = LeaseTestEnv::new();
        unsafe { std::env::remove_var("DARKMUX_LOCAL_DISPATCH_CONCURRENCY") };
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let facts = Facts {
            residents: vec![ResidentFact {
                identifier: "darkmux:m".to_string(),
                model_key: "m".to_string(),
                ctx: 32_000,
                est_bytes: Some(1_000),
                parallel: 4,
            }],
            ..Default::default()
        };
        fn host_factory_parallel_four() -> Box<dyn ModelHost> {
            let mut host = MockHost::new().resident("darkmux:m", "m", 32_000, Some(1_000)).cataloged("m", 1_000);
            host.residents[0].parallel = 4;
            Box::new(host)
        }
        let marker = Arc::new(AtomicU32::new(0));
        let tracker = Arc::new(Concurrency::default());
        // One batch of 4 spawns back-to-back; the sleep keeps them alive for the tracker, with no barrier to deadlock.
        let jobs = (0..4)
            .map(|i| QueuedJob {
                index: i,
                seat: SeatClaim::LocalModel(placement("m", 8_000)),
                job: {
                    let marker = marker.clone();
                    let tracker = tracker.clone();
                    Box::new(move || {
                        let _guard = tracker.enter();
                        std::thread::sleep(Duration::from_millis(30));
                        marker.fetch_add(1, Ordering::SeqCst);
                        Ok((i, vec![]))
                    })
                },
            })
            .collect();
        let results = run_bounded(jobs, &facts, &est, 4, &host_factory_parallel_four)
            .expect("planning never fails under Auto");
        assert_eq!(results.len(), 4);
        assert_eq!(marker.load(Ordering::SeqCst), 4);
        let observed = tracker.max_observed();
        assert!(observed <= 4, "parallel: 4 must never admit more than 4 at once — observed {observed}");
        assert!(
            observed > 1,
            "parallel: 4 must let more than 1 job be in flight at once — a cap hardcoded to 1 \
             regardless of the declared value would also pass \"<= 4\" while never exceeding 1; \
             observed {observed}"
        );
    }

    #[serial_test::serial]
    #[test]
    fn local_dispatch_across_different_identifiers_does_not_serialize() {
        let _env = LeaseTestEnv::new();
        unsafe { std::env::remove_var("DARKMUX_LOCAL_DISPATCH_CONCURRENCY") };
        let est = FixedEstimator(BTreeMap::from([("a".to_string(), 1_000u64), ("b".to_string(), 1_000u64)]));
        let facts = Facts {
            residents: vec![
                ResidentFact {
                    identifier: "darkmux:a".to_string(),
                    model_key: "a".to_string(),
                    ctx: 32_000,
                    est_bytes: Some(1_000),
                    parallel: 1,
                },
                ResidentFact {
                    identifier: "darkmux:b".to_string(),
                    model_key: "b".to_string(),
                    ctx: 32_000,
                    est_bytes: Some(1_000),
                    parallel: 1,
                },
            ],
            ..Default::default()
        };
        fn host_factory_two_residents() -> Box<dyn ModelHost> {
            let mut host = MockHost::new()
                .resident("darkmux:a", "a", 32_000, Some(1_000))
                .resident("darkmux:b", "b", 32_000, Some(1_000))
                .cataloged("a", 1_000)
                .cataloged("b", 1_000);
            host.residents[0].parallel = 1;
            host.residents[1].parallel = 1;
            Box::new(host)
        }
        let marker = Arc::new(AtomicU32::new(0));
        // The global tracker proves cross-identifier overlap; the per-identifier ones stay at their cap of 1.
        let global = Arc::new(Concurrency::default());
        let tracker_a = Arc::new(Concurrency::default());
        let tracker_b = Arc::new(Concurrency::default());
        let jobs = vec![
            QueuedJob {
                index: 0,
                seat: SeatClaim::LocalModel(placement("a", 8_000)),
                job: {
                    let marker = marker.clone();
                    let global = global.clone();
                    let tracker_a = tracker_a.clone();
                    Box::new(move || {
                        let _g = global.enter();
                        let _a = tracker_a.enter();
                        std::thread::sleep(Duration::from_millis(30));
                        marker.fetch_add(1, Ordering::SeqCst);
                        Ok((0usize, vec![]))
                    })
                },
            },
            QueuedJob {
                index: 1,
                seat: SeatClaim::LocalModel(placement("b", 8_000)),
                job: {
                    let marker = marker.clone();
                    let global = global.clone();
                    let tracker_b = tracker_b.clone();
                    Box::new(move || {
                        let _g = global.enter();
                        let _b = tracker_b.enter();
                        std::thread::sleep(Duration::from_millis(30));
                        marker.fetch_add(1, Ordering::SeqCst);
                        Ok((1usize, vec![]))
                    })
                },
            },
        ];
        let results = run_bounded(jobs, &facts, &est, 4, &host_factory_two_residents)
            .expect("planning never fails under Auto");
        assert_eq!(results.len(), 2);
        assert_eq!(marker.load(Ordering::SeqCst), 2);
        assert!(
            global.max_observed() > 1,
            "two DIFFERENT resident instances (each parallel: 1) must genuinely overlap — a \
             wrong single-global-cap implementation would hold this at 1; observed {}",
            global.max_observed()
        );
        assert!(
            tracker_a.max_observed() <= 1 && tracker_b.max_observed() <= 1,
            "each identifier's OWN cap (parallel: 1) must still hold even while the two \
             identifiers overlap with each other — a={}, b={}",
            tracker_a.max_observed(),
            tracker_b.max_observed()
        );
    }

    struct RecHost {
        inner: MockHost,
        unloads: Arc<Mutex<Vec<String>>>,
    }
    impl ModelHost for RecHost {
        fn list_resident(&mut self) -> Result<Vec<darkmux_gestalt::ResidentFact>, darkmux_gestalt::HostError> {
            self.inner.list_resident()
        }
        fn list_catalog(&mut self) -> Result<Vec<darkmux_gestalt::CatalogFact>, darkmux_gestalt::HostError> {
            self.inner.list_catalog()
        }
        fn load(
            &mut self,
            model_key: &str,
            identifier: &str,
            min_ctx: u32,
            deadline: Deadline,
        ) -> Result<darkmux_gestalt::LoadReport, darkmux_gestalt::HostError> {
            self.inner.load(model_key, identifier, min_ctx, deadline)
        }
        fn unload(
            &mut self,
            target: &darkmux_gestalt::OwnedTarget,
            deadline: Deadline,
        ) -> Result<(), darkmux_gestalt::HostError> {
            self.unloads.lock().unwrap().push(target.identifier().to_string());
            self.inner.unload(target, deadline)
        }
    }
    /// Why: #4039.
    #[serial_test::serial]
    #[test]
    fn a_wave_whose_every_step_was_stopped_changes_nothing_on_the_host() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let unloads = Arc::new(Mutex::new(Vec::new()));
        let factory = {
            let unloads = unloads.clone();
            move || -> Box<dyn ModelHost> {
                Box::new(RecHost { inner: MockHost::new().resident("darkmux:orphan", "orphan", 32_000, Some(1_000)), unloads: unloads.clone() })
            }
        };
        let ran = Arc::new(AtomicU32::new(0));
        let jobs = vec![QueuedJob { index: 0, seat: SeatClaim::LocalModel(placement("m", 8_000)), job: ok_job(0, ran.clone()) }];
        let hooks = JobHooks { stopped: &|_| Some("a stop"), ..JobHooks::NONE };
        let results = super::run_bounded(jobs, &Facts::default(), &est, 4, &factory, Some(&crate::lms_room::ServerRoom::without_machine()), hooks).unwrap();
        assert_eq!(results[0].1.as_ref().unwrap_err().to_string(), "interrupted by `a stop`: the step's model was not loaded");
        assert_eq!((unloads.lock().unwrap().clone(), ran.load(Ordering::SeqCst)), (Vec::<String>::new(), 0));
    }

    #[serial_test::serial]
    #[test]
    fn run_bounded_threads_the_utility_binding_to_the_reconcile() {
        let _env = LeaseTestEnv::new();
        unsafe { std::env::remove_var("DARKMUX_LOCAL_DISPATCH_CONCURRENCY") };
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 1_000u64)]));
        let facts = Facts { utility_binding: Some("darkmux:util-4b".to_string()), ..Default::default() };
        let unloads = Arc::new(Mutex::new(Vec::new()));
        let factory = {
            let unloads = unloads.clone();
            move || -> Box<dyn ModelHost> {
                Box::new(RecHost {
                    inner: MockHost::new()
                        .resident("darkmux:util-4b", "util-4b", 32_000, Some(1_000))
                        .resident("darkmux:orphan", "orphan", 32_000, Some(1_000))
                        .cataloged("m", 1_000),
                    unloads: unloads.clone(),
                })
            }
        };
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = vec![QueuedJob {
            index: 0,
            seat: SeatClaim::LocalModel(placement("m", 8_000)),
            job: ok_job(0, marker.clone()),
        }];
        let results = run_bounded(jobs, &facts, &est, 4, &factory).expect("planning never fails under Auto");
        assert!(results[0].1.is_ok(), "the wave must run");
        assert_eq!(
            *unloads.lock().unwrap(),
            vec!["darkmux:orphan".to_string()],
            "the orphan goes; the utility binding is never unloaded"
        );
    }

    #[test]
    fn run_bounded_runs_unmanaged_endpoint_jobs_independent_of_local() {
        let est = FixedEstimator::default();
        let facts = Facts::default();
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = (0..5)
            .map(|i| QueuedJob { index: i, seat: SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None)), job: ok_job(i, marker.clone()) })
            .collect();
        let results = run_bounded(jobs, &facts, &est, 4, &mock_host_factory).expect("planning never fails under Auto");
        assert_eq!(results.len(), 5);
        assert_eq!(marker.load(Ordering::SeqCst), 5);
        let mut indices: Vec<usize> = results.iter().map(|(i, _)| *i).collect();
        indices.sort_unstable();
        assert_eq!(indices, vec![0, 1, 2, 3, 4]);
    }

    /// (#2394) Timed because the bug was a timing one: four 200ms jobs finish in ~200ms, not ~800ms.
    #[test]
    fn dispatch_free_jobs_are_bounded_by_their_own_cap_not_the_endpoint_one() {
        let est = FixedEstimator::default();
        let facts = Facts::default();
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = (0..4)
            .map(|i| QueuedJob {
                index: i,
                seat: SeatClaim::NoModel,
                job: {
                    let marker = marker.clone();
                    Box::new(move || {
                        std::thread::sleep(Duration::from_millis(200));
                        marker.fetch_add(1, Ordering::SeqCst);
                        Ok((i, vec![]))
                    })
                },
            })
            .collect();
        let t0 = std::time::Instant::now();
        // dispatch_free_cap = 4.
        let results = run_bounded(jobs, &facts, &est, 4, &mock_host_factory).expect("planning never fails under Auto");
        let elapsed = t0.elapsed();
        assert_eq!(results.len(), 4);
        assert_eq!(marker.load(Ordering::SeqCst), 4);
        assert!(
            elapsed < Duration::from_millis(600),
            "four dispatch-free jobs at 200ms each must overlap under their OWN cap, never \
             serialize behind a serial endpoint: got {elapsed:?}"
        );
    }

    #[test]
    fn the_dispatch_free_cap_actually_bounds() {
        let est = FixedEstimator::default();
        let facts = Facts::default();
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = (0..4)
            .map(|i| QueuedJob {
                index: i,
                seat: SeatClaim::NoModel,
                job: {
                    let marker = marker.clone();
                    Box::new(move || {
                        std::thread::sleep(Duration::from_millis(120));
                        marker.fetch_add(1, Ordering::SeqCst);
                        Ok((i, vec![]))
                    })
                },
            })
            .collect();
        let t0 = std::time::Instant::now();
        let results = run_bounded(jobs, &facts, &est, 1, &mock_host_factory).expect("planning never fails under Auto");
        let elapsed = t0.elapsed();
        assert_eq!(results.len(), 4);
        assert!(
            elapsed >= Duration::from_millis(400),
            "dispatch_free_cap=1 must serialize all four (~480ms) — a track that ignored its \
             cap would finish in ~120ms; got {elapsed:?}"
        );
        assert_eq!(marker.load(Ordering::SeqCst), 4);
    }

    /// Records the high-water mark of siblings in flight, so a test reads concurrency, not wall-clock time.
    fn tracked_job(
        i: usize,
        in_flight: &Arc<AtomicUsize>,
        high_water: &Arc<AtomicUsize>,
        hold: Duration,
    ) -> DispatchJob<usize> {
        let (in_flight, high_water) = (in_flight.clone(), high_water.clone());
        Box::new(move || {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            high_water.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(hold);
            in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok((i, vec![]))
        })
    }

    fn endpoint_jobs(
        key: &str,
        concurrent_calls: Option<u32>,
        range: std::ops::Range<usize>,
        in_flight: &Arc<AtomicUsize>,
        high_water: &Arc<AtomicUsize>,
    ) -> Vec<QueuedJob<usize>> {
        range
            .map(|i| QueuedJob {
                index: i,
                seat: SeatClaim::UnmanagedEndpoint(EndpointSlot::new(key, concurrent_calls)),
                job: tracked_job(i, in_flight, high_water, Duration::from_millis(60)),
            })
            .collect()
    }

    #[test]
    fn on_queued_names_each_job_past_its_slot_before_the_track_runs() {
        let (in_flight, high_water) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut jobs = endpoint_jobs("two-at-once", Some(2), 0..5, &in_flight, &high_water);
        // Its own counters: this track may run before the other is told.
        let (other_in_flight, other_high_water) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        jobs.extend(endpoint_jobs("unbounded", Some(0), 10..13, &other_in_flight, &other_high_water));
        let told = Mutex::new(Vec::new());
        let ran_before_told = AtomicUsize::new(0);
        let on_queued = |i: usize| {
            ran_before_told.fetch_max(high_water.load(Ordering::SeqCst), Ordering::SeqCst);
            told.lock().unwrap().push(i);
        };
        let results = super::run_bounded(jobs, &Facts::default(), &FixedEstimator::default(), 1, &mock_host_factory, None, JobHooks { on_queued: &on_queued, ..JobHooks::NONE }).expect("planned");
        assert_eq!(results.len(), 8);
        let mut told = told.into_inner().unwrap();
        told.sort_unstable();
        assert_eq!(told, vec![2, 3, 4], "only the jobs past the two-call slot wait");
        assert_eq!(ran_before_told.load(Ordering::SeqCst), 0, "told before any job on the track ran");
    }

    #[test]
    fn an_unmanaged_endpoint_without_concurrent_calls_runs_its_calls_one_at_a_time() {
        let (in_flight, high_water) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let jobs = endpoint_jobs("azure", None, 0..4, &in_flight, &high_water);
        let results = run_bounded(jobs, &Facts::default(), &FixedEstimator::default(), 8, &mock_host_factory).unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(high_water.load(Ordering::SeqCst), 1, "no declared concurrency: serial");
    }

    #[test]
    fn concurrent_calls_n_runs_at_most_n_at_once() {
        let (in_flight, high_water) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let jobs = endpoint_jobs("azure", Some(2), 0..6, &in_flight, &high_water);
        let results = run_bounded(jobs, &Facts::default(), &FixedEstimator::default(), 8, &mock_host_factory).unwrap();
        assert_eq!(results.len(), 6);
        assert_eq!(high_water.load(Ordering::SeqCst), 2, "two at once, never three");
    }

    #[test]
    fn concurrent_calls_zero_is_unbounded() {
        let (in_flight, high_water) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let jobs = endpoint_jobs("azure", Some(0), 0..4, &in_flight, &high_water);
        run_bounded(jobs, &Facts::default(), &FixedEstimator::default(), 8, &mock_host_factory).unwrap();
        assert_eq!(high_water.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn different_endpoints_do_not_wait_on_each_other() {
        let (in_flight, high_water) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut jobs = endpoint_jobs("azure", None, 0..2, &in_flight, &high_water);
        jobs.extend(endpoint_jobs("openai", None, 2..4, &in_flight, &high_water));
        run_bounded(jobs, &Facts::default(), &FixedEstimator::default(), 8, &mock_host_factory).unwrap();
        assert_eq!(high_water.load(Ordering::SeqCst), 2, "one call per endpoint at once: neither serial endpoint holds the other");
    }

    #[test]
    fn an_unresolved_local_seat_runs_one_at_a_time() {
        let est = FixedEstimator::default();
        let facts = Facts::default();
        let marker = Arc::new(AtomicU32::new(0));
        let jobs = (0..3)
            .map(|i| QueuedJob {
                index: i,
                seat: SeatClaim::LocalModelUnresolved { reason: "no active profile".to_string() },
                job: {
                    let marker = marker.clone();
                    Box::new(move || {
                        std::thread::sleep(Duration::from_millis(120));
                        marker.fetch_add(1, Ordering::SeqCst);
                        Ok((i, vec![]))
                    })
                },
            })
            .collect();
        let t0 = std::time::Instant::now();
        // One at a time serializes them; dispatch_free_cap=8 would not — so a
        // finish under ~240ms would prove they took the wrong track.
        let results = run_bounded(jobs, &facts, &est, 8, &mock_host_factory).expect("planning never fails under Auto");
        let elapsed = t0.elapsed();
        assert_eq!(results.len(), 3);
        assert_eq!(marker.load(Ordering::SeqCst), 3);
        assert!(
            elapsed >= Duration::from_millis(300),
            "an unresolved LOCAL seat must run one at a time (~360ms), never fall through to \
             the dispatch-free track: got {elapsed:?}"
        );
    }

    #[test]
    fn run_bounded_says_a_serial_endpoint_runs_one_at_a_time_once() {
        let (in_flight, high_water) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let run = |key: &str, calls: Option<u32>| {
            let jobs = endpoint_jobs(key, calls, 0..2, &in_flight, &high_water);
            run_bounded(jobs, &Facts::default(), &FixedEstimator::default(), 8, &mock_host_factory).unwrap();
        };
        SAID.with(|said| said.borrow_mut().clear());
        run("serial-note-azure", None);
        run("serial-note-azure", None);
        run("serial-note-declared", Some(2));
        let said = SAID.with(|said| said.borrow().clone());
        assert_eq!(
            said,
            vec![
                "darkmux: endpoint serial-note-azure has no limits.concurrent_calls; its calls run one at a time. \
                 Set it to run them in parallel."
                    .to_string()
            ]
        );
    }

    #[test]
    fn the_serial_note_is_said_once_per_endpoint_and_only_when_it_costs_something() {
        let noted = Mutex::new(HashSet::new());
        let said = std::cell::RefCell::new(Vec::<String>::new());
        let mut say = |line: &str| said.borrow_mut().push(line.to_string());
        let azure = EndpointSlot::new("azure", None);
        note_serial_endpoint_in(&azure, 1, &noted, &mut say);
        note_serial_endpoint_in(&EndpointSlot::new("azure", Some(2)), 5, &noted, &mut say);
        note_serial_endpoint_in(&EndpointSlot::unresolved(), 5, &noted, &mut say);
        note_serial_endpoint_in(&EndpointSlot::unresolved_local(), 5, &noted, &mut say);
        assert!(said.borrow().is_empty(), "nothing to say yet: {:?}", said.borrow());
        note_serial_endpoint_in(&azure, 2, &noted, &mut say);
        note_serial_endpoint_in(&azure, 9, &noted, &mut say);
        note_serial_endpoint_in(&EndpointSlot::new("openai", None), 3, &noted, &mut say);
        assert_eq!(
            *said.borrow(),
            vec![
                "darkmux: endpoint azure has no limits.concurrent_calls; its calls run one at a time. \
                 Set it to run them in parallel."
                    .to_string(),
                "darkmux: endpoint openai has no limits.concurrent_calls; its calls run one at a time. \
                 Set it to run them in parallel."
                    .to_string(),
            ]
        );
    }

    #[test]
    fn run_bounded_reconciles_a_panicking_endpoint_job_to_a_terminal_error() {
        let est = FixedEstimator::default();
        let facts = Facts::default();
        let jobs: Vec<QueuedJob<()>> = vec![
            QueuedJob { index: 0, seat: SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None)), job: Box::new(|| panic!("boom in a remote job")) },
            QueuedJob { index: 1, seat: SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None)), job: Box::new(|| Ok(((), vec![]))) },
        ];
        let results = run_bounded(jobs, &facts, &est, 4, &mock_host_factory).expect("planning never fails under Auto");
        assert_eq!(results.len(), 2, "both indices accounted for — the panicked one is not dropped");
        let panicked = results.iter().find(|(i, _)| *i == 0).expect("index 0 present despite the panic");
        assert!(panicked.1.is_err(), "the panicked job's index comes back as a terminal Err");
        let survivor = results.iter().find(|(i, _)| *i == 1).expect("index 1 present");
        assert!(survivor.1.is_ok(), "a sibling job in the same batch still completes");
    }

    #[serial_test::serial]
    #[test]
    fn run_bounded_reconciles_a_panicking_local_job_to_a_terminal_error() {
        let _env = LeaseTestEnv::new();
        let est = FixedEstimator::default();
        let facts = Facts::default();
        let marker = Arc::new(AtomicU32::new(0));
        let jobs: Vec<QueuedJob<usize>> = vec![
            QueuedJob {
                index: 0,
                seat: SeatClaim::LocalModel(placement("m", 8_000)),
                job: Box::new(|| panic!("boom in a local wave job")),
            },
            QueuedJob { index: 1, seat: SeatClaim::LocalModel(placement("m2", 8_000)), job: ok_job(1, marker.clone()) },
        ];
        let results = run_bounded(jobs, &facts, &est, 4, &mock_host_factory).expect("planning never fails under Auto");
        assert_eq!(results.len(), 2, "both local indices accounted for — the panicked one is not dropped");
        let panicked = results.iter().find(|(i, _)| *i == 0).expect("index 0 present despite the panic");
        assert!(panicked.1.is_err(), "the panicked local job's index comes back as a terminal Err");
    }

    #[test]
    fn run_bounded_propagates_a_jobs_own_error() {
        let est = FixedEstimator::default();
        let facts = Facts::default();
        let jobs = vec![QueuedJob::<()> {
            index: 0,
            seat: SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::new("test-endpoint", None)),
            job: Box::new(|| Err(anyhow!("boom"))),
        }];
        let results = run_bounded(jobs, &facts, &est, 4, &mock_host_factory).expect("planning never fails under Auto");
        assert_eq!(results.len(), 1);
        let (idx, outcome) = &results[0];
        assert_eq!(*idx, 0);
        assert!(outcome.as_ref().is_err_and(|e| e.to_string().contains("boom")));
    }
}
