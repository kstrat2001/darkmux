//! Deterministic: the same inputs give an equal [`Plan`]. Every seat takes the same path (#1280), user
//! residents are never touched (#1274), and the utility model is never released (#3008).

use crate::desired::Placement;
use crate::estimator::FootprintEstimator;
use crate::facts::{CallerIntent, CatalogFact, Facts, ResidentFact};
use crate::ownership::is_darkmux_owned;
use crate::plan::{
    Action, EvictionOrder, OwnedTarget, Plan, PlannedAction, Precondition, Reason,
    Warning,
};
use crate::residency::{decide_residency, ResidencyDecision};
use std::collections::{BTreeMap, BTreeSet};

/// No `Default`: a defaulted intent would silently choose to evict or to override the budget. Why: #1243.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcquireOpts {
    pub intent: CallerIntent,
    pub scope: AcquireScope,
    /// Identifiers another darkmux command is using: never unloaded, and counted as occupied. Why: #1487, #2669.
    /// Ignored when not resident, or neither `darkmux:*` nor a wanted alias (#3073).
    pub pinned: Vec<String>,
}

impl AcquireOpts {
    pub fn new(intent: CallerIntent, scope: AcquireScope) -> Self {
        Self { intent, scope, pinned: Vec::new() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireScope {
    /// Unloads darkmux-owned residents nobody wants, before any load.
    Exclusive,
    /// Touches only the desired placements.
    Additive,
}

struct Pending {
    decision_idx: usize,
    model_key: String,
    est: Option<u64>,
}

/// Held back until every refusal pass has run: a refused reconcile must not unload its resident.
struct ReconcileFree {
    stale: ReconcileStale,
    unload: PlannedAction,
}

pub fn plan_acquire(
    desired: &[Placement],
    facts: &Facts,
    opts: AcquireOpts,
    est: &dyn FootprintEstimator,
) -> Plan {
    let mut acq = Acquisition::new(desired, facts, &opts.pinned);
    for p in desired {
        acq.decide(p);
    }
    let user_state_respected = match opts.scope {
        AcquireScope::Exclusive => acq.exclusive_pass1(),
        AcquireScope::Additive => Vec::new(),
    };
    let budget = facts.budget.max_darkmux_bytes;
    let pool_arm_active = opts.intent == CallerIntent::Auto && facts.pools.len() == 1;
    if budget.is_some() || pool_arm_active {
        acq.estimate_pending_loads(est);
    }
    if let Some(budget) = budget {
        acq.budget_flat_refusals(budget);
    }
    // After the refusals: a refused reconcile keeps its resident, which still takes memory.
    acq.commit_surviving_stale_credits();
    if let Some(budget) = budget {
        acq.budget_fit(budget, opts.intent);
    }
    if pool_arm_active {
        acq.pool_headroom_arm();
    }
    acq.into_plan(user_state_respected)
}

struct Acquisition<'a> {
    facts: &'a Facts,
    /// Never unloaded in pass 1, never evicted.
    desired_idents: BTreeSet<&'a str>,
    warnings: Vec<Warning>,
    /// In input order.
    decisions: Vec<PlannedAction>,
    /// Reused, reconciled or pinned: never unloaded in pass 1, never evicted.
    claimed: BTreeSet<String>,
    /// Claimed by a decision in this plan, not by a pin. Facts are one snapshot, so no retry clears it. Why: #2672.
    same_plan_claimed: BTreeSet<String>,
    reconcile_frees: Vec<ReconcileFree>,
    /// By decision index: the user's copy behind a load, and its size.
    foreign_dups: BTreeMap<usize, (String, Option<u64>)>,
    /// Keyed by resident index, so they can be emitted in host order.
    unloads: Vec<(usize, PlannedAction)>,
    /// Resident indexes that leave residency.
    removed: BTreeSet<usize>,
    pendings: Vec<Pending>,
}

impl<'a> Acquisition<'a> {
    /// Pins seed `claimed`. A lease can outlive its model, so only a resident one counts, and only one darkmux owns
    /// or a placement names. Why: #1487, #3073.
    fn new(desired: &'a [Placement], facts: &'a Facts, pinned: &[String]) -> Self {
        let claimed = pinned
            .iter()
            .filter(|id| {
                (is_darkmux_owned(id) || desired.iter().any(|p| p.identifier == **id))
                    && facts.residents.iter().any(|r| r.identifier == **id)
            })
            .cloned()
            .collect();
        Acquisition {
            facts,
            desired_idents: desired.iter().map(|p| p.identifier.as_str()).collect(),
            warnings: Vec::new(),
            decisions: Vec::new(),
            claimed,
            same_plan_claimed: BTreeSet::new(),
            reconcile_frees: Vec::new(),
            foreign_dups: BTreeMap::new(),
            unloads: Vec::new(),
            removed: BTreeSet::new(),
            pendings: Vec::new(),
        }
    }

    fn decide(&mut self, p: &Placement) {
        match decide_residency(&self.facts.residents, p) {
            ResidencyDecision::LoadFresh => self.decide_load_fresh(p),
            ResidencyDecision::Reuse { identifier, resident_ctx } => {
                self.claim_for_this_plan(&identifier);
                push_reuse(&mut self.decisions, &mut self.warnings, identifier, resident_ctx, p.min_ctx);
            }
            ResidencyDecision::Reconcile { stale_identifier, stale_ctx } => {
                self.decide_reconcile(p, stale_identifier, stale_ctx, Reason::InsufficientCtx)
            }
            ResidencyDecision::OtherOwnedCopy { other_identifier, other_ctx } => {
                self.decide_other_owned_copy(p, other_identifier, other_ctx)
            }
            ResidencyDecision::ForeignDuplicate { foreign_identifier } => {
                self.decide_foreign_duplicate(p, foreign_identifier)
            }
        }
    }

    fn claim_for_this_plan(&mut self, identifier: &str) {
        self.claimed.insert(identifier.to_string());
        self.same_plan_claimed.insert(identifier.to_string());
    }

    /// Refused before a load can hang; skipped when there is no catalog. Why: #1276.
    fn decide_load_fresh(&mut self, p: &Placement) {
        if let Some(catalog) = self.facts.catalog.as_deref() {
            if !catalog.iter().any(|c| c.model_key == p.model_key) {
                self.decisions.push(block(
                    &p.model_key,
                    None,
                    Reason::UnknownModelKey { nearest: nearest_model_keys(&p.model_key, catalog) },
                ));
                return;
            }
        }
        self.decisions.push(load_for(
            p,
            Reason::NoResident,
            Precondition::NoResidentForModelKey { model_key: p.model_key.clone() },
        ));
    }

    /// `decide_residency` cannot see `claimed`, so a resident in use is refused here. Why: #2669.
    fn decide_reconcile(
        &mut self,
        p: &Placement,
        stale_identifier: String,
        stale_ctx: u64,
        reason: Reason,
    ) {
        if self.claimed.contains(&stale_identifier) {
            let clearable = !self.same_plan_claimed.contains(&stale_identifier);
            self.decisions.push(block(
                &p.model_key,
                Some(stale_identifier.clone()),
                Reason::ClaimedResidentInsufficientCtx {
                    identifier: stale_identifier,
                    resident_ctx: stale_ctx,
                    min_ctx: p.min_ctx,
                    clearable,
                },
            ));
            return;
        }
        self.claim_for_this_plan(&stale_identifier);
        let stale_target = OwnedTarget::claim(&stale_identifier, Some(&p.identifier))
            .expect("decide_residency only reconciles darkmux-owned or exact-alias residents");
        self.reconcile_frees.push(ReconcileFree {
            stale: ReconcileStale::locate(self.facts, &stale_identifier, self.decisions.len()),
            unload: PlannedAction {
                action: Action::Unload { target: stale_target },
                reason: reason.clone(),
                precondition: Precondition::ResidentPresent {
                    identifier: stale_identifier,
                    at_ctx: Some(stale_ctx),
                },
            },
        });
        self.decisions.push(load_for(p, reason, no_owned_resident(p)));
    }

    /// A copy a sibling seat addresses stays, whichever seat is decided first; any other is replaced. Why: #3076.
    fn decide_other_owned_copy(&mut self, p: &Placement, other: String, other_ctx: u64) {
        let reason = Reason::OtherOwnedCopy { identifier: other.clone() };
        if self.desired_idents.contains(other.as_str()) {
            self.decisions.push(load_for(p, reason, no_owned_resident(p)));
            return;
        }
        self.decide_reconcile(p, other, other_ctx, reason);
    }

    /// No catalog check: the user's copy proves the weights exist. Why: #1274.
    fn decide_foreign_duplicate(&mut self, p: &Placement, foreign_identifier: String) {
        let foreign_bytes = resident_bytes(self.facts, &foreign_identifier);
        self.warnings.push(Warning::ForeignDuplicateResident {
            foreign_identifier: foreign_identifier.clone(),
            est_bytes: foreign_bytes,
        });
        self.foreign_dups
            .insert(self.decisions.len(), (foreign_identifier.clone(), foreign_bytes));
        self.decisions.push(load_for(
            p,
            Reason::ForeignDuplicateLoadAlongside { foreign_identifier },
            no_owned_resident(p),
        ));
    }

    /// Returns the user residents left alone.
    fn exclusive_pass1(&mut self) -> Vec<String> {
        let mut respected = Vec::new();
        for (idx, r) in self.facts.residents.iter().enumerate() {
            if !is_darkmux_owned(&r.identifier) {
                // User state, listed unless it is this call's own alias.
                if !self.is_wanted(&r.identifier) {
                    respected.push(r.identifier.clone());
                }
                continue;
            }
            // Only `darkmux machine eject` releases the utility model. Why: #3008.
            if self.is_wanted(&r.identifier) || self.holds_utility(&r.identifier) {
                continue;
            }
            self.unloads.push((idx, unload_owned(r, Reason::NoLongerDesired)));
            self.removed.insert(idx);
        }
        respected
    }

    /// A reconcile of it is a reload, not a release, and never asks this. Why: #3008.
    fn holds_utility(&self, identifier: &str) -> bool {
        self.facts.utility_binding.as_deref() == Some(identifier) && is_darkmux_owned(identifier)
    }

    /// What an eviction could have taken from it; `None` when holding it costs the plan nothing.
    fn held_utility_bytes(&self) -> Option<(String, u64)> {
        let (idx, r) = self
            .facts
            .residents
            .iter()
            .enumerate()
            .find(|(_, r)| self.holds_utility(&r.identifier))?;
        if self.removed.contains(&idx) || self.is_wanted(&r.identifier) {
            return None;
        }
        Some((r.identifier.clone(), r.est_bytes?))
    }

    fn is_wanted(&self, identifier: &str) -> bool {
        self.desired_idents.contains(identifier) || self.claimed.contains(identifier)
    }

    /// An unknown estimate warns and counts 0.
    fn estimate_pending_loads(&mut self, est: &dyn FootprintEstimator) {
        for (i, d) in self.decisions.iter().enumerate() {
            let Action::Load { model_key, min_ctx, .. } = &d.action else { continue };
            let e = est.estimate_bytes(model_key, *min_ctx, self.facts.catalog.as_deref());
            if e.is_none() {
                self.warnings.push(Warning::LoadEstimateUnknown { model_key: model_key.clone() });
            }
            self.pendings.push(Pending { decision_idx: i, model_key: model_key.clone(), est: e });
        }
    }

    /// Refused for both intents. Names the budget even beside a user's copy, which it never counts. Why: #1243.
    fn budget_flat_refusals(&mut self, budget: u64) {
        warn_unknown_owned_resident_bytes(&mut self.warnings, self.facts);
        for pend in &self.pendings {
            if let Some(e) = pend.est.filter(|&e| e > budget) {
                self.decisions[pend.decision_idx] = block(
                    &pend.model_key,
                    None,
                    Reason::BudgetRefuse { est_bytes: e, budget_bytes: budget },
                );
            }
        }
    }

    fn commit_surviving_stale_credits(&mut self) {
        let decisions = &self.decisions;
        commit_surviving_stales(
            self.reconcile_frees.iter().map(|rf| &rf.stale),
            &mut self.removed,
            |i| is_load_like(&decisions[i].action),
        );
    }

    /// Runs only when a surviving load needs bytes: with nothing to add, a base over budget stays. Why: #1243.
    fn budget_fit(&mut self, budget: u64, intent: CallerIntent) {
        let need = self.pending_sum();
        if need == 0 {
            return;
        }
        let base = resident_base(self.facts, &self.removed);
        if base + need <= budget {
            return;
        }
        match intent {
            // The load stays: the operator asked for it.
            CallerIntent::OperatorExplicit => {
                self.warnings.push(Warning::BudgetExceededOperatorOverride {
                    est_new_bytes: need,
                    darkmux_resident_bytes: base,
                    budget_bytes: budget,
                })
            }
            CallerIntent::Auto => self.budget_fit_auto(budget, base, need),
        }
    }

    /// Never breaches: evicts idle residents, then refuses what still cannot fit. Why: #1243.
    fn budget_fit_auto(&mut self, budget: u64, base: u64, need: u64) {
        let freed = self.evict_idle(base + need - budget, |freeing| Reason::BudgetEvict {
            freeing_bytes: freeing,
            need_bytes: need,
            budget_bytes: budget,
            eviction_order: EvictionOrder::HostReported,
        });
        let base = base - freed;
        if base + need <= budget {
            return;
        }
        // Loads that each fit alone both stay, unless the held utility is why the total does not fit.
        let held = self.held_utility_bytes();
        let mut running = base;
        for pend in &self.pendings {
            if !is_load_like(&self.decisions[pend.decision_idx].action) {
                continue;
            }
            let e = pend.est.unwrap_or(0);
            let fixed_by_release = held.as_ref().filter(|(_, h)| running - h + e <= budget);
            let refuse = base + e > budget || (running + e > budget && fixed_by_release.is_some());
            if !refuse {
                running += e;
                continue;
            }
            let (resident, reason) = match fixed_by_release {
                Some((identifier, held_bytes)) => (
                    Some(identifier.clone()),
                    Reason::UtilityHeldResident {
                        identifier: identifier.clone(),
                        held_bytes: *held_bytes,
                        est_bytes: e,
                        over_bytes: (running + e).saturating_sub(budget),
                        budget_bytes: budget,
                    },
                ),
                None => (None, Reason::BudgetRefuse { est_bytes: e, budget_bytes: budget }),
            };
            self.decisions[pend.decision_idx] = block(&pend.model_key, resident, reason);
        }
    }

    /// Pool figures are advisory and pessimistic, so only a load beside a user's copy is refused; any other
    /// shortfall is left to the host (#1139). Runs only when there is exactly one pool. Why: #1140.
    fn pool_headroom_arm(&mut self) {
        let snapshot_available = self
            .facts
            .pools
            .values()
            .next()
            .expect("the pool arm runs only with exactly one pool")
            .available_bytes;
        let effective = single_pool_headroom(self.facts, &self.removed)
            .expect("the pool arm runs only with exactly one pool");
        let need = self.pending_sum();
        if need <= effective {
            return;
        }
        let freed = self.evict_idle(need - effective, |freeing| Reason::BudgetEvict {
            freeing_bytes: freeing,
            need_bytes: need,
            budget_bytes: snapshot_available,
            eviction_order: EvictionOrder::HostReported,
        });
        let effective = effective + freed;
        if need > effective {
            self.refuse_foreign_duplicates_over(effective);
        }
    }

    /// Names the user's copy, which darkmux may not free. Why: #1274.
    fn refuse_foreign_duplicates_over(&mut self, effective: u64) {
        for pend in &self.pendings {
            if !is_load_like(&self.decisions[pend.decision_idx].action) {
                continue;
            }
            let Some((fid, fbytes)) = self.foreign_dups.get(&pend.decision_idx) else {
                continue;
            };
            let e = pend.est.unwrap_or(0);
            if e > effective {
                self.decisions[pend.decision_idx] = block(
                    &pend.model_key,
                    Some(fid.clone()),
                    Reason::ForeignDuplicateNoCapacity {
                        foreign_identifier: fid.clone(),
                        foreign_bytes: *fbytes,
                        est_bytes: e,
                        limit_bytes: effective,
                    },
                );
            }
        }
    }

    /// In host order, not LRU. A resident of unknown size is never chosen: its gain cannot be counted.
    fn evict_idle(&mut self, short: u64, reason: impl Fn(u64) -> Reason) -> u64 {
        let mut freed = 0;
        for (idx, r) in self.facts.residents.iter().enumerate() {
            if freed >= short {
                break;
            }
            let Some(freeing) = self.evictable_bytes(idx, r) else { continue };
            self.unloads.push((idx, unload_owned(r, reason(freeing))));
            self.removed.insert(idx);
            freed += freeing;
        }
        freed
    }

    fn evictable_bytes(&self, idx: usize, r: &ResidentFact) -> Option<u64> {
        let excluded = self.removed.contains(&idx)
            || !is_darkmux_owned(&r.identifier)
            || self.is_wanted(&r.identifier)
            || self.holds_utility(&r.identifier);
        if excluded {
            return None;
        }
        r.est_bytes
    }

    fn pending_sum(&self) -> u64 {
        pending_sum(&self.decisions, &self.pendings)
    }


    /// Refusals lead: execution stops at the first, so a plan that fails has changed nothing. Why: #2674.
    fn into_plan(mut self, user_state_respected: Vec<String>) -> Plan {
        for rf in std::mem::take(&mut self.reconcile_frees) {
            if is_load_like(&self.decisions[rf.stale.decision_idx].action) {
                self.unloads.push((rf.stale.resident_idx, rf.unload));
            }
        }
        self.unloads.sort_by_key(|(idx, _)| *idx);
        let (blocks, proceeding): (Vec<PlannedAction>, Vec<PlannedAction>) =
            self.decisions.into_iter().partition(|d| matches!(d.action, Action::Block { .. }));
        let mut actions: Vec<PlannedAction> = blocks;
        actions.extend(self.unloads.into_iter().map(|(_, a)| a));
        actions.extend(proceeding);
        Plan {
            actions,
            quarantined: Vec::new(),
            user_state_respected,
            warnings: self.warnings,
        }
    }
}

fn block(model_key: &str, resident_identifier: Option<String>, reason: Reason) -> PlannedAction {
    PlannedAction {
        action: Action::Block { model_key: model_key.to_string(), resident_identifier },
        reason,
        precondition: Precondition::None,
    }
}

fn load_for(p: &Placement, reason: Reason, precondition: Precondition) -> PlannedAction {
    PlannedAction {
        action: Action::Load {
            model_key: p.model_key.clone(),
            identifier: p.identifier.clone(),
            min_ctx: p.min_ctx,
        },
        reason,
        precondition,
    }
}

/// A user's copy may stay.
fn no_owned_resident(p: &Placement) -> Precondition {
    Precondition::NoOwnedResidentForModelKey {
        model_key: p.model_key.clone(),
        identifier: p.identifier.clone(),
    }
}

/// Callers have already checked `is_darkmux_owned`.
fn unload_owned(r: &ResidentFact, reason: Reason) -> PlannedAction {
    PlannedAction {
        action: Action::Unload {
            target: OwnedTarget::claim(&r.identifier, None).expect("namespaced residents always claim"),
        },
        reason,
        precondition: Precondition::ResidentPresent {
            identifier: r.identifier.clone(),
            at_ctx: Some(r.ctx),
        },
    }
}

/// `None` when it is not resident or its size is unknown.
pub(crate) fn resident_bytes(facts: &Facts, identifier: &str) -> Option<u64> {
    facts.residents.iter().find(|r| r.identifier == identifier).and_then(|r| r.est_bytes)
}

/// One Unload per identifier, and none while an active placement wants it. Why: #1279. An alias outside the
/// namespace is skipped, though acquisition treats it as darkmux's. Why: #3952.
pub fn plan_release(releasing: &[Placement], still_active: &[Placement], facts: &Facts) -> Plan {
    let active: BTreeSet<&str> = still_active.iter().map(|p| p.identifier.as_str()).collect();
    let mut actions: Vec<PlannedAction> = Vec::new();
    let mut emitted: BTreeSet<&str> = BTreeSet::new();
    for r in &facts.residents {
        let seats: Vec<String> = {
            let mut s: Vec<String> = releasing
                .iter()
                .filter(|p| p.identifier == r.identifier)
                .map(|p| p.seat.clone())
                .collect();
            s.sort();
            s.dedup();
            s
        };
        if seats.is_empty() {
            continue; // not being released (includes the phantom case by construction)
        }
        if active.contains(r.identifier.as_str()) {
            continue; // a wanter remains — refcount not yet zero (#1279)
        }
        if !is_darkmux_owned(&r.identifier) {
            continue; // alias-release asymmetry — see fn docs
        }
        if facts.utility_binding.as_deref() == Some(r.identifier.as_str()) {
            continue; // the utility binding is held resident by policy
        }
        if !emitted.insert(r.identifier.as_str()) {
            continue; // duplicate resident rows collapse to one unload
        }
        actions.push(unload_owned(r, Reason::LastWanterReleased { seats }));
    }
    Plan { actions, ..Default::default() }
}

/// Warns when the resident's context is larger than asked: #1257.
fn push_reuse(
    decisions: &mut Vec<PlannedAction>,
    warnings: &mut Vec<Warning>,
    identifier: String,
    resident_ctx: u64,
    min_ctx: u32,
) {
    if resident_ctx > u64::from(min_ctx) {
        warnings.push(Warning::CtxDivergence {
            identifier: identifier.clone(),
            requested: min_ctx,
            resident: resident_ctx,
        });
    }
    decisions.push(PlannedAction {
        action: Action::Reuse { identifier, resident_ctx, min_ctx },
        reason: Reason::SufficientCtxResident,
        precondition: Precondition::None,
    });
}

fn is_load_like(action: &Action) -> bool {
    matches!(action, Action::Load { .. })
}

/// Counted as 0 against the budget, and said so.
pub(crate) fn warn_unknown_owned_resident_bytes(warnings: &mut Vec<Warning>, facts: &Facts) {
    for r in &facts.residents {
        if is_darkmux_owned(&r.identifier) && r.est_bytes.is_none() {
            warnings.push(Warning::ResidentBytesUnknown { identifier: r.identifier.clone() });
        }
    }
}

pub(crate) struct ReconcileStale {
    /// Index into the caller's per-placement decision list.
    pub(crate) decision_idx: usize,
    pub(crate) resident_idx: usize,
}

impl ReconcileStale {
    /// `decide_residency` names only identifiers it found here, so the lookup cannot miss.
    pub(crate) fn locate(facts: &Facts, stale_identifier: &str, decision_idx: usize) -> Self {
        let resident_idx = facts
            .residents
            .iter()
            .position(|r| r.identifier == stale_identifier)
            .expect("reconcile stale is a reported resident");
        ReconcileStale { decision_idx, resident_idx }
    }
}

/// A stale resident counts as freed only once its reconcile survives every refusal. Counted sooner, later
/// work is packed into memory still in use. Why: #1289.
pub(crate) fn commit_surviving_stales<'a>(
    stales: impl IntoIterator<Item = &'a ReconcileStale>,
    removed: &mut BTreeSet<usize>,
    survives: impl Fn(usize) -> bool,
) {
    for s in stales {
        if survives(s.decision_idx) {
            removed.insert(s.resident_idx);
        }
    }
}

/// Free bytes plus what `removed` gives back; `None` unless there is exactly one pool. Why: #1140.
pub(crate) fn single_pool_headroom(facts: &Facts, removed: &BTreeSet<usize>) -> Option<u64> {
    if facts.pools.len() != 1 {
        return None;
    }
    let freed: u64 = removed
        .iter()
        .map(|&idx| facts.residents[idx].est_bytes.unwrap_or(0))
        .sum();
    facts.pools.values().next().map(|pool| pool.available_bytes + freed)
}

/// The darkmux-owned bytes that stay; an unknown size counts 0.
pub(crate) fn resident_base(facts: &Facts, removed: &BTreeSet<usize>) -> u64 {
    facts
        .residents
        .iter()
        .enumerate()
        .filter(|(idx, r)| {
            !removed.contains(idx) && is_darkmux_owned(&r.identifier)
        })
        .map(|(_, r)| r.est_bytes.unwrap_or(0))
        .sum()
}

/// Refused loads drop out; an unknown estimate counts 0.
fn pending_sum(decisions: &[PlannedAction], pendings: &[Pending]) -> u64 {
    pendings
        .iter()
        .filter(|p| is_load_like(&decisions[p.decision_idx].action))
        .map(|p| p.est.unwrap_or(0))
        .sum()
}

/// Containment, else a shared prefix of 3 or more; alphabetical, at most 3. Why: #1276.
fn nearest_model_keys(requested: &str, catalog: &[CatalogFact]) -> Vec<String> {
    let req = requested.to_ascii_lowercase();
    let mut hits: Vec<String> = catalog
        .iter()
        .filter(|c| {
            let key = c.model_key.to_ascii_lowercase();
            key.contains(&req) || req.contains(&key) || common_prefix_len(&key, &req) >= 3
        })
        .map(|c| c.model_key.clone())
        .collect();
    hits.sort();
    hits.dedup();
    hits.truncate(3);
    hits
}

fn common_prefix_len(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::estimator::FixedEstimator;
    use crate::facts::{Budget, CatalogFact, Facts, PoolFact, PoolId, Pools, ResidentFact};
    use std::collections::BTreeMap;

    const GB: u64 = 1_000_000_000;

    fn resident(identifier: &str, model_key: &str, ctx: u64, est_bytes: Option<u64>) -> ResidentFact {
        ResidentFact {
            identifier: identifier.to_string(),
            model_key: model_key.to_string(),
            ctx,
            est_bytes,
            parallel: 0,
        }
    }

    fn placement(model_key: &str, min_ctx: u32) -> Placement {
        Placement {
            model_key: model_key.to_string(),
            identifier: format!("darkmux:{model_key}"),
            min_ctx,
            seat: "test".to_string(),
        }
    }

    fn placement_seat(model_key: &str, min_ctx: u32, seat: &str) -> Placement {
        Placement { seat: seat.to_string(), ..placement(model_key, min_ctx) }
    }

    fn aliased(model_key: &str, min_ctx: u32, alias: &str) -> Placement {
        Placement {
            model_key: model_key.to_string(),
            identifier: alias.to_string(),
            min_ctx,
            seat: "test".to_string(),
        }
    }

    fn facts(residents: Vec<ResidentFact>) -> Facts {
        Facts { residents, ..Default::default() }
    }

    fn opts(intent: CallerIntent, scope: AcquireScope) -> AcquireOpts {
        AcquireOpts::new(intent, scope)
    }

    fn opts_pinned(intent: CallerIntent, scope: AcquireScope, pinned: &[&str]) -> AcquireOpts {
        AcquireOpts {
            pinned: pinned.iter().map(|s| s.to_string()).collect(),
            ..AcquireOpts::new(intent, scope)
        }
    }

    fn additive_auto() -> AcquireOpts {
        opts(CallerIntent::Auto, AcquireScope::Additive)
    }

    fn no_est() -> FixedEstimator {
        FixedEstimator::default()
    }

    fn est_map(pairs: &[(&str, u64)]) -> FixedEstimator {
        FixedEstimator(pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect())
    }

    fn load_action(model_key: &str, min_ctx: u32) -> PlannedAction {
        PlannedAction {
            action: Action::Load {
                model_key: model_key.to_string(),
                identifier: format!("darkmux:{model_key}"),
                min_ctx,
            },
            reason: Reason::NoResident,
            precondition: Precondition::NoResidentForModelKey { model_key: model_key.to_string() },
        }
    }

    fn reconcile_load_action(model_key: &str, min_ctx: u32) -> PlannedAction {
        PlannedAction {
            action: Action::Load {
                model_key: model_key.to_string(),
                identifier: format!("darkmux:{model_key}"),
                min_ctx,
            },
            reason: Reason::InsufficientCtx,
            precondition: Precondition::NoOwnedResidentForModelKey {
                model_key: model_key.to_string(),
                identifier: format!("darkmux:{model_key}"),
            },
        }
    }

    fn reconcile_unload_action(identifier: &str, stale_ctx: u64) -> PlannedAction {
        PlannedAction {
            action: Action::Unload { target: OwnedTarget::claim(identifier, None).unwrap() },
            reason: Reason::InsufficientCtx,
            precondition: Precondition::ResidentPresent {
                identifier: identifier.to_string(),
                at_ctx: Some(stale_ctx),
            },
        }
    }


    #[test]
    fn load_fresh() {
        let f = Facts {
            catalog: Some(vec![CatalogFact { model_key: "m".into(), size_bytes: Some(GB) }]),
            ..Default::default()
        };
        let plan = plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &no_est());
        assert_eq!(
            plan,
            Plan { actions: vec![load_action("m", 8_000)], ..Default::default() }
        );
    }

