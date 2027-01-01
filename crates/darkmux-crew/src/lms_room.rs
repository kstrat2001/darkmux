//! An LM Studio load is planned in the machine's one memory budget: priced, room made by stopping idle servers,
//! and refused with a stable code when it cannot fit. Why: #3508, #3514.

use crate::engine_dispatch::{darkmux_residents, evict, refuse, short_of_memory, EngineRefusal, Machine, Resident, ThisMachine};
use darkmux_gestalt::{
    decide_residency, is_darkmux_owned, plan_room, Action, CatalogFact, ResidencyDecision, Facts, FootprintEstimator, ModelHost, Placement, Plan, PlanRoom,
    PoolFact, PoolId, Pools, ResidentFact,
};
use darkmux_profiles::engine::server::{self, Dirs};
use darkmux_profiles::engine::{LmStudioServer, ServerNotReady};
use darkmux_profiles::model_ledger::{LoadFigures, LoadPricer};
use darkmux_types::client_code::ClientCode;
use darkmux_types::residency_lease::LeaseGuard;
use darkmux_types::residency_reservation::Reserved;

pub(crate) struct ServerRoom<'a> {
    pub(crate) dirs: Dirs,
    pub(crate) bounds: server::Bounds,
    pub(crate) machine: &'a (dyn Machine + Sync),
    /// (#3509) Keeps a load's reservation until its memory pages in.
    pub(crate) settle: fn(Reserved, Option<u64>),
    pub(crate) workers: fn() -> Option<u64>,
    /// Asked only before a load or a reload: #3731.
    pub(crate) lmstudio: fn() -> LmStudioServer,
}

/// This machine, as the LM Studio path reads it: its utility binding is the
/// default registry's.
static THIS_MACHINE: ThisMachine<'static> = ThisMachine { profiles_file: None };

impl ServerRoom<'static> {
    pub(crate) fn this_machine() -> Self {
        ServerRoom {
            dirs: Dirs::under_home(),
            bounds: server::Bounds::default(),
            machine: &THIS_MACHINE,
            settle: settle_on_this_machine,
            workers: darkmux_profiles::model_ledger::lmstudio_workers_footprint,
            lmstudio: darkmux_profiles::engine::lmstudio_server,
        }
    }
}

/// A load answers before its memory pages in, so its reservation outlives it, settled by the growth of LM Studio's
/// workers rather than the fall in free memory, which other apps move. Why: #3509, #3514.
fn settle_on_this_machine(res: Reserved, before: Option<u64>) {
    std::thread::spawn(move || {
        settle_load(
            res,
            before,
            &darkmux_profiles::model_ledger::lmstudio_workers_footprint,
            &std::thread::sleep,
            crate::engine_dispatch::SETTLE_BOUND,
        )
    });
}

/// `None` when either reading is missing, which keeps the whole reservation until the bound.
pub(crate) fn grown_since(before: Option<u64>, now: Option<u64>) -> Option<u64> {
    Some(now?.saturating_sub(before?))
}

impl ServerRoom<'_> {
    /// None when either figure is unknown; the planner then plans with no pool.
    pub(crate) fn pools(&self) -> Pools {
        self.pool_with(0)
    }

    /// (#3509) Less what starts still in flight reserve: their memory has not paged in yet.
    fn pool_with(&self, credit: u64) -> Pools {
        let reserved = self.machine.reserved(None);
        match (self.machine.capacity(), self.machine.reclaimable()) {
            (Some(capacity_bytes), Some(free)) => Pools::from([(
                PoolId(darkmux_profiles::gestalt_host::UNIFIED_POOL.into()),
                PoolFact {
                    capacity_bytes,
                    available_bytes: free.saturating_add(credit).saturating_sub(reserved).min(capacity_bytes),
                },
            )]),
            _ => Pools::new(),
        }
    }

    /// (#3508) Reclaimable memory plus darkmux's idle loads and servers. A resident a placement keeps is not
    /// credited: the packer counts it (#3514).
    pub(crate) fn wave_pools(&self, residents: &[ResidentFact], placements: &[Placement], utility_binding: Option<&str>) -> Pools {
        let lease = LeaseGuard::acquire();
        let leased = self.machine.leased(&lease);
        let kept: Vec<String> = placements.iter().filter_map(|p| kept_by(residents, p)).collect();
        let idle_load = |r: &&ResidentFact| {
            is_darkmux_owned(&r.identifier)
                && !leased.contains(&r.identifier)
                && utility_binding != Some(r.identifier.as_str())
                && !kept.contains(&r.identifier)
        };
        let loads: u64 = residents.iter().filter(idle_load).filter_map(|r| r.est_bytes).sum();
        let (idle, _) = darkmux_residents(&self.dirs, NO_ENDPOINT, &leased, Vec::new());
        let servers: u64 = idle
            .iter()
            .filter_map(|r| match r {
                Resident::Server(rec) => self.machine.footprint(rec.pid),
                Resident::Load(_) => None,
            })
            .sum();
        self.pool_with(loads.saturating_add(servers))
    }
}