    #[test]
    fn reuse_sufficient_ctx() {
        // Why: #600.
        let f = facts(vec![resident("darkmux:m", "m", 16_000, None)]);
        let plan = plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &no_est());
        assert_eq!(
            plan,
            Plan {
                actions: vec![PlannedAction {
                    action: Action::Reuse {
                        identifier: "darkmux:m".into(),
                        resident_ctx: 16_000,
                        min_ctx: 8_000,
                    },
                    reason: Reason::SufficientCtxResident,
                    precondition: Precondition::None,
                }],
                warnings: vec![Warning::CtxDivergence {
                    identifier: "darkmux:m".into(),
                    requested: 8_000,
                    resident: 16_000,
                }],
                ..Default::default()
            }
        );
    }

    #[test]
    fn reuse_cross_profile_divergence_breadcrumb() {
        let f = facts(vec![resident("darkmux:m", "m", 100_000, None)]);
        let plan = plan_acquire(&[placement("m", 68_000)], &f, additive_auto(), &no_est());
        assert_eq!(
            plan.warnings,
            vec![Warning::CtxDivergence {
                identifier: "darkmux:m".into(),
                requested: 68_000,
                resident: 100_000,
            }]
        );
        assert!(matches!(plan.actions[0].action, Action::Reuse { .. }));
    }

    #[test]
    fn reconcile_undersized() {
        // Why: #1135.
        let f = facts(vec![resident("darkmux:m", "m", 4_096, None)]);
        let plan = plan_acquire(&[placement("m", 32_000)], &f, additive_auto(), &no_est());
        assert_eq!(
            plan,
            Plan {
                actions: vec![
                    reconcile_unload_action("darkmux:m", 4_096),
                    reconcile_load_action("m", 32_000),
                ],
                ..Default::default()
            }
        );
    }

    #[test]
    fn foreign_duplicate_loads_alongside() {
        // The user's copy has enough context and is still not reused. Why: #1274.
        let f = facts(vec![resident("m-manual", "m", 16_000, Some(9 * GB))]);
        let plan = plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &no_est());
        assert_eq!(
            plan,
            Plan {
                actions: vec![PlannedAction {
                    action: Action::Load {
                        model_key: "m".into(),
                        identifier: "darkmux:m".into(),
                        min_ctx: 8_000,
                    },
                    reason: Reason::ForeignDuplicateLoadAlongside {
                        foreign_identifier: "m-manual".into(),
                    },
                    precondition: Precondition::NoOwnedResidentForModelKey {
                        model_key: "m".into(),
                        identifier: "darkmux:m".into(),
                    },
                }],
                warnings: vec![Warning::ForeignDuplicateResident {
                    foreign_identifier: "m-manual".into(),
                    est_bytes: Some(9 * GB),
                }],
                ..Default::default()
            }
        );
    }

    #[test]
    fn foreign_duplicate_blocks_on_pool_capacity() {
        // Why: #1274.
        let pools: Pools = BTreeMap::from([(
            PoolId("unified".into()),
            PoolFact { capacity_bytes: 32 * GB, available_bytes: 10 * GB },
        )]);
        let f = Facts {
            residents: vec![resident("m-manual", "m", 16_000, Some(30 * GB))],
            pools,
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 15 * GB)]));
        assert_eq!(
            plan,
            Plan {
                actions: vec![PlannedAction {
                    action: Action::Block {
                        model_key: "m".into(),
                        resident_identifier: Some("m-manual".into()),
                    },
                    reason: Reason::ForeignDuplicateNoCapacity {
                        foreign_identifier: "m-manual".into(),
                        foreign_bytes: Some(30 * GB),
                        est_bytes: 15 * GB,
                        limit_bytes: 10 * GB,
                    },
                    precondition: Precondition::None,
                }],
                warnings: vec![Warning::ForeignDuplicateResident {
                    foreign_identifier: "m-manual".into(),
                    est_bytes: Some(30 * GB),
                }],
                ..Default::default()
            }
        );
    }

    #[test]
    fn foreign_duplicate_budget_refusal_names_budget() {
        // Unloading the user's copy could not make the load fit: the budget never counts it. Why: #1243.
        let f = Facts {
            residents: vec![resident("m-manual", "m", 16_000, Some(30 * GB))],
            budget: Budget { max_darkmux_bytes: Some(8 * GB) },
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 22 * GB)]));
        assert_eq!(
            plan.actions,
            vec![PlannedAction {
                action: Action::Block { model_key: "m".into(), resident_identifier: None },
                reason: Reason::BudgetRefuse { est_bytes: 22 * GB, budget_bytes: 8 * GB },
                precondition: Precondition::None,
            }]
        );
        assert_eq!(
            plan.warnings,
            vec![Warning::ForeignDuplicateResident {
                foreign_identifier: "m-manual".into(),
                est_bytes: Some(30 * GB),
            }]
        );
    }

    #[test]
    fn ownership_partition_determinism() {
        // Why: #1274.
        let user_first = facts(vec![
            resident("m-manual", "m", 16_000, None),
            resident("darkmux:m", "m", 16_000, None),
        ]);
        let plan = plan_acquire(&[placement("m", 8_000)], &user_first, additive_auto(), &no_est());
        assert!(matches!(
            &plan.actions[0],
            PlannedAction { reason: Reason::SufficientCtxResident, .. }
        ));

        let darkmux_first = facts(vec![
            resident("darkmux:m", "m", 16_000, None),
            resident("m-manual", "m", 16_000, None),
        ]);
        let plan =
            plan_acquire(&[placement("m", 8_000)], &darkmux_first, additive_auto(), &no_est());
        assert!(matches!(
            &plan.actions[0],
            PlannedAction { reason: Reason::SufficientCtxResident, .. }
        ));
    }

    #[test]
    fn explicit_alias_is_ours() {
        let f = facts(vec![resident("my-alias", "m", 8_000, None)]);
        let plan =
            plan_acquire(&[aliased("m", 8_000, "my-alias")], &f, additive_auto(), &no_est());
        assert_eq!(
            plan.actions,
            vec![PlannedAction {
                action: Action::Reuse {
                    identifier: "my-alias".into(),
                    resident_ctx: 8_000,
                    min_ctx: 8_000,
                },
                reason: Reason::SufficientCtxResident,
                precondition: Precondition::None,
            }]
        );
    }


    #[test]
    fn unknown_model_fast_fail_1276() {
        let f = Facts {
            catalog: Some(vec![
                CatalogFact { model_key: "qwen3-4b-instruct".into(), size_bytes: Some(GB) },
                CatalogFact { model_key: "devstral".into(), size_bytes: Some(GB) },
            ]),
            ..Default::default()
        };
        let plan = plan_acquire(&[placement("qwen3-4b", 8_000)], &f, additive_auto(), &no_est());
        assert_eq!(
            plan.actions,
            vec![PlannedAction {
                action: Action::Block { model_key: "qwen3-4b".into(), resident_identifier: None },
                reason: Reason::UnknownModelKey { nearest: vec!["qwen3-4b-instruct".into()] },
                precondition: Precondition::None,
            }]
        );
    }

    #[test]
    fn nearest_model_keys_are_alphabetical_and_capped_at_three_2696() {
        // Four matches, listed out of order: a single one would hide a missing sort or cap. Why: #2696.
        let f = Facts {
            catalog: Some(vec![
                CatalogFact { model_key: "qwen3-4b-z".into(), size_bytes: Some(GB) },
                CatalogFact { model_key: "qwen3-4b-m".into(), size_bytes: Some(GB) },
                CatalogFact { model_key: "qwen3-4b-b".into(), size_bytes: Some(GB) },
                CatalogFact { model_key: "qwen3-4b-a".into(), size_bytes: Some(GB) },
                CatalogFact { model_key: "devstral".into(), size_bytes: Some(GB) },
            ]),
            ..Default::default()
        };
        let plan = plan_acquire(&[placement("qwen3-4b", 8_000)], &f, additive_auto(), &no_est());

        let nearest = match plan.actions.as_slice() {
            [PlannedAction { reason: Reason::UnknownModelKey { nearest }, .. }] => nearest.clone(),
            other => panic!("expected exactly one UnknownModelKey Block: {other:?}"),
        };

        // `devstral` is the entry that does not match.
        assert_eq!(
            nearest.len(),
            3,
            "four keys match; truncate(3) must drop exactly one: {nearest:?}"
        );

        assert_eq!(
            nearest,
            vec!["qwen3-4b-a".to_string(), "qwen3-4b-b".to_string(), "qwen3-4b-m".to_string()],
            "nearest-match hints are alphabetical, capped at 3 — \"qwen3-4b-z\" is the correct \
             drop, not an artifact of catalog insertion order: {nearest:?}"
        );
    }

    #[test]
    fn catalog_unavailable_lenient() {
        let f = Facts { catalog: None, ..Default::default() };
        let plan = plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &no_est());
        assert_eq!(plan.actions, vec![load_action("m", 8_000)]);
    }


    #[test]
    fn utility_same_contract_1280() {
        let f = facts(vec![resident("darkmux:primary", "primary", 32_000, None)]);
        let desired =
            vec![placement_seat("primary", 32_000, "primary"), placement_seat("util", 68_000, "utility")];
        let plan = plan_acquire(&desired, &f, additive_auto(), &no_est());
        assert_eq!(
            plan.actions,
            vec![
                PlannedAction {
                    action: Action::Reuse {
                        identifier: "darkmux:primary".into(),
                        resident_ctx: 32_000,
                        min_ctx: 32_000,
                    },
                    reason: Reason::SufficientCtxResident,
                    precondition: Precondition::None,
                },
                load_action("util", 68_000),
            ]
        );
    }

    #[test]
    fn utility_reconcile_jit_default_ctx() {
        // Why: #1135.
        let f = facts(vec![resident("darkmux:util", "util", 4_096, None)]);
        let desired =
            vec![placement_seat("primary", 32_000, "primary"), placement_seat("util", 68_000, "utility")];
        let plan = plan_acquire(&desired, &f, additive_auto(), &no_est());
        assert_eq!(
            plan.actions,
            vec![
                reconcile_unload_action("darkmux:util", 4_096),
                load_action("primary", 32_000),
                reconcile_load_action("util", 68_000),
            ]
        );
    }


    #[test]
    fn exclusive_scope_pass1_unloads() {
        let f = facts(vec![resident("darkmux:old", "old", 8_000, None)]);
        let plan = plan_acquire(
            &[placement("new", 8_000)],
            &f,
            opts(CallerIntent::OperatorExplicit, AcquireScope::Exclusive),
            &no_est(),
        );
        assert_eq!(
            plan.actions,
            vec![
                PlannedAction {
                    action: Action::Unload {
                        target: OwnedTarget::claim("darkmux:old", None).unwrap(),
                    },
                    reason: Reason::NoLongerDesired,
                    precondition: Precondition::ResidentPresent {
                        identifier: "darkmux:old".into(),
                        at_ctx: Some(8_000),
                    },
                },
                load_action("new", 8_000),
            ]
        );
    }

    #[test]
    fn additive_scope_leaves_others() {
        let f = facts(vec![resident("darkmux:old", "old", 8_000, None)]);
        let plan = plan_acquire(&[placement("new", 8_000)], &f, additive_auto(), &no_est());
        assert_eq!(plan.actions, vec![load_action("new", 8_000)]);
    }

    #[test]
    fn user_state_respected_provenance() {
        let f = facts(vec![resident("their-model", "their-model", 8_000, None)]);
        let plan = plan_acquire(
            &[placement("new", 8_000)],
            &f,
            opts(CallerIntent::OperatorExplicit, AcquireScope::Exclusive),
            &no_est(),
        );
        assert_eq!(plan.user_state_respected, vec!["their-model".to_string()]);
        assert_eq!(plan.actions, vec![load_action("new", 8_000)]);
    }

    fn util_facts(residents: Vec<ResidentFact>) -> Facts {
        Facts { residents, utility_binding: Some("darkmux:util-4b".into()), ..Default::default() }
    }

    fn unloaded_ids(plan: &Plan) -> Vec<String> {
        plan.actions
            .iter()
            .filter_map(|a| match &a.action {
                Action::Unload { target } => Some(target.identifier().to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn exclusive_dispatch_not_naming_the_utility_keeps_it() {
        // Why: #3008.
        let f = util_facts(vec![
            resident("darkmux:util-4b", "util-4b", 68_000, None),
            resident("darkmux:old", "old", 8_000, None),
        ]);
        let plan = plan_acquire(
            &[placement("new", 8_000)],
            &f,
            opts(CallerIntent::OperatorExplicit, AcquireScope::Exclusive),
            &no_est(),
        );
        assert_eq!(unloaded_ids(&plan), vec!["darkmux:old".to_string()]);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    }

    #[test]
    fn exclusive_unbound_utility_is_still_unloaded() {
        // The hold is the binding's, not a name pattern.
        let f = Facts {
            residents: vec![resident("darkmux:util-4b", "util-4b", 68_000, None)],
            ..Default::default()
        };
        let plan = plan_acquire(
            &[placement("new", 8_000)],
            &f,
            opts(CallerIntent::OperatorExplicit, AcquireScope::Exclusive),
            &no_est(),
        );
        assert_eq!(unloaded_ids(&plan), vec!["darkmux:util-4b".to_string()]);
    }

    #[test]
    fn budget_arm_never_evicts_the_utility_and_names_it_when_that_blocks_a_load() {
        // 20 GB held and 15 GB wanted, under 30 GB.
        let f = Facts {
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..util_facts(vec![resident("darkmux:util-4b", "util-4b", 68_000, Some(20 * GB))])
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 15 * GB)]));
        assert!(unloaded_ids(&plan).is_empty(), "{:?}", plan.actions);
        assert!(matches!(
            plan.actions.as_slice(),
            [PlannedAction {
                action: Action::Block { resident_identifier: Some(blocking), .. },
                reason: Reason::UtilityHeldResident { identifier, held_bytes, over_bytes, .. },
                ..
            }] if identifier == "darkmux:util-4b" && blocking == identifier && *held_bytes == 20 * GB && *over_bytes == 5 * GB
        ), "{:?}", plan.actions);
        let text = plan.actions[0].reason.to_string();
        assert!(text.contains("darkmux:util-4b") && text.contains("exceeds"), "{text}");
        assert!(text.contains("smaller `internal.utility`") && text.contains("only until"), "{text}");
    }

    #[test]
    fn budget_arm_still_refuses_plainly_when_the_utility_is_not_the_cause() {
        // The load alone is over the budget.
        let f = Facts {
            budget: Budget { max_darkmux_bytes: Some(10 * GB) },
            ..util_facts(vec![resident("darkmux:util-4b", "util-4b", 68_000, Some(2 * GB))])
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 15 * GB)]));
        assert!(matches!(
            plan.actions.as_slice(),
            [PlannedAction { reason: Reason::BudgetRefuse { .. }, .. }]
        ), "{:?}", plan.actions);
    }

    #[test]
    fn budget_arm_evicts_a_sibling_but_not_the_utility() {
        let f = Facts {
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..util_facts(vec![
                resident("darkmux:util-4b", "util-4b", 68_000, Some(5 * GB)),
                resident("darkmux:idle", "idle", 8_000, Some(20 * GB)),
            ])
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 15 * GB)]));
        assert_eq!(unloaded_ids(&plan), vec!["darkmux:idle".to_string()]);
    }

    #[test]
    fn budget_arm_counts_loads_cumulatively_and_blames_the_utility() {
        // 30 GB budget, 10 GB held, two 15 GB loads: each fits, but not both.
        let f = Facts {
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..util_facts(vec![resident("darkmux:util-4b", "util-4b", 68_000, Some(10 * GB))])
        };
        let plan = plan_acquire(
            &[placement("a", 8_000), placement("b", 8_000)],
            &f,
            additive_auto(),
            &est_map(&[("a", 15 * GB), ("b", 15 * GB)]),
        );
        assert!(unloaded_ids(&plan).is_empty(), "{:?}", plan.actions);
        assert!(matches!(
            plan.actions.as_slice(),
            [
                PlannedAction { action: Action::Block { model_key, .. }, reason: Reason::UtilityHeldResident { .. }, .. },
                PlannedAction { action: Action::Load { .. }, .. },
            ] if model_key == "b"
        ), "{:?}", plan.actions);
    }

    fn pool_10gb() -> Pools {
        BTreeMap::from([(
            PoolId("unified".into()),
            PoolFact { capacity_bytes: 32 * GB, available_bytes: 10 * GB },
        )])
    }

    #[test]
    fn pool_arm_never_evicts_the_utility_and_never_blocks_on_its_account() {
        // The utility's bytes would have closed this gap.
        let f = Facts {
            pools: pool_10gb(),
            ..util_facts(vec![resident("darkmux:util-4b", "util-4b", 68_000, Some(12 * GB))])
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 15 * GB)]));
        assert_eq!(plan.actions, vec![load_action("m", 8_000)]);
    }

    #[test]
    fn pool_arm_leaves_a_shortfall_the_utility_would_not_close_to_the_executor() {
        // 10 GB free and a 12 GB utility cannot hold 30 GB.
        let f = Facts {
            pools: pool_10gb(),
            ..util_facts(vec![resident("darkmux:util-4b", "util-4b", 68_000, Some(12 * GB))])
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 30 * GB)]));
        assert_eq!(plan.actions, vec![load_action("m", 8_000)]);
    }

    #[test]
    fn utility_wrong_ctx_reconcile_still_reloads_under_the_hold() {
        let f = util_facts(vec![resident("darkmux:util-4b", "util-4b", 4_096, None)]);
        let plan = plan_acquire(
            &[placement_seat("util-4b", 68_000, "utility")],
            &f,
            opts(CallerIntent::Auto, AcquireScope::Exclusive),
            &no_est(),
        );
        assert_eq!(
            plan.actions,
            vec![
                reconcile_unload_action("darkmux:util-4b", 4_096),
                reconcile_load_action("util-4b", 68_000),
            ]
        );
    }

    #[test]
    fn release_of_the_utility_seat_keeps_the_utility() {
        let f = util_facts(vec![
            resident("darkmux:util-4b", "util-4b", 68_000, None),
            resident("darkmux:other", "other", 8_000, None),
        ]);
        let releasing = [placement_seat("util-4b", 68_000, "utility"), placement_seat("other", 8_000, "other")];
        let plan = plan_release(&releasing, &[], &f);
        assert_eq!(unloaded_ids(&plan), vec!["darkmux:other".to_string()]);
    }


    #[test]
    fn pinned_resident_survives_exclusive_pass1_1487() {
        let f = facts(vec![resident("darkmux:busy", "busy", 8_000, None)]);
        let excl = opts(CallerIntent::OperatorExplicit, AcquireScope::Exclusive);

        let unpinned = plan_acquire(&[placement("new", 8_000)], &f, excl.clone(), &no_est());
        assert!(
            unpinned.actions.iter().any(|a| matches!(
                &a.action,
                Action::Unload { target } if target.identifier() == "darkmux:busy"
            )),
            "sanity: without a pin the orphan unloads — got {:?}",
            unpinned.actions
        );

        let pinned = opts_pinned(
            CallerIntent::OperatorExplicit,
            AcquireScope::Exclusive,
            &["darkmux:busy"],
        );
        let plan = plan_acquire(&[placement("new", 8_000)], &f, pinned, &no_est());
        assert_eq!(
            plan.actions,
            vec![load_action("new", 8_000)],
            "a pinned resident must never be pass-1 unloaded"
        );
    }

    #[test]
    fn pinned_non_resident_identifier_is_noop_1487() {
        // A lease can outlive its model.
        let f = Facts::default();
        let pinned = opts_pinned(CallerIntent::Auto, AcquireScope::Exclusive, &["darkmux:ghost"]);
        let plan = plan_acquire(&[placement("m", 8_000)], &f, pinned, &no_est());
        assert_eq!(plan.actions, vec![load_action("m", 8_000)]);
        assert!(plan.user_state_respected.is_empty());
    }

    #[test]
    fn pinned_resident_blocks_budget_load_never_evicted_1487() {
        // Unpinned, this resident is evicted and the load proceeds.
        let f = Facts {
            residents: vec![resident("darkmux:busy", "busy", 8_000, Some(20 * GB))],
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };

        let unpinned = plan_acquire(
            &[placement("m", 8_000)],
            &f,
            additive_auto(),
            &est_map(&[("m", 15 * GB)]),
        );
        assert!(
            matches!(unpinned.actions[0].action, Action::Unload { .. }),
            "sanity: without a pin the idle resident evicts and the load fits — got {:?}",
            unpinned.actions
        );

        let pinned = opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["darkmux:busy"]);
        let plan = plan_acquire(&[placement("m", 8_000)], &f, pinned, &est_map(&[("m", 15 * GB)]));
        assert_eq!(
            plan.actions,
            vec![PlannedAction {
                action: Action::Block { model_key: "m".into(), resident_identifier: None },
                reason: Reason::BudgetRefuse { est_bytes: 15 * GB, budget_bytes: 30 * GB },
                precondition: Precondition::None,
            }],
            "the pinned resident must count as occupied, refusing the load honestly"
        );
        assert!(
            plan.actions.iter().all(|a| !matches!(
                &a.action,
                Action::Unload { target } if target.identifier() == "darkmux:busy"
            )),
            "the pinned model must never be the evicted one"
        );
    }


    #[test]
    fn reconcile_arm_never_unloads_a_pinned_same_process_resident_2669() {
        // Unpinned, this reconciles.
        let f = facts(vec![resident("darkmux:m", "m", 32_000, None)]);

        let unpinned = plan_acquire(&[placement("m", 68_000)], &f, additive_auto(), &no_est());
        assert!(
            unpinned.actions.iter().any(|a| matches!(
                &a.action,
                Action::Unload { target } if target.identifier() == "darkmux:m"
            )),
            "sanity: without a pin the stale reconciles (unloads) — got {:?}",
            unpinned.actions
        );

        let pinned = opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["darkmux:m"]);
        let plan = plan_acquire(&[placement("m", 68_000)], &f, pinned, &no_est());
        assert_eq!(
            plan,
            Plan {
                actions: vec![PlannedAction {
                    action: Action::Block {
                        model_key: "m".into(),
                        resident_identifier: Some("darkmux:m".into()),
                    },
                    reason: Reason::ClaimedResidentInsufficientCtx {
                        identifier: "darkmux:m".into(),
                        resident_ctx: 32_000,
                        min_ctx: 68_000,
                        clearable: true, // origin: opts.pinned (external) — #2672
                    },
                    precondition: Precondition::None,
                }],
                ..Default::default()
            },
            "a pinned resident must never be unloaded by the Reconcile arm either"
        );
        assert!(
            plan.actions.iter().all(|a| !matches!(&a.action, Action::Unload { .. })),
            "no Unload of any kind may appear when the stale is pinned: {:?}",
            plan.actions
        );
    }

    /// The alias differs from the stale identifier, so checking the placement's own identifier would miss the pin.
    #[test]
    fn reconcile_arm_checks_the_stale_identifier_not_the_placements_own_2672() {
        let f = facts(vec![resident("darkmux:m", "m", 32_000, None)]);
        let pinned = opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["darkmux:m"]);
        let aliased_placement =
            Placement { model_key: "m".into(), identifier: "custom-alias".into(), min_ctx: 68_000, seat: "test".into() };

        let plan = plan_acquire(&[aliased_placement], &f, pinned, &no_est());

        assert!(
            plan.actions.iter().all(|a| !matches!(&a.action, Action::Unload { .. })),
            "the pinned resident must never be unloaded just because the placement wanting it \
             uses a DIFFERENT identifier: {:?}",
            plan.actions
        );
        assert!(
            matches!(
                &plan.actions.first(),
                Some(PlannedAction {
                    reason: Reason::ClaimedResidentInsufficientCtx { identifier, .. },
                    ..
                }) if identifier == "darkmux:m"
            ),
            "the Block must name the STALE resident's own identifier, not the placement's: {:?}",
            plan.actions
        );
    }

    #[test]
    fn pinned_alias_resident_is_claimed_when_a_placement_names_it_3073() {
        let f = facts(vec![resident("custom", "m", 20_000, None)]);
        let pinned = opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["custom"]);
        let aliased =
            Placement { model_key: "m".into(), identifier: "custom".into(), min_ctx: 32_768, seat: "test".into() };

        let plan = plan_acquire(&[aliased], &f, pinned, &no_est());

        assert!(
            plan.actions.iter().all(|a| !matches!(&a.action, Action::Unload { .. })),
            "a leased alias must never be unloaded: {:?}",
            plan.actions
        );
        assert!(
            matches!(
                plan.actions.first(),
                Some(PlannedAction {
                    reason: Reason::ClaimedResidentInsufficientCtx { identifier, .. },
                    ..
                }) if identifier == "custom"
            ),
            "{:?}",
            plan.actions
        );
    }

    #[test]
    fn pinned_alias_nobody_names_stays_unclaimed_3073() {
        let f = facts(vec![resident("custom", "other", 20_000, None)]);
        let pinned = opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["custom"]);
        let plan = plan_acquire(&[placement("m", 32_768)], &f, pinned, &no_est());
        assert_eq!(plan.actions, vec![load_action("m", 32_768)]);
    }

    #[test]
    fn reconcile_arm_still_reconciles_once_unclaimed_2669() {
        let f = facts(vec![resident("darkmux:m", "m", 32_000, None)]);
        let plan = plan_acquire(&[placement("m", 68_000)], &f, additive_auto(), &no_est());
        assert_eq!(
            plan.actions,
            vec![reconcile_unload_action("darkmux:m", 32_000), reconcile_load_action("m", 68_000)],
            "an unclaimed stale resident must still reconcile — the #2669 guard is not a \
             blanket refusal: {:?}",
            plan.actions
        );
    }

    #[test]
    fn reconcile_arm_blocks_a_resident_claimed_earlier_in_the_same_plan_2669() {
        // Both placements see the same snapshot, so only the claim stops a second unload.
        let f = facts(vec![resident("darkmux:shared", "shared", 4_096, None)]);
        let desired = vec![placement("shared", 8_000), placement("shared", 68_000)];
        let plan = plan_acquire(&desired, &f, additive_auto(), &no_est());

        let unloads: Vec<_> = plan
            .actions
            .iter()
            .filter(|a| matches!(&a.action, Action::Unload { .. }))
            .collect();
        assert_eq!(
            unloads.len(),
            1,
            "the stale resident is unloaded at most once, never per-collision: {:?}",
            plan.actions
        );
        assert!(
            plan.actions
                .iter()
                .any(|a| matches!(a, PlannedAction { reason: Reason::InsufficientCtx, .. })),
            "the FIRST placement's reconcile survives: {:?}",
            plan.actions
        );
        // The surviving reconcile is still planned, after the refusal. Why: #2674.
        let refusal = plan.actions.first().expect("two decisions");
        assert_eq!(
            refusal,
            &PlannedAction {
                action: Action::Block {
                    model_key: "shared".into(),
                    resident_identifier: Some("darkmux:shared".into()),
                },
                reason: Reason::ClaimedResidentInsufficientCtx {
                    identifier: "darkmux:shared".into(),
                    resident_ctx: 4_096,
                    min_ctx: 68_000,
                    // A same-plan claim: no retry can clear it. Why: #2672.
                    clearable: false,
                },
                precondition: Precondition::None,
            },
            "the SECOND placement Blocks — its stale is already claimed by the first: {:?}",
            plan.actions
        );
    }

    fn sibling_wave(m_first: bool) -> Vec<Placement> {
        let m = placement("m", 32_000);
        let other = aliased("m", 32_000, "darkmux:other");
        if m_first { vec![m, other] } else { vec![other, m] }
    }

    fn assert_sibling_copy_kept(plan: &Plan) {
        let acts = &plan.actions;
        assert!(
            !acts.iter().any(|a| matches!(a.action, Action::Unload { .. } | Action::Block { .. })),
            "the sibling seat's copy is neither unloaded nor blocked on: {acts:?}"
        );
        assert!(
            acts.iter().any(|a| matches!(&a.action, Action::Load { identifier, .. } if identifier == "darkmux:m")
                && a.reason == Reason::OtherOwnedCopy { identifier: "darkmux:other".into() }),
            "this seat loads its own copy beside it: {acts:?}"
        );
        assert!(
            acts.iter().any(|a| matches!(&a.action, Action::Reuse { identifier, .. } if identifier == "darkmux:other")),
            "the sibling reuses its copy: {acts:?}"
        );
    }

    #[test]
    fn sibling_seats_copy_is_never_unloaded_whichever_seat_decides_first_3076() {
        let f = facts(vec![resident("darkmux:other", "m", 100_000, None)]);
        for m_first in [true, false] {
            let plan = plan_acquire(
                &sibling_wave(m_first),
                &f,
                opts(CallerIntent::Auto, AcquireScope::Exclusive),
                &no_est(),
            );
            assert_sibling_copy_kept(&plan);
        }
    }

    #[test]
    fn sibling_copy_beside_blocks_honestly_when_the_budget_cannot_hold_both_3076() {
        let f = Facts {
            residents: vec![resident("darkmux:other", "m", 100_000, Some(9 * GB))],
            budget: Budget { max_darkmux_bytes: Some(12 * GB) },
            ..Default::default()
        };
        for m_first in [true, false] {
            let plan = plan_acquire(
                &sibling_wave(m_first),
                &f,
                opts(CallerIntent::Auto, AcquireScope::Exclusive),
                &est_map(&[("m", 9 * GB)]),
            );
            assert!(
                !plan.actions.iter().any(|a| matches!(a.action, Action::Unload { .. })),
                "no sibling copy is unloaded to make room: {:?}",
                plan.actions
            );
            assert!(
                plan.actions.iter().any(|a| matches!(a.action, Action::Block { .. })
                    && matches!(a.reason, Reason::BudgetRefuse { .. } | Reason::BudgetEvict { .. })),
                "the load that does not fit is refused naming the budget: {:?}",
                plan.actions
            );
        }
    }

    #[test]
    fn unwanted_other_owned_copy_is_replaced_under_its_own_reason_3076() {
        // 100k is ample, so the reason must not blame the context.
        let f = facts(vec![resident("darkmux:other", "m", 100_000, None)]);
        let plan = plan_acquire(&[placement("m", 32_000)], &f, additive_auto(), &no_est());
        let reason = Reason::OtherOwnedCopy { identifier: "darkmux:other".into() };
        assert_eq!(plan.actions.len(), 2, "{:?}", plan.actions);
        assert!(plan.actions.iter().all(|a| a.reason == reason), "{:?}", plan.actions);
        assert!(matches!(plan.actions[0].action, Action::Unload { .. }));
        assert!(matches!(plan.actions[1].action, Action::Load { .. }));
    }

    #[test]
    fn empty_pinned_is_byte_identical_to_pre_1487() {
        // The `budget_auto_evicts_before_load_1243` fixture.
        let f = Facts {
            residents: vec![resident("darkmux:idle", "idle", 8_000, Some(20 * GB))],
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let plan = plan_acquire(
            &[placement("m", 8_000)],
            &f,
            AcquireOpts::new(CallerIntent::Auto, AcquireScope::Additive),
            &est_map(&[("m", 15 * GB)]),
        );
        assert_eq!(
            plan,
            Plan {
                actions: vec![
                    PlannedAction {
                        action: Action::Unload {
                            target: OwnedTarget::claim("darkmux:idle", None).unwrap(),
                        },
                        reason: Reason::BudgetEvict {
                            freeing_bytes: 20 * GB,
                            need_bytes: 15 * GB,
                            budget_bytes: 30 * GB,
                            eviction_order: EvictionOrder::HostReported,
                        },
                        precondition: Precondition::ResidentPresent {
                            identifier: "darkmux:idle".into(),
                            at_ctx: Some(8_000),
                        },
                    },
                    load_action("m", 8_000),
                ],
                ..Default::default()
            }
        );
    }


    #[test]
    fn budget_auto_evicts_before_load_1243() {
        let f = Facts {
            residents: vec![resident("darkmux:idle", "idle", 8_000, Some(20 * GB))],
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 15 * GB)]));
        assert_eq!(
            plan,
            Plan {
                actions: vec![
                    PlannedAction {
                        action: Action::Unload {
                            target: OwnedTarget::claim("darkmux:idle", None).unwrap(),
                        },
                        reason: Reason::BudgetEvict {
                            freeing_bytes: 20 * GB,
                            need_bytes: 15 * GB,
                            budget_bytes: 30 * GB,
                            eviction_order: EvictionOrder::HostReported,
                        },
                        precondition: Precondition::ResidentPresent {
                            identifier: "darkmux:idle".into(),
                            at_ctx: Some(8_000),
                        },
                    },
                    load_action("m", 8_000),
                ],
                ..Default::default()
            }
        );
    }

    #[test]
    fn budget_arm_never_evicts_without_a_surviving_load() {
        let f = Facts {
            residents: vec![
                resident("darkmux:idle", "idle", 8_000, Some(20 * GB)),
                resident("darkmux:kept", "kept", 32_000, Some(GB)),
            ],
            budget: Budget { max_darkmux_bytes: Some(15 * GB) },
            ..Default::default()
        };
        // "unpriced" has no estimate (counts 0); "empty" is priced at 0.
        let est = est_map(&[("huge", 16 * GB), ("empty", 0)]);
        let cases: [(&str, Vec<Placement>); 5] = [
            ("nothing desired", vec![]),
            ("reuse only", vec![placement("kept", 8_000)]),
            ("only load refused flat", vec![placement("huge", 8_000)]),
            ("only load unpriced", vec![placement("unpriced", 8_000)]),
            ("only load zero-sized", vec![placement("empty", 8_000)]),
        ];
        for (label, desired) in cases {
            for intent in [CallerIntent::Auto, CallerIntent::OperatorExplicit] {
                let plan = plan_acquire(&desired, &f, opts(intent, AcquireScope::Additive), &est);
                assert!(
                    !plan.actions.iter().any(|a| matches!(a.action, Action::Unload { .. })),
                    "{label}/{intent:?}: evicted toward no pending load: {plan:?}"
                );
                assert!(
                    !plan.warnings.iter().any(|w| matches!(w, Warning::BudgetExceededOperatorOverride { .. })),
                    "{label}/{intent:?}: override warning with nothing loading: {plan:?}"
                );
            }
        }
        // With a real pending load, the same base evicts.
        let plan = plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 5 * GB)]));
        assert!(plan.actions.iter().any(|a| matches!(a.action, Action::Unload { .. })), "{plan:?}");
    }

    #[test]
    fn budget_eviction_stops_once_the_load_fits_exactly() {
        // After one eviction the load fits exactly: separates `>=` from `>` in the stop condition.
        let f = Facts {
            residents: vec![
                resident("darkmux:idle1", "idle1", 8_000, Some(10 * GB)),
                resident("darkmux:idle2", "idle2", 8_000, Some(10 * GB)),
            ],
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 20 * GB)]));
        let unloaded: Vec<&str> = plan
            .actions
            .iter()
            .filter_map(|a| match &a.action {
                Action::Unload { target } => Some(target.identifier()),
                Action::Load { .. } | Action::Reuse { .. } | Action::Block { .. } => None,
            })
            .collect();
        assert_eq!(unloaded, vec!["darkmux:idle1"]);
        assert_eq!(plan.actions.last().map(|a| &a.action), Some(&load_action("m", 8_000).action));
    }

    #[test]
    fn budget_operator_override_warns_1243() {
        let f = Facts {
            residents: vec![resident("darkmux:idle", "idle", 8_000, Some(20 * GB))],
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let plan = plan_acquire(
            &[placement("m", 8_000)],
            &f,
            opts(CallerIntent::OperatorExplicit, AcquireScope::Additive),
            &est_map(&[("m", 15 * GB)]),
        );
        assert_eq!(plan.actions, vec![load_action("m", 8_000)]);
        assert_eq!(
            plan.warnings,
            vec![Warning::BudgetExceededOperatorOverride {
                est_new_bytes: 15 * GB,
                darkmux_resident_bytes: 20 * GB,
                budget_bytes: 30 * GB,
            }]
        );
    }

    #[test]
    fn budget_refuse_model_bigger_than_budget() {
        let f = Facts {
            budget: Budget { max_darkmux_bytes: Some(8 * GB) },
            ..Default::default()
        };
        let expected = Plan {
            actions: vec![PlannedAction {
                action: Action::Block { model_key: "m".into(), resident_identifier: None },
                reason: Reason::BudgetRefuse { est_bytes: 22 * GB, budget_bytes: 8 * GB },
                precondition: Precondition::None,
            }],
            ..Default::default()
        };
        for intent in [CallerIntent::Auto, CallerIntent::OperatorExplicit] {
            let plan = plan_acquire(
                &[placement("m", 8_000)],
                &f,
                opts(intent, AcquireScope::Additive),
                &est_map(&[("m", 22 * GB)]),
            );
            assert_eq!(plan, expected, "refused under {intent:?}");
        }
    }

    #[test]
    fn budget_refused_reconcile_keeps_stale_resident() {
        let f = Facts {
            residents: vec![resident("darkmux:m", "m", 4_096, Some(6 * GB))],
            budget: Budget { max_darkmux_bytes: Some(8 * GB) },
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 32_000)], &f, additive_auto(), &est_map(&[("m", 22 * GB)]));
        assert_eq!(
            plan.actions,
            vec![PlannedAction {
                action: Action::Block { model_key: "m".into(), resident_identifier: None },
                reason: Reason::BudgetRefuse { est_bytes: 22 * GB, budget_bytes: 8 * GB },
                precondition: Precondition::None,
            }],
            "no Unload may accompany a refused reconcile"
        );
    }

    #[test]
    fn budget_counts_only_darkmux_owned() {
        // 25 GB of user models, 4 GB of darkmux's and a 10 GB load, under a 30 GB budget.
        let f = Facts {
            residents: vec![
                resident("user-big", "user-big", 8_000, Some(25 * GB)),
                resident("darkmux:small", "small", 8_000, Some(4 * GB)),
            ],
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 10 * GB)]));
        assert_eq!(
            plan,
            Plan { actions: vec![load_action("m", 8_000)], ..Default::default() }
        );
    }

    #[test]
    fn budget_loads_that_fit_alone_both_survive() {
        let f = Facts {
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let plan = plan_acquire(
            &[placement("a", 8_000), placement("b", 8_000)],
            &f,
            additive_auto(),
            &est_map(&[("a", 20 * GB), ("b", 15 * GB)]),
        );
        assert_eq!(
            plan,
            Plan {
                actions: vec![load_action("a", 8_000), load_action("b", 8_000)],
                ..Default::default()
            }
        );
    }

    #[test]
    fn pool_headroom_evict_1140() {
        let pools: Pools = BTreeMap::from([(
            PoolId("unified".into()),
            PoolFact { capacity_bytes: 32 * GB, available_bytes: 10 * GB },
        )]);
        let f = Facts {
            residents: vec![resident("darkmux:idle", "idle", 8_000, Some(12 * GB))],
            pools,
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 15 * GB)]));
        assert_eq!(
            plan.actions,
            vec![
                PlannedAction {
                    action: Action::Unload {
                        target: OwnedTarget::claim("darkmux:idle", None).unwrap(),
                    },
                    reason: Reason::BudgetEvict {
                        freeing_bytes: 12 * GB,
                        need_bytes: 15 * GB,
                        budget_bytes: 10 * GB,
                        eviction_order: EvictionOrder::HostReported,
                    },
                    precondition: Precondition::ResidentPresent {
                        identifier: "darkmux:idle".into(),
                        at_ctx: Some(8_000),
                    },
                },
                load_action("m", 8_000),
            ]
        );
    }

    #[test]
    fn resident_bytes_unknown_degrades_loud() {
        let f = Facts {
            residents: vec![resident("darkmux:idle", "idle", 8_000, None)],
            budget: Budget { max_darkmux_bytes: Some(10 * GB) },
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 8 * GB)]));
        assert_eq!(
            plan,
            Plan {
                actions: vec![load_action("m", 8_000)],
                warnings: vec![Warning::ResidentBytesUnknown { identifier: "darkmux:idle".into() }],
                ..Default::default()
            }
        );
    }


    #[test]
    fn reconcile_free_precedes_fresh_load() {
        // A's 20 GB must not load before B's stale 30 GB is freed.
        let pools: Pools = BTreeMap::from([(
            PoolId("unified".into()),
            PoolFact { capacity_bytes: 64 * GB, available_bytes: 25 * GB },
        )]);
        let f = Facts {
            residents: vec![resident("darkmux:b", "b", 4_096, Some(30 * GB))],
            pools,
            ..Default::default()
        };
        let desired = vec![placement("a", 8_000), placement("b", 32_000)];
        let plan = plan_acquire(
            &desired,
            &f,
            additive_auto(),
            &est_map(&[("a", 20 * GB), ("b", 30 * GB)]),
        );
        assert_eq!(
            plan.actions,
            vec![
                reconcile_unload_action("darkmux:b", 4_096),
                load_action("a", 8_000),
                reconcile_load_action("b", 32_000),
            ],
            "every free precedes every load"
        );
    }

    #[test]
    fn free_phase_unloads_sort_by_host_reported_index_2696() {
        // The unloads come from two passes, so neither push order nor name order matches host order. Why: #2696.
        let f = facts(vec![
            resident("darkmux:b", "b", 4_096, None),     // host idx 0 — reconciled
            resident("darkmux:aaa", "aaa", 4_096, None), // host idx 1 — no longer desired
        ]);
        let plan = plan_acquire(
            &[placement("b", 32_000)],
            &f,
            opts(CallerIntent::OperatorExplicit, AcquireScope::Exclusive),
            &no_est(),
        );

        let unload_idents: Vec<&str> = plan
            .actions
            .iter()
            .filter_map(|a| match &a.action {
                Action::Unload { target } => Some(target.identifier()),
                _ => None,
            })
            .collect();
        assert_eq!(
            unload_idents.len(),
            2,
            "fixture must produce exactly two unloads to exercise the sort: {:?}",
            plan.actions
        );
        assert_ne!(
            unload_idents[0], unload_idents[1],
            "the two unloads must target distinct residents at distinct host indices: {:?}",
            plan.actions
        );

        assert_eq!(
            plan.actions,
            vec![
                reconcile_unload_action("darkmux:b", 4_096),
                PlannedAction {
                    action: Action::Unload {
                        target: OwnedTarget::claim("darkmux:aaa", None).unwrap(),
                    },
                    reason: Reason::NoLongerDesired,
                    precondition: Precondition::ResidentPresent {
                        identifier: "darkmux:aaa".into(),
                        at_ctx: Some(4_096),
                    },
                },
                reconcile_load_action("b", 32_000),
            ],
            "free-phase unloads sort by HOST-REPORTED resident index (0 before 1) \
             regardless of which arm produced each or which placement it traces to: {:?}",
            plan.actions
        );
    }


    #[test]
    fn release_dedup_1279() {
        let f = facts(vec![resident("darkmux:m", "m", 8_000, None)]);
        let releasing =
            vec![placement_seat("m", 8_000, "probe:a"), placement_seat("m", 8_000, "probe:b")];
        let plan = plan_release(&releasing, &[], &f);
        assert_eq!(
            plan,
            Plan {
                actions: vec![PlannedAction {
                    action: Action::Unload {
                        target: OwnedTarget::claim("darkmux:m", None).unwrap(),
                    },
                    reason: Reason::LastWanterReleased {
                        seats: vec!["probe:a".into(), "probe:b".into()],
                    },
                    precondition: Precondition::ResidentPresent {
                        identifier: "darkmux:m".into(),
                        at_ctx: Some(8_000),
                    },
                }],
                ..Default::default()
            }
        );
    }

    #[test]
    fn release_refcount_still_wanted() {
        let f = facts(vec![resident("darkmux:m", "m", 8_000, None)]);
        let plan = plan_release(
            &[placement_seat("m", 8_000, "probe")],
            &[placement_seat("m", 8_000, "judge")],
            &f,
        );
        assert_eq!(plan, Plan::default());
    }

    #[test]
    fn release_not_resident_is_silent() {
        let plan = plan_release(&[placement("m", 8_000)], &[], &facts(vec![]));
        assert_eq!(plan, Plan::default());
    }

    #[test]
    fn release_respects_alias_namespace_guard() {
        // Why: #3952.
        let f = facts(vec![resident("custom", "m", 8_000, None)]);
        let plan = plan_release(&[aliased("m", 8_000, "custom")], &[], &f);
        assert_eq!(plan, Plan::default());
    }


    #[test]
    fn plan_total_equality_determinism() {
        let f = Facts {
            residents: vec![
                resident("darkmux:idle", "idle", 8_000, Some(20 * GB)),
                resident("user-thing", "user-thing", 8_000, Some(5 * GB)),
                resident("darkmux:reused", "reused", 32_000, Some(3 * GB)),
            ],
            catalog: Some(vec![CatalogFact { model_key: "m".into(), size_bytes: Some(GB) }]),
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let desired = vec![placement("reused", 16_000), placement("m", 8_000)];
        let est = est_map(&[("m", 15 * GB)]);
        let a = plan_acquire(&desired, &f, additive_auto(), &est);
        let b = plan_acquire(&desired.clone(), &f.clone(), additive_auto(), &est);
        assert_eq!(a, b);
    }

    #[test]
    fn frees_always_precede_loads() {
        let assert_two_pass = |plan: &Plan, label: &str| {
            let first_load = plan.actions.iter().position(|a| matches!(a.action, Action::Load { .. }));
            let last_unload =
                plan.actions.iter().rposition(|a| matches!(a.action, Action::Unload { .. }));
            if let (Some(load), Some(unload)) = (first_load, last_unload) {
                assert!(
                    unload < load,
                    "{label}: an Unload follows a Load — the free phase leaked into the load phase"
                );
            }
        };
        for (plan, label) in &battery() {
            assert_two_pass(plan, label);
        }
        for (plan, label) in &blocking_battery() {
            assert_two_pass(plan, label);
        }
    }

    #[test]
    fn no_mutation_precedes_a_refusal() {
        // Execution stops at the first Block, so an earlier change would stay on a plan that failed. Why: #2674.
        for (plan, label) in &blocking_battery() {
            assert!(
                plan.actions.iter().any(|a| matches!(a.action, Action::Block { .. })),
                "{label}: blocking fixture produced no Block: {:?}",
                plan.actions
            );
            assert!(
                plan.actions.iter().any(|a| a.action.is_mutating()),
                "{label}: blocking fixture produced no mutating action, so it cannot \
                 demonstrate refuse-fast: {:?}",
                plan.actions
            );
        }
        for (plan, label) in battery().iter().chain(blocking_battery().iter()) {
            let first_block =
                plan.actions.iter().position(|a| matches!(a.action, Action::Block { .. }));
            let Some(first_block) = first_block else { continue };
            for (i, pa) in plan.actions.iter().enumerate().take(first_block) {
                assert!(
                    !pa.action.is_mutating(),
                    "{label}: mutating action at index {i} precedes the refusal at index \
                     {first_block} — executing this plan commits {:?} to the host and THEN \
                     fails (orphaned residency, #2674): {:?}",
                    pa.action,
                    plan.actions
                );
            }
        }
    }

    #[test]
    fn a_blocked_plan_still_records_what_it_would_have_done() {
        // Reordered, not pruned: the plan stays a full record of what was decided. Why: #2674.
        let plan = plan_acquire(
            &[placement("a", 32_000), placement("b", 32_000)],
            &facts(vec![
                resident("darkmux:a", "a", 4_096, None),
                resident("darkmux:b", "b", 4_096, None),
            ]),
            opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["darkmux:b"]),
            &no_est(),
        );
        assert!(
            matches!(plan.actions[0].action, Action::Block { .. }),
            "the refusal leads: {:?}",
            plan.actions
        );
        assert_eq!(
            plan.actions[1..].to_vec(),
            vec![reconcile_unload_action("darkmux:a", 4_096), reconcile_load_action("a", 32_000)],
            "placement a's reconcile is still RECORDED after the refusal: {:?}",
            plan.actions
        );
    }

    #[test]
    fn refusals_keep_desired_input_order() {
        // The first refusal is the one reported, and its `clearable` decides whether a wave is retried. Why: #2672.
        let plan = plan_acquire(
            &[
                placement("shared", 8_000),
                placement("shared", 68_000),
                placement("pinned", 68_000),
            ],
            &facts(vec![
                resident("darkmux:shared", "shared", 4_096, None),
                resident("darkmux:pinned", "pinned", 4_096, None),
            ]),
            opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["darkmux:pinned"]),
            &no_est(),
        );

        let refusals: Vec<&Reason> = plan
            .actions
            .iter()
            .filter(|a| matches!(a.action, Action::Block { .. }))
            .map(|a| &a.reason)
            .collect();
        // The two must differ in `clearable`, or their order would show nothing.
        assert_eq!(refusals.len(), 2, "two placements refuse: {:?}", plan.actions);
        assert!(
            matches!(refusals[0], Reason::ClaimedResidentInsufficientCtx { clearable: false, .. })
                && matches!(
                    refusals[1],
                    Reason::ClaimedResidentInsufficientCtx { clearable: true, .. }
                ),
            "the fixture carries one of each `clearable`: {refusals:?}"
        );

        assert_eq!(
            plan.actions[0].reason,
            Reason::ClaimedResidentInsufficientCtx {
                identifier: "darkmux:shared".into(),
                resident_ctx: 4_096,
                min_ctx: 68_000,
                clearable: false,
            },
            "the plan LEADS with the refusal earliest in desired-input order — placement 1's \
             same-plan collision, not placement 2's externally-claimed resident: {:?}",
            plan.actions
        );
    }

    /// One row per reachable `Block` reason, each beside a mutation. Why: #2674.
    fn blocking_battery() -> Vec<(Plan, &'static str)> {
        vec![
            (
                // A pass-1 unload.
                plan_acquire(
                    &[placement("m", 68_000)],
                    &facts(vec![
                        resident("darkmux:orphan", "orphan", 8_000, None),
                        resident("darkmux:m", "m", 4_096, None),
                    ]),
                    opts_pinned(CallerIntent::Auto, AcquireScope::Exclusive, &["darkmux:m"]),
                    &no_est(),
                ),
                "exclusive pass-1 unload + claimed-resident Block",
            ),
            (
                // A whole reconcile, then a resident another command claims.
                plan_acquire(
                    &[placement("a", 68_000), placement("b", 68_000)],
                    &facts(vec![
                        resident("darkmux:a", "a", 4_096, None),
                        resident("darkmux:b", "b", 4_096, None),
                    ]),
                    opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["darkmux:b"]),
                    &no_est(),
                ),
                "earlier reconcile + claimed-resident Block",
            ),
            (
                // A same-plan collision: `clearable: false`.
                plan_acquire(
                    &[placement("shared", 8_000), placement("shared", 68_000)],
                    &facts(vec![resident("darkmux:shared", "shared", 4_096, None)]),
                    additive_auto(),
                    &no_est(),
                ),
                "same-plan collision Block",
            ),
            (
                // Both values of `clearable`: a same-plan collision, then an external pin.
                plan_acquire(
                    &[
                        placement("shared", 8_000),
                        placement("shared", 68_000),
                        placement("pinned", 68_000),
                    ],
                    &facts(vec![
                        resident("darkmux:shared", "shared", 4_096, None),
                        resident("darkmux:pinned", "pinned", 4_096, None),
                    ]),
                    opts_pinned(CallerIntent::Auto, AcquireScope::Additive, &["darkmux:pinned"]),
                    &no_est(),
                ),
                "same-plan collision + externally-claimed Block (mixed clearable)",
            ),
            (
                // A fresh load, then an unknown model key.
                plan_acquire(
                    &[placement("known", 8_000), placement("absent", 8_000)],
                    &Facts {
                        catalog: Some(vec![CatalogFact {
                            model_key: "known".into(),
                            size_bytes: None,
                        }]),
                        ..Default::default()
                    },
                    additive_auto(),
                    &no_est(),
                ),
                "fresh load + unknown-model-key Block",
            ),
            (
                // A budget eviction, then a refusal over budget.
                plan_acquire(
                    &[placement("fits", 8_000), placement("huge", 8_000)],
                    &Facts {
                        residents: vec![resident("darkmux:idle", "idle", 8_000, Some(20 * GB))],
                        budget: Budget { max_darkmux_bytes: Some(30 * GB) },
                        ..Default::default()
                    },
                    additive_auto(),
                    &est_map(&[("fits", 10 * GB), ("huge", 90 * GB)]),
                ),
                "budget eviction + over-budget Block",
            ),
            (
                // A pool eviction, then a user's copy with no room beside it.
                plan_acquire(
                    &[placement("dup", 8_000)],
                    &Facts {
                        residents: vec![
                            resident("darkmux:idle", "idle", 8_000, Some(GB)),
                            resident("dup-manual", "dup", 16_000, Some(40 * GB)),
                        ],
                        pools: BTreeMap::from([(
                            PoolId("unified".into()),
                            PoolFact { capacity_bytes: 64 * GB, available_bytes: 2 * GB },
                        )]),
                        ..Default::default()
                    },
                    additive_auto(),
                    &est_map(&[("dup", 15 * GB)]),
                ),
                "pool eviction + foreign-duplicate no-capacity Block",
            ),
        ]
    }

    #[test]
    fn mutating_actions_always_carry_preconditions() {
        for (plan, label) in &battery() {
            assert!(
                plan.actions.iter().any(|a| a.action.is_mutating()),
                "{label}: fixture must actually produce a mutating action"
            );
            for pa in &plan.actions {
                if pa.action.is_mutating() {
                    assert_ne!(
                        pa.precondition,
                        Precondition::None,
                        "{label}: mutating action without a precondition: {pa:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn exact_fit_boundaries_proceed() {
        // Separates `>` from `>=` at the pool headroom and at the budget.
        let pools: Pools = BTreeMap::from([(
            PoolId("unified".into()),
            PoolFact { capacity_bytes: 32 * GB, available_bytes: 10 * GB },
        )]);
        let f = Facts {
            residents: vec![resident("m-manual", "m", 16_000, Some(22 * GB))],
            pools,
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 10 * GB)]));
        assert!(
            matches!(plan.actions[0].action, Action::Load { .. }),
            "exact pool fit behind a foreign duplicate must load alongside, got {:?}",
            plan.actions[0]
        );

        let f = Facts {
            budget: Budget { max_darkmux_bytes: Some(15 * GB) },
            ..Default::default()
        };
        let plan =
            plan_acquire(&[placement("m", 8_000)], &f, additive_auto(), &est_map(&[("m", 15 * GB)]));
        assert!(
            matches!(plan.actions[0].action, Action::Load { .. }),
            "estimate exactly equal to the budget must load, got {:?}",
            plan.actions[0]
        );
    }

    #[test]
    fn budget_post_eviction_refuse_with_unevictable_base() {
        // It fits the budget alone, but not beside a reused resident, which cannot be evicted.
        let f = Facts {
            residents: vec![resident("darkmux:pinned", "pinned", 16_000, Some(20 * GB))],
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let plan = plan_acquire(
            &[placement("pinned", 8_000), placement("fresh", 8_000)],
            &f,
            additive_auto(),
            &est_map(&[("fresh", 15 * GB)]),
        );
        assert!(
            plan.actions.iter().any(|a| matches!(a.action, Action::Reuse { .. })),
            "pinned reuse must survive the refusal, got {:?}",
            plan.actions
        );
        assert_eq!(
            plan.actions[0],
            PlannedAction {
                action: Action::Block { model_key: "fresh".into(), resident_identifier: None },
                reason: Reason::BudgetRefuse { est_bytes: 15 * GB, budget_bytes: 30 * GB },
                precondition: Precondition::None,
            }
        );
    }


    struct Swept {
        desired: Vec<Placement>,
        facts: Facts,
        opts: AcquireOpts,
        plan: Plan,
    }

    /// Chosen so the sweep reaches every `plan_acquire` branch, which the contract test below checks.
    fn sweep() -> Vec<Swept> {
        let own_a = [None, Some(4_096u64), Some(64_000)];
        let desired_sets: Vec<Vec<Placement>> = vec![
            vec![],
            vec![placement("a", 32_000)],
            vec![placement("a", 32_000), aliased("b", 32_000, "alias-b")],
            vec![placement("b", 8_000), placement("a", 32_000)],
            vec![placement("a", 32_000), placement_seat("a", 48_000, "second")],
            vec![placement("zzz", 8_000)],
            vec![placement("c", 8_000)],
        ];
        let catalog = Some(
            ["a", "b", "c", "idle", "x", "nosize"]
                .iter()
                .map(|k| CatalogFact { model_key: k.to_string(), size_bytes: Some(GB) })
                .collect::<Vec<_>>(),
        );
        let pools = |avail: u64| -> Pools {
            BTreeMap::from([(
                PoolId("unified".into()),
                PoolFact { capacity_bytes: 64 * GB, available_bytes: avail },
            )])
        };
        // "c" is deliberately unpriced: the LoadEstimateUnknown path.
        let est = est_map(&[("a", 10 * GB), ("b", 6 * GB), ("zzz", GB)]);
        let mut out = Vec::new();
        for own in own_a {
            for bits in 0u8..16 {
                let mut residents = Vec::new();
                if let Some(ctx) = own {
                    residents.push(resident("darkmux:a", "a", ctx, Some(10 * GB)));
                }
                if bits & 1 != 0 {
                    residents.push(resident("a-user", "a", 64_000, Some(12 * GB)));
                }
                if bits & 2 != 0 {
                    residents.push(resident("alias-b", "b", 4_096, Some(6 * GB)));
                }
                if bits & 4 != 0 {
                    residents.push(resident("darkmux:idle", "idle", 8_000, Some(20 * GB)));
                }
                if bits & 8 != 0 {
                    residents.push(resident("user-x", "x", 8_000, Some(5 * GB)));
                    residents.push(resident("darkmux:nosize", "nosize", 8_000, None));
                }
                for desired in &desired_sets {
                    for cat in [None, catalog.clone()] {
                        for budget in [None, Some(15 * GB), Some(40 * GB)] {
                            for pool in [Pools::new(), pools(5 * GB), pools(12 * GB)] {
                                let pins: [&[&str]; 4] = [&[], &["darkmux:a"], &["darkmux:idle"], &["user-x"]];
                                for (pinned, utility) in
                                    pins.into_iter().flat_map(|p| [None, Some("darkmux:idle")].map(move |u| (p, u)))
                                {
                                    for intent in [CallerIntent::Auto, CallerIntent::OperatorExplicit] {
                                        for scope in [AcquireScope::Exclusive, AcquireScope::Additive] {
                                            let facts = Facts {
                                                residents: residents.clone(),
                                                catalog: cat.clone(),
                                                pools: pool.clone(),
                                                budget: Budget { max_darkmux_bytes: budget },
                                                utility_binding: utility.map(str::to_string),
                                            };
                                            let opts = opts_pinned(intent, scope, pinned);
                                            let plan = plan_acquire(desired, &facts, opts.clone(), &est);
                                            out.push(Swept { desired: desired.clone(), facts, opts, plan });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// No wildcard, so a new variant must be placed.
    fn reason_label(r: &Reason) -> &'static str {
        match r {
            Reason::NoResident => "NoResident",
            Reason::SufficientCtxResident => "SufficientCtxResident",
            Reason::InsufficientCtx => "InsufficientCtx",
            Reason::OtherOwnedCopy { .. } => "OtherOwnedCopy",
            Reason::ForeignDuplicateLoadAlongside { .. } => "ForeignDuplicateLoadAlongside",
            Reason::ForeignDuplicateNoCapacity { .. } => "ForeignDuplicateNoCapacity",
            Reason::UnknownModelKey { .. } => "UnknownModelKey",
            Reason::NoLongerDesired => "NoLongerDesired",
            Reason::LastWanterReleased { .. } => "LastWanterReleased",
            Reason::BudgetEvict { .. } => "BudgetEvict",
            Reason::BudgetRefuse { .. } => "BudgetRefuse",
            Reason::ClaimedResidentInsufficientCtx { clearable: true, .. } => "ClaimedClearable",
            Reason::ClaimedResidentInsufficientCtx { clearable: false, .. } => "ClaimedSamePlan",
            Reason::UtilityHeldResident { .. } => "UtilityHeldResident",
        }
    }

    fn warning_label(w: &Warning) -> &'static str {
        match w {
            Warning::BudgetExceededOperatorOverride { .. } => "BudgetExceededOperatorOverride",
            Warning::ResidentBytesUnknown { .. } => "ResidentBytesUnknown",
            Warning::CtxDivergence { .. } => "CtxDivergence",
            Warning::ForeignDuplicateResident { .. } => "ForeignDuplicateResident",
            Warning::LoadEstimateUnknown { .. } => "LoadEstimateUnknown",
        }
    }

    #[test]
    fn namespace_contract_holds_on_every_swept_branch() {
        // Contract 4: darkmux changes or reuses only what it owns. Why: #1274.
        let swept = sweep();
        let mut reasons: BTreeSet<&str> = BTreeSet::new();
        let mut warnings: BTreeSet<&str> = BTreeSet::new();
        let mut budget_evict = false;
        let mut pool_evict = false;
        for Swept { desired, facts, opts, plan } in &swept {
            let ctx = || format!("desired={desired:?}\nfacts={facts:?}\nopts={opts:?}\nplan={plan:?}");
            let own_alias = |id: &str| desired.iter().any(|p| p.identifier == id);
            let ours = |id: &str| is_darkmux_owned(id) || own_alias(id);
            let resident_ids: BTreeSet<&str> =
                facts.residents.iter().map(|r| r.identifier.as_str()).collect();
            let live_pins: BTreeSet<&str> = opts
                .pinned
                .iter()
                .map(String::as_str)
                .filter(|id| is_darkmux_owned(id) && resident_ids.contains(id))
                .collect();
            let first_load = plan.actions.iter().position(|a| matches!(a.action, Action::Load { .. }));
            let last_block = plan.actions.iter().rposition(|a| matches!(a.action, Action::Block { .. }));
            for (i, pa) in plan.actions.iter().enumerate() {
                reasons.insert(reason_label(&pa.reason));
                if pa.action.is_mutating() {
                    assert_ne!(pa.precondition, Precondition::None, "mutation without precondition\n{}", ctx());
                    assert!(last_block.is_none_or(|b| b < i), "a mutation precedes a refusal\n{}", ctx());
                }
                match &pa.action {
                    Action::Unload { target } => {
                        let id = target.identifier();
                        assert!(ours(id), "unloads user state {id}\n{}", ctx());
                        assert!(resident_ids.contains(id), "phantom unload {id}\n{}", ctx());
                        assert!(!live_pins.contains(id), "unloads a live pin {id}\n{}", ctx());
                        assert!(first_load.is_none_or(|l| i < l), "an Unload follows a Load\n{}", ctx());
                        let held = facts.utility_binding.as_deref() == Some(id);
                        assert!(
                            !held || pa.reason == Reason::InsufficientCtx,
                            "releases the held utility binding {id} (only a ctx reconcile may unload it)\n{}",
                            ctx()
                        );
                        if let Reason::BudgetEvict { .. } = pa.reason {
                            if facts.budget.max_darkmux_bytes.is_some() { budget_evict = true } else { pool_evict = true }
                        }
                    }
                    Action::Load { model_key, identifier, .. } => {
                        assert!(
                            desired.iter().any(|p| p.identifier == *identifier && p.model_key == *model_key),
                            "loads something no placement asked for\n{}",
                            ctx()
                        );
                        assert!(ours(identifier), "loads under a foreign identifier\n{}", ctx());
                    }
                    Action::Reuse { identifier, .. } => {
                        assert!(ours(identifier), "reuses user state {identifier}\n{}", ctx());
                    }
                    Action::Block { .. } => {}
                }
            }
            for w in &plan.warnings {
                warnings.insert(warning_label(w));
            }
            let respected: BTreeSet<&str> = plan.user_state_respected.iter().map(String::as_str).collect();
            match opts.scope {
                AcquireScope::Additive => assert!(respected.is_empty(), "{}", ctx()),
                AcquireScope::Exclusive => {
                    for id in &resident_ids {
                        let expected = !ours(id);
                        assert_eq!(respected.contains(id), expected, "respected set for {id}\n{}", ctx());
                    }
                }
            }
        }
        for want in [
            "NoResident", "SufficientCtxResident", "InsufficientCtx", "ForeignDuplicateLoadAlongside",
            "ForeignDuplicateNoCapacity", "UnknownModelKey", "NoLongerDesired", "BudgetEvict",
            "BudgetRefuse", "ClaimedClearable", "ClaimedSamePlan",
        ] {
            assert!(reasons.contains(want), "sweep never produced {want}: {reasons:?}");
        }
        for want in [
            "BudgetExceededOperatorOverride", "ResidentBytesUnknown", "CtxDivergence",
            "ForeignDuplicateResident", "LoadEstimateUnknown",
        ] {
            assert!(warnings.contains(want), "sweep never produced {want}: {warnings:?}");
        }
        assert!(budget_evict && pool_evict, "both eviction arms reached");
    }

    #[test]
    fn pool_headroom_shortfall_without_a_foreign_duplicate_is_never_refused() {
        // The host's own refusal owns that shortfall: #1139.
        let f = Facts {
            pools: BTreeMap::from([(
                PoolId("unified".into()),
                PoolFact { capacity_bytes: 64 * GB, available_bytes: 12 * GB },
            )]),
            ..Default::default()
        };
        let desired = [placement("b", 8_000), placement("a", 8_000), placement("big", 8_000)];
        let est = est_map(&[("a", 10 * GB), ("b", 6 * GB), ("big", 20 * GB)]);
        let plan = plan_acquire(&desired, &f, additive_auto(), &est);
        assert_eq!(
            plan.actions,
            vec![load_action("b", 8_000), load_action("a", 8_000), load_action("big", 8_000)]
        );
    }

    fn battery() -> Vec<(Plan, &'static str)> {
        vec![
            (
                plan_acquire(
                    &[placement("m", 8_000)],
                    &Facts::default(),
                    additive_auto(),
                    &no_est(),
                ),
                "fresh load",
            ),
            (
                plan_acquire(
                    &[placement("m", 32_000)],
                    &facts(vec![resident("darkmux:m", "m", 4_096, None)]),
                    additive_auto(),
                    &no_est(),
                ),
                "reconcile pair",
            ),
            (
                plan_acquire(
                    &[placement("a", 8_000), placement("b", 32_000)],
                    &facts(vec![resident("darkmux:b", "b", 4_096, None)]),
                    additive_auto(),
                    &no_est(),
                ),
                "fresh load + reconcile pair",
            ),
            (
                plan_acquire(
                    &[placement("new", 8_000)],
                    &facts(vec![resident("darkmux:old", "old", 8_000, None)]),
                    opts(CallerIntent::OperatorExplicit, AcquireScope::Exclusive),
                    &no_est(),
                ),
                "exclusive pass-1 unload",
            ),
            (
                plan_acquire(
                    &[placement("m", 8_000)],
                    &Facts {
                        residents: vec![resident("darkmux:idle", "idle", 8_000, Some(20 * GB))],
                        budget: Budget { max_darkmux_bytes: Some(30 * GB) },
                        ..Default::default()
                    },
                    additive_auto(),
                    &est_map(&[("m", 15 * GB)]),
                ),
                "budget eviction",
            ),
            (
                plan_acquire(
                    &[placement("m", 32_000)],
                    &facts(vec![resident("m-manual", "m", 4_096, None)]),
                    additive_auto(),
                    &no_est(),
                ),
                "foreign-duplicate load-alongside",
            ),
            (
                plan_release(
                    &[placement("m", 8_000)],
                    &[],
                    &facts(vec![resident("darkmux:m", "m", 8_000, None)]),
                ),
                "release",
            ),
        ]
    }
}