/// The resident `p` reuses, reconciles or sits beside, if any: the wave
/// packer accounts for it.
fn kept_by(residents: &[ResidentFact], p: &Placement) -> Option<String> {
    match decide_residency(residents, p) {
        ResidencyDecision::Reuse { identifier, .. } => Some(identifier),
        ResidencyDecision::Reconcile { stale_identifier, .. } => Some(stale_identifier),
        ResidencyDecision::OtherOwnedCopy { other_identifier, .. } => Some(other_identifier),
        _ => None,
    }
}

/// (#3508) What a wave's loads take, two ways (#3514): the commitment a refusal may rest on, and the potential
/// eviction and packing aim for.
pub(crate) struct LoadPricing<'a> {
    caller: &'a dyn FootprintEstimator,
    measured: Option<(LoadPricer, Vec<CatalogFact>)>,
}

impl<'a> LoadPricing<'a> {
    /// Asks `host` only when a placement will load and the caller cannot price it.
    pub(crate) fn for_placements(
        placements: &[Placement],
        residents: &[ResidentFact],
        caller: &'a dyn FootprintEstimator,
        host: &mut dyn ModelHost,
    ) -> Self {
        let loads = |p: &&Placement| !matches!(decide_residency(residents, p), ResidencyDecision::Reuse { .. });
        let unpriced: Vec<&str> = placements
            .iter()
            .filter(loads)
            .filter(|p| caller.estimate_bytes(&p.model_key, p.min_ctx, None).is_none())
            .map(|p| p.model_key.as_str())
            .collect();
        if unpriced.is_empty() {
            return LoadPricing { caller, measured: None };
        }
        Self::measured(&unpriced, caller, host)
    }

    /// One preflight load's pricing: `model_key` measured on `host` unless
    /// the caller prices it, or no figure when there is no host to ask.
    pub(crate) fn for_load(model_key: &str, min_ctx: u32, caller: &'a dyn FootprintEstimator, host: Option<&mut dyn ModelHost>) -> Self {
        match host.filter(|_| caller.estimate_bytes(model_key, min_ctx, None).is_none()) {
            Some(host) => Self::measured(&[model_key], caller, host),
            None => LoadPricing { caller, measured: None },
        }
    }

    fn measured(keys: &[&str], caller: &'a dyn FootprintEstimator, host: &mut dyn ModelHost) -> Self {
        let catalog = host.catalog_for(keys).unwrap_or_default();
        let arch = host.arch_facts(keys);
        LoadPricing { caller, measured: Some((LoadPricer::new(arch), catalog)) }
    }

    fn figures(&self, model_key: &str, min_ctx: u32, catalog: Option<&[CatalogFact]>) -> Option<LoadFigures> {
        if let Some(bytes) = self.caller.estimate_bytes(model_key, min_ctx, catalog) {
            return Some(LoadFigures { commitment: Some(bytes), potential: bytes });
        }
        let (pricer, own) = self.measured.as_ref()?;
        pricer.figures(model_key, min_ctx, Some(catalog.unwrap_or(own)))
    }

    /// The figure a load may be refused on.
    pub(crate) fn commitment(&self) -> Commitment<'_, 'a> {
        Commitment(self)
    }

    /// The figure eviction and wave packing aim for.
    pub(crate) fn potential(&self) -> Potential<'_, 'a> {
        Potential(self)
    }
}

pub(crate) struct Commitment<'p, 'a>(&'p LoadPricing<'a>);

impl FootprintEstimator for Commitment<'_, '_> {
    fn estimate_bytes(&self, model_key: &str, min_ctx: u32, catalog: Option<&[CatalogFact]>) -> Option<u64> {
        self.0.figures(model_key, min_ctx, catalog)?.commitment
    }
}

pub(crate) struct Potential<'p, 'a>(&'p LoadPricing<'a>);

impl FootprintEstimator for Potential<'_, '_> {
    fn estimate_bytes(&self, model_key: &str, min_ctx: u32, catalog: Option<&[CatalogFact]>) -> Option<u64> {
        self.0.figures(model_key, min_ctx, catalog).map(|f| f.potential)
    }
}

pub(crate) struct Evict<'a> {
    pub(crate) lease: &'a LeaseGuard,
    /// What every other running dispatch holds: never evicted, and memory
    /// that frees when they finish.
    pub(crate) pinned: &'a [String],
    /// Idle LM Studio loads it may unload once no idle server is left; a wave names none, its Exclusive pass does it.
    pub(crate) loads: Vec<String>,
}

/// Idle servers are stopped to reach the potential, but only the commitment refuses: an MLX cache grows as it
/// fills. Under memory pressure a loading plan is refused first, before anything stops. Why: #3514.
pub(crate) fn make_room(
    plan: &Plan,
    facts: &Facts,
    pricing: &LoadPricing<'_>,
    evict: &Evict<'_>,
    room: &ServerRoom<'_>,
    stopped: &mut Vec<String>,
) -> Result<(), EngineRefusal> {
    if !plan.actions.iter().any(|a| matches!(a.action, Action::Load { .. })) {
        return Ok(());
    }
    refuse_first(room)?;
    room_for_loads(plan, facts, pricing, evict, room, stopped)
}

/// What refuses a load before anything is stopped or unloaded for it: #3514, #3731.
fn refuse_first(room: &ServerRoom<'_>) -> Result<(), EngineRefusal> {
    if let LmStudioServer::OnPort(port) = (room.lmstudio)() {
        return Err(refuse(ClientCode::EngineUnavailable, ServerNotReady::OnPort(port).to_string()));
    }
    crate::engine_dispatch::refuse_under_pressure(room.machine)
}

fn room_for_loads(
    plan: &Plan,
    facts: &Facts,
    pricing: &LoadPricing<'_>,
    evict: &Evict<'_>,
    room: &ServerRoom<'_>,
    stopped: &mut Vec<String>,
) -> Result<(), EngineRefusal> {
    let commitment = plan_room(plan, facts, &pricing.commitment());
    let Some(target) = plan_room(plan, facts, &pricing.potential()) else {
        eprintln!("darkmux: warning: no memory figure for this LM Studio load; loading it unchecked and LM Studio decides");
        return Ok(());
    };
    // Larger than the machine at the moment of loading: evicting or
    // waiting can never help.
    if let Some((c, total)) = commitment.zip(room.machine.capacity()).filter(|(c, t)| c.need_bytes > *t) {
        return Err(refuse(
            ClientCode::WontFit,
            format!("the model needs {:.1} GiB and this machine has {:.1} GiB in all", gib(c.need_bytes), gib(total)),
        ));
    }
    let Some(free) = room.machine.reclaimable() else {
        eprintln!("darkmux: warning: this machine's free memory is unreadable; loading unchecked and LM Studio decides");
        return Ok(());
    };
    // (#3509) Starts still paging in count, though the OS does not show
    // their memory as used yet.
    if target.fits(free.saturating_sub(room.machine.reserved(None))) {
        return Ok(());
    }
    let (free, held) = stop_idle_servers_toward(target, evict, plan, facts, room, stopped)?;
    // Read again: a server stopped just now reserves nothing.
    let reserved = room.machine.reserved(None);
    match commitment {
        Some(c) if !c.fits(free.saturating_sub(reserved)) => Err(out_of_room(c, free, &held, reserved)),
        _ if target.fits(free.saturating_sub(reserved)) => Ok(()),
        _ => {
            eprintln!(
                "darkmux: warning: this LM Studio load can grow to {:.1} GiB with its whole context filled, and \
                 {:.1} GiB is free after evicting every idle darkmux resident; loading it, and LM Studio decides as \
                 its context fills",
                gib(target.need_bytes),
                gib(free.saturating_add(target.freed_bytes).saturating_sub(reserved))
            );
            Ok(())
        }
    }
}

/// Least recently started first; returns the free memory then, and what a running dispatch holds.
fn stop_idle_servers_toward(
    target: PlanRoom,
    frees: &Evict<'_>,
    plan: &Plan,
    facts: &Facts,
    room: &ServerRoom<'_>,
    stopped: &mut Vec<String>,
) -> Result<(u64, Vec<String>), EngineRefusal> {
    let leased = room.machine.leased(frees.lease);
    // Every darkmux server counts: an LM Studio load replaces none of them.
    let (mut idle, mut held) = darkmux_residents(&room.dirs, NO_ENDPOINT, &leased, frees.loads.clone());
    held.extend(held_loads(plan, facts, frees.pinned));
    loop {
        let free = room.machine.reclaimable().unwrap_or(0);
        if target.fits(free.saturating_sub(room.machine.reserved(None))) {
            return Ok((free, held));
        }
        let Some(next) = idle.pop() else { return Ok((free, held)) };
        if evict(&next, &room.dirs, room.bounds, room.machine, frees.lease)? {
            stopped.push(made_room(&next));
        } else {
            // A dispatch took it up since the list was read.
            held.push(next.name());
        }
    }
}

fn made_room(r: &Resident) -> String {
    let done = match r {
        Resident::Server(_) => "stopped the idle engine server",
        Resident::Load(_) => "unloaded the idle LM Studio load",
    };
    eprintln!("darkmux: {done} {} to make room for an LM Studio load", r.name());
    format!("{done} {}", r.name())
}

/// No server darkmux started is on this endpoint id (an endpoint id is
/// never empty), so [`darkmux_residents`] counts every one.
const NO_ENDPOINT: &str = "";

fn gib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1u32 << 30)
}

/// Loads a running dispatch holds that the plan keeps: memory that frees later. The standing utility binding
/// counts as held (#3507).
fn held_loads(plan: &Plan, facts: &Facts, pinned: &[String]) -> Vec<String> {
    let held = |id: &str| pinned.iter().any(|p| p == id) || facts.utility_binding.as_deref() == Some(id);
    let wanted = |id: &str| {
        plan.actions.iter().any(|a| match &a.action {
            Action::Load { identifier, .. } | Action::Reuse { identifier, .. } => identifier == id,
            _ => false,
        })
    };
    facts
        .residents
        .iter()
        .map(|r| r.identifier.as_str())
        .filter(|id| held(id) && is_darkmux_owned(id) && !wanted(id))
        .map(str::to_string)
        .collect()
}

/// (#3510) `busy` when held or reserved memory frees later, else `memory_in_use`; never `wont_fit`: the load fits,
/// so retrying can help.
fn out_of_room(need: PlanRoom, free: u64, held: &[String], reserved: u64) -> EngineRefusal {
    short_of_memory(need.need_bytes, free.saturating_add(need.freed_bytes).saturating_sub(reserved), held, reserved)
}

/// (#3507) Leases a container dispatch's own LM Studio loads (job and compactor) for its run, so another
/// dispatch's Exclusive pass or a server start never unloads them under it.
pub(crate) fn hold_dispatch_models(lease: &LeaseGuard, job: Option<&str>, compactor: Option<&str>) -> anyhow::Result<()> {
    let mut models: Vec<String> = Vec::new();
    for id in [job, compactor].into_iter().flatten().filter(|id| is_darkmux_owned(id)) {
        if !models.iter().any(|m| m == id) {
            models.push(id.to_string());
        }
    }
    if models.is_empty() {
        return Ok(());
    }
    lease.write(&models).map_err(|e| {
        anyhow::anyhow!(
            "darkmux dispatch: could not record this dispatch's residency lease on {} ({e:#}), so another darkmux \
             process could unload them mid-run; check that darkmux's home is writable",
            models.join(", ")
        )
    })?;
    // Resident by now: a racing acquirer must read them as in use.
    let _ = lease.mark_loaded(&models);
    Ok(())
}

/// (#3514) The residency protocol around the preflight's own LM Studio loads, which load outside any wave.
pub(crate) trait Preflight {
    /// What every running darkmux dispatch holds now.
    fn held_by_others(&self) -> Vec<String>;
    fn lock(&self) -> anyhow::Result<darkmux_types::residency_lock::ResidencyLock>;
    /// LM Studio's residents, as `lms ps` lists them.
    fn loaded(&self) -> Vec<darkmux_types::LoadedModel>;
    fn unload(&self, identifier: &str) -> anyhow::Result<()>;
    /// Load `model_key` as `identifier` at `n_ctx`, within the load deadline.
    fn load(&self, model_key: &str, identifier: &str, n_ctx: u32) -> anyhow::Result<()>;
    /// LM Studio as the planner's host: its residents' footprints, its
    /// catalog and its models' architecture, read to price a load.
    fn host(&self) -> Option<Box<dyn ModelHost>>;
    /// A figure the caller has for a load before LM Studio is asked (a
    /// test's fixed one); none on this machine.
    fn estimator(&self) -> &dyn FootprintEstimator;
    fn room(&self) -> ServerRoom<'_>;
}

pub(crate) struct ThisPreflight;

/// No figure before LM Studio is asked.
struct Unpriced;

impl FootprintEstimator for Unpriced {
    fn estimate_bytes(&self, _model_key: &str, _min_ctx: u32, _catalog: Option<&[CatalogFact]>) -> Option<u64> {
        None
    }
}

impl Preflight for ThisPreflight {
    fn held_by_others(&self) -> Vec<String> {
        LeaseGuard::acquire().all_live_leased_models()
    }
    fn lock(&self) -> anyhow::Result<darkmux_types::residency_lock::ResidencyLock> {
        darkmux_types::residency_lock::acquire()
    }
    fn loaded(&self) -> Vec<darkmux_types::LoadedModel> {
        darkmux_profiles::engine::lmstudio().loaded().unwrap_or_default()
    }
    fn unload(&self, identifier: &str) -> anyhow::Result<()> {
        darkmux_profiles::engine::lmstudio().unload(identifier)
    }
    fn load(&self, model_key: &str, identifier: &str, n_ctx: u32) -> anyhow::Result<()> {
        crate::dispatch_internal::load_at_ctx_bounded(model_key, identifier, n_ctx)
    }
    fn host(&self) -> Option<Box<dyn ModelHost>> {
        darkmux_profiles::engine::lmstudio().host()
    }
    fn estimator(&self) -> &dyn FootprintEstimator {
        &Unpriced
    }
    fn room(&self) -> ServerRoom<'_> {
        ServerRoom::this_machine()
    }
}

const SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// Shrunk each poll to what the workers have not grown by yet, never grown back; it ends at `bound` regardless.
/// Why: #3509.
pub(crate) fn settle_load(
    mut res: Reserved,
    before: Option<u64>,
    workers: &dyn Fn() -> Option<u64>,
    sleep: &dyn Fn(std::time::Duration),
    bound: std::time::Duration,
) {
    use darkmux_types::residency_reservation::now_ms;
    let need = res.need_bytes();
    let _ = res.settle_by(now_ms().saturating_add(bound.as_millis() as u64));
    let mut waited = std::time::Duration::ZERO;
    while waited < bound {
        let left = grown_since(before, workers()).map_or(need, |grown| need.saturating_sub(grown));
        if left == 0 {
            break;
        }
        res.shrink_to(left);
        sleep(SETTLE_POLL);
        waited += SETTLE_POLL;
    }
}

/// (#3514) Refused `busy` when a running dispatch holds the stale instance; read right before the unload.
pub(crate) fn unload_unless_held(gate: &dyn Preflight, identifier: &str, unload: &dyn Fn(&str) -> anyhow::Result<()>) -> anyhow::Result<()> {
    if gate.held_by_others().iter().any(|h| h == identifier) {
        return Err(refuse(
            ClientCode::Busy,
            format!("`{identifier}` is serving a running dispatch at its own context, so it is not reloaded under it; retry when it finishes"),
        )
        .into());
    }
    unload(identifier)
}

/// Asked after [`refuse_first`], so under pressure the instance is kept and the reload refused first.
pub(crate) fn unload_for_reload(gate: &dyn Preflight, identifier: &str) -> anyhow::Result<()> {
    refuse_first(&gate.room())?;
    unload_unless_held(gate, identifier, &|id| gate.unload(id))
}

/// (#3514) Lease and reserve under the lock, load outside it. The caller keeps the lease until the dispatch
/// holds its own, else the fresh model reads as idle; the reservation ends apart from it.
pub(crate) fn load_reserved(
    gate: &dyn Preflight,
    model_key: &str,
    identifier: &str,
    n_ctx: u32,
    load: &dyn Fn(&str, &str, u32) -> anyhow::Result<()>,
) -> anyhow::Result<LeaseGuard> {
    let room = gate.room();
    let (lease, reserved, before) = reserve_preflight(gate, &room, model_key, identifier, n_ctx)?;
    // A load that fails ends its reservation with `reserved`.
    let (loaded, critical) = watching_pressure(room.machine, room.bounds.poll, || load(model_key, identifier, n_ctx));
    loaded?;
    if let Some(reading) = critical {
        // Cut with its reservation and its lease, which end here: the lease
        // first, so only another dispatch's reads as holding the instance.
        drop(lease);
        let held = |id: &str| gate.held_by_others().iter().any(|h| h == id);
        return Err(cut_for_pressure(&[identifier.to_string()], &reading, &held, &mut |id| gate.unload(id)).into());
    }
    let _ = lease.mark_loaded(&[identifier.to_string()]);
    if let Some(res) = reserved {
        (room.settle)(res, before);
    }
    Ok(lease)
}

/// A load cannot be interrupted, so the caller unloads it after it returns if pressure turned critical
/// ([`cut_for_pressure`]). With the gate off nothing is read.
pub(crate) fn watching_pressure<T>(machine: &(dyn Machine + Sync), poll: std::time::Duration, load: impl FnOnce() -> T) -> (T, Option<String>) {
    let gate = machine.pressure_gate();
    if gate == darkmux_types::config::PressureGate::Off {
        return (load(), None);
    }
    let critical = || darkmux_types::memory_pressure::stops_start(gate, machine.pressure().as_ref());
    let (done, loading) = std::sync::mpsc::channel::<()>();
    let critical = &critical;
    std::thread::scope(|scope| {
        let watcher = scope.spawn(move || loop {
            match loading.recv_timeout(poll) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(reading) = critical() {
                        return Some(reading);
                    }
                }
                _ => return None,
            }
        });
        let out = load();
        drop(done);
        let seen = watcher.join().ok().flatten().or_else(critical);
        (out, seen)
    })
}

/// Unloads what a load just made under critical pressure and refuses `memory_in_use`; an instance a running
/// dispatch took up meanwhile stays loaded.
pub(crate) fn cut_for_pressure(
    identifiers: &[String],
    reading: &str,
    held: &dyn Fn(&str) -> bool,
    unload: &mut dyn FnMut(&str) -> anyhow::Result<()>,
) -> EngineRefusal {
    let (mut kept, mut left) = (Vec::new(), Vec::new());
    for id in identifiers {
        if held(id) {
            kept.push(format!("`{id}`"));
        } else if let Err(e) = unload(id) {
            left.push(format!("`{id}` ({e:#})"));
        }
    }
    let names = identifiers.iter().map(|id| format!("`{id}`")).collect::<Vec<_>>().join(", ");
    refuse(ClientCode::MemoryInUse, format!("this machine's memory pressure turned critical while {names} was loading ({reading}), {}", cut_note(&kept, &left)))
}

fn cut_note(kept: &[String], left: &[String]) -> String {
    let mut did = Vec::new();
    if !kept.is_empty() {
        did.push(format!("left {} loaded: a running dispatch took it up meanwhile, and it is not unloaded under it", kept.join(", ")));
    }
    if !left.is_empty() {
        did.push(format!("could not unload {}; unload it with `darkmux machine eject`", left.join(", ")));
    }
    if did.is_empty() {
        return "so darkmux unloaded what it had just loaded; retry once memory is free".to_string();
    }
    format!("and darkmux {}", did.join(", and "))
}

/// [`load_reserved`]'s part under the lock, which is let go on return.
fn reserve_preflight(
    gate: &dyn Preflight,
    room: &ServerRoom<'_>,
    model_key: &str,
    identifier: &str,
    n_ctx: u32,
) -> anyhow::Result<(LeaseGuard, Option<Reserved>, Option<u64>)> {
    let _lock = gate.lock().map_err(|e| {
        refuse(ClientCode::ModelStartFailed, format!("could not take darkmux's residency lock ({e:#}); check that darkmux's home is writable"))
    })?;
    let lease = LeaseGuard::acquire();
    let want = Placement { model_key: model_key.into(), identifier: identifier.into(), min_ctx: n_ctx, seat: String::new() };
    let need = preflight_room(gate, room, &lease, &want)?;
    // Read after the room step: a load it unloaded no longer counts.
    let before = (room.workers)();
    lease.write(&[identifier.to_string()])?;
    let reserved = need.map(|n| Reserved::begin(n.need_bytes)).transpose()?;
    Ok((lease, reserved, before))
}

/// A preflight load's memory decision, the same as a wave's; returns what the load commits, for its reservation.
fn preflight_room(gate: &dyn Preflight, room: &ServerRoom<'_>, lease: &LeaseGuard, want: &Placement) -> anyhow::Result<Option<PlanRoom>> {
    let mut host = gate.host();
    let residents = host.as_mut().and_then(|h| h.list_resident().ok()).unwrap_or_default();
    let facts = crate::concurrent_dispatch::reconcile_facts(residents, room.machine.utility());
    let host = host.as_deref_mut().map(|h| h as &mut dyn ModelHost);
    let pricing = LoadPricing::for_load(&want.model_key, want.min_ctx, gate.estimator(), host);
    let plan = loading(want);
    let pinned = gate.held_by_others();
    let evict = Evict { lease, pinned: &pinned, loads: idle_loads(&facts, &pinned, &want.identifier) };
    let mut stopped = Vec::new();
    make_room(&plan, &facts, &pricing, &evict, room, &mut stopped).map_err(|refusal| {
        let note = if stopped.is_empty() { String::new() } else { format!(" (after it {})", stopped.join(", ")) };
        anyhow::Error::new(refusal).context(format!("darkmux: loading `{}` was refused{note}", want.identifier))
    })?;
    Ok(plan_room(&plan, &facts, &pricing.commitment()))
}

/// The plan of one preflight load, for the room step: the load alone (a
/// reload's stale instance is already unloaded).
fn loading(want: &Placement) -> Plan {
    let action = Action::Load { model_key: want.model_key.clone(), identifier: want.identifier.clone(), min_ctx: want.min_ctx };
    let precondition = darkmux_gestalt::Precondition::NoResidentForModelKey { model_key: want.model_key.clone() };
    let load = darkmux_gestalt::PlannedAction { action, reason: darkmux_gestalt::Reason::NoResident, precondition };
    Plan { actions: vec![load], ..Default::default() }
}

/// Never the one it loads, one a running dispatch holds, or the standing utility binding.
fn idle_loads(facts: &Facts, pinned: &[String], loading: &str) -> Vec<String> {
    let kept = |id: &str| id == loading || pinned.iter().any(|p| p == id) || facts.utility_binding.as_deref() == Some(id);
    facts.residents.iter().map(|r| r.identifier.as_str()).filter(|id| is_darkmux_owned(id) && !kept(id)).map(str::to_string).collect()
}

/// (#3514) The room of a test double whose loads take none of this machine's memory: no pool, no servers.
pub(crate) struct NoMachine;

impl Machine for NoMachine {
    fn reclaimable(&self) -> Option<u64> {
        None
    }
    fn footprint(&self, _pid: u32) -> Option<u64> {
        None
    }
    fn lmstudio_residents(&self) -> Vec<String> {
        Vec::new()
    }
    fn lmstudio_unload(&self, _identifier: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn leased(&self, own: &LeaseGuard) -> Vec<String> {
        own.all_live_leased_models()
    }
    fn capacity(&self) -> Option<u64> {
        None
    }
}

impl ServerRoom<'static> {
    pub(crate) fn without_machine() -> Self {
        ServerRoom {
            dirs: Dirs { records: std::path::PathBuf::new(), logs: std::path::PathBuf::new() },
            bounds: server::Bounds::default(),
            machine: &NoMachine,
            settle: |res, _| drop(res),
            workers: || None,
            lmstudio: || LmStudioServer::Unknown,
        }
    }

    /// (#3514) This machine for LM Studio's loads, else [`Self::without_machine`], so a test double never reads the
    /// host it runs on.
    pub(crate) fn for_host(host: &dyn ModelHost) -> Self {
        if host.on_this_machine() {
            Self::this_machine()
        } else {
            Self::without_machine()
        }
    }
}

#[cfg(test)]
#[path = "lms_room_tests.rs"]
pub(crate) mod tests;
