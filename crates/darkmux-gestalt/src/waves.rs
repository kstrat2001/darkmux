//! Packs placements into sets that fit in memory together, first-fit in input order: that order is the
//! operator's priority, which sorting by size would lose. Limits and refusals match the planner's. Why: #1289.

use crate::desired::Placement;
use crate::estimator::FootprintEstimator;
use crate::facts::Facts;
use crate::plan::{Reason, Warning};
use crate::planner::{
    commit_surviving_stales, resident_base, resident_bytes, single_pool_headroom,
    warn_unknown_owned_resident_bytes, ReconcileStale,
};
use crate::residency::{decide_residency, ResidencyDecision};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// A Force mode is the operator's word over the arithmetic. No `Default`: a caller names its mode. Why: #1285.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaveMode {
    Auto,
    /// One wave, or [`ForceParallelRefused`]: a silent fallback would corrupt a timing experiment. Why: #1285.
    ForceParallel,
    ForceSequential,
}

/// A budget refusal carries the configured budget, never the effective limit. The pool refuses only a load
/// beside a user's copy; any other placement over it runs alone. Why: #1243, #1274.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WaveRefusal {
    pub placement: Placement,
    pub reason: Reason,
}

/// No `Deserialize`: a record of a run, not input to one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WaveSchedule {
    /// In execution order. A reused model costs nothing more, so it lands in wave 1.
    pub waves: Vec<Vec<Placement>>,
    /// In input order.
    pub refusals: Vec<WaveRefusal>,
    pub mode: WaveMode,
    /// The lower of the budget and pool headrooms, `None` with neither. A refusal names its own limit instead.
    pub effective_limit_bytes: Option<u64>,
    /// Estimate warnings in input order, then budget warnings in host order.
    pub warnings: Vec<Warning>,
}

/// How a caller cycles models through residency. Not [`WaveMode`], which steers how a schedule is packed.
/// Why: #1877.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecMode {
    Sequential,
    Parallel,
    Auto,
}

/// `Parallel` only when every model fits in one wave. Why: #1877.
pub fn wave_schedule_to_exec_mode(schedule: &WaveSchedule) -> ExecMode {
    if schedule.waves.len() <= 1 {
        ExecMode::Parallel
    } else {
        ExecMode::Sequential
    }
}

/// An error, not a schedule: a caller could run a partial one, the silent fallback #1285 forbids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForceParallelRefused {
    /// A reused placement adds 0.
    pub need_bytes: u64,
    pub limit_bytes: u64,
}

impl fmt::Display for ForceParallelRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ForceParallel cannot fit: the single wave needs {} bytes against an effective \
             limit of {} bytes — refused; darkmux never silently falls back to sequential \
             (a silent realignment corrupts timing experiments, #1285). Rerun in Auto or \
             Sequential mode, raise the AI RAM budget (#1243), or shrink the staffing.",
            self.need_bytes, self.limit_bytes
        )
    }
}

impl std::error::Error for ForceParallelRefused {}

/// From the planner's own accounting; each is `None` when its fact is absent.
struct Ceilings {
    budget_headroom: Option<u64>,
    pool_headroom: Option<u64>,
}

impl Ceilings {
    fn compute(facts: &Facts, removed: &BTreeSet<usize>) -> Self {
        Ceilings {
            budget_headroom: facts
                .budget
                .max_darkmux_bytes
                .map(|b| b.saturating_sub(resident_base(facts, removed))),
            pool_headroom: single_pool_headroom(facts, removed),
        }
    }

    fn effective(&self) -> Option<u64> {
        match (self.budget_headroom, self.pool_headroom) {
            (Some(b), Some(p)) => Some(b.min(p)),
            (b, p) => b.or(p),
        }
    }
}

/// `Err` only under [`WaveMode::ForceParallel`]; the other modes refuse per placement.
pub fn plan_waves(
    placements: &[Placement],
    facts: &Facts,
    est: &dyn FootprintEstimator,
    mode: WaveMode,
) -> Result<WaveSchedule, ForceParallelRefused> {
    let mut warnings: Vec<Warning> = Vec::new();
    let priced = Priced::classify(placements, facts, est, &mut warnings);
    if facts.budget.max_darkmux_bytes.is_some() {
        warn_unknown_owned_resident_bytes(&mut warnings, facts);
    }
    let pack: Packer = match mode {
        WaveMode::ForceParallel => return force_parallel(placements, facts, &priced, warnings),
        WaveMode::ForceSequential => pack_one_per_wave,
        WaveMode::Auto => pack_first_fit,
    };
    let (refused, limit) = refusal_passes(facts, &priced);
    let mut refusals: Vec<WaveRefusal> = Vec::new();
    let mut survivors: Vec<(Placement, u64)> = Vec::new();
    for ((p, cost), refusal) in placements.iter().zip(&priced.costs).zip(refused) {
        match refusal {
            Some(reason) => refusals.push(WaveRefusal { placement: p.clone(), reason }),
            None => survivors.push((p.clone(), *cost)),
        }
    }
    let waves = pack(&survivors, limit);
    Ok(WaveSchedule { waves, refusals, mode, effective_limit_bytes: limit, warnings })
}

type Packer = fn(&[(Placement, u64)], Option<u64>) -> Vec<Vec<Placement>>;

struct Priced {
    /// 0 for a reused model, whose bytes are already counted. An unknown estimate counts 0 and warns.
    costs: Vec<u64>,
    /// Counted as freed only once their reconcile survives every refusal. Why: #1289.
    stales: Vec<ReconcileStale>,
    /// By placement index: the user's copy behind it, and its size.
    foreign_dups: BTreeMap<usize, (String, Option<u64>)>,
}

impl Priced {
    fn classify(
        placements: &[Placement],
        facts: &Facts,
        est: &dyn FootprintEstimator,
        warnings: &mut Vec<Warning>,
    ) -> Self {
        let mut priced =
            Priced { costs: Vec::with_capacity(placements.len()), stales: Vec::new(), foreign_dups: BTreeMap::new() };
        let mut estimate = |p: &Placement| {
            let e = est.estimate_bytes(&p.model_key, p.min_ctx, facts.catalog.as_deref());
            if e.is_none() {
                warnings.push(Warning::LoadEstimateUnknown { model_key: p.model_key.clone() });
            }
            e.unwrap_or(0)
        };
        for (i, p) in placements.iter().enumerate() {
            let cost = match decide_residency(&facts.residents, p) {
                ResidencyDecision::Reuse { .. } => 0,
                ResidencyDecision::LoadFresh => estimate(p),
                ResidencyDecision::Reconcile { stale_identifier, .. } => {
                    priced.stales.push(ReconcileStale::locate(facts, &stale_identifier, i));
                    estimate(p)
                }
                ResidencyDecision::OtherOwnedCopy { other_identifier, .. } => {
                    // A copy a sibling seat addresses stays, so it frees nothing. Why: #3076.
                    if !placements.iter().any(|q| q.identifier == other_identifier) {
                        priced.stales.push(ReconcileStale::locate(facts, &other_identifier, i));
                    }
                    estimate(p)
                }
                ResidencyDecision::ForeignDuplicate { foreign_identifier } => {
                    let bytes = resident_bytes(facts, &foreign_identifier);
                    priced.foreign_dups.insert(i, (foreign_identifier, bytes));
                    estimate(p)
                }
            };
            priced.costs.push(cost);
        }
        priced
    }
}

/// The one wave runs every reconcile, so every stale resident counts as freed.
fn force_parallel(
    placements: &[Placement],
    facts: &Facts,
    priced: &Priced,
    warnings: Vec<Warning>,
) -> Result<WaveSchedule, ForceParallelRefused> {
    let mut removed: BTreeSet<usize> = BTreeSet::new();
    commit_surviving_stales(&priced.stales, &mut removed, |_| true);
    let limit = Ceilings::compute(facts, &removed).effective();
    let need: u64 = priced.costs.iter().sum();
    if let Some(l) = limit.filter(|&l| need > l) {
        return Err(ForceParallelRefused { need_bytes: need, limit_bytes: l });
    }
    let waves: Vec<Vec<Placement>> =
        if placements.is_empty() { Vec::new() } else { vec![placements.to_vec()] };
    Ok(WaveSchedule {
        waves,
        refusals: Vec::new(),
        mode: WaveMode::ForceParallel,
        effective_limit_bytes: limit,
        warnings,
    })
}

/// In `plan_acquire`'s order: flat refusals, the frees of the reconciles that survive, then the fit. Why: #1289.
fn refusal_passes(facts: &Facts, priced: &Priced) -> (Vec<Option<Reason>>, Option<u64>) {
    let mut refused: Vec<Option<Reason>> = vec![None; priced.costs.len()];
    let budget = facts.budget.max_darkmux_bytes;

    // Over the whole budget: no free could help.
    if let Some(b) = budget {
        refuse_over_budget(&mut refused, &priced.costs, b, b);
    }

    let mut removed: BTreeSet<usize> = BTreeSet::new();
    commit_surviving_stales(&priced.stales, &mut removed, |i| refused[i].is_none());

    let ceilings = Ceilings::compute(facts, &removed);
    let limit = ceilings.effective();

    // The scheduler evicts nothing, so whatever stays cannot be freed.
    if let (Some(b), Some(h)) = (budget, ceilings.budget_headroom) {
        refuse_over_budget(&mut refused, &priced.costs, h, b);
    }

    // Costs over the budget are already refused, so this limit is the pool's. It refuses only beside a user's copy;
    // the rest run alone, and the host refuses a real shortfall (#1139). Why: #1274.
    if let Some(l) = limit {
        refuse_foreign_duplicates_over(&mut refused, priced, l);
    }
    (refused, limit)
}

/// Names the configured budget, never the effective limit.
fn refuse_over_budget(refused: &mut [Option<Reason>], costs: &[u64], bound: u64, budget: u64) {
    for (slot, &cost) in refused.iter_mut().zip(costs) {
        if slot.is_none() && cost > bound {
            *slot = Some(Reason::BudgetRefuse { est_bytes: cost, budget_bytes: budget });
        }
    }
}

fn refuse_foreign_duplicates_over(refused: &mut [Option<Reason>], priced: &Priced, limit: u64) {
    for (&i, (fid, fbytes)) in &priced.foreign_dups {
        let cost = priced.costs[i];
        if refused[i].is_none() && cost > limit {
            refused[i] = Some(Reason::ForeignDuplicateNoCapacity {
                foreign_identifier: fid.clone(),
                foreign_bytes: *fbytes,
                est_bytes: cost,
                limit_bytes: limit,
            });
        }
    }
}

fn pack_one_per_wave(survivors: &[(Placement, u64)], _limit: Option<u64>) -> Vec<Vec<Placement>> {
    survivors.iter().map(|(p, _)| vec![p.clone()]).collect()
}

fn pack_first_fit(survivors: &[(Placement, u64)], limit: Option<u64>) -> Vec<Vec<Placement>> {
    let Some(l) = limit else {
        // No known limit, so no refusals either: those need a budget or a pool.
        return if survivors.is_empty() {
            Vec::new()
        } else {
            vec![survivors.iter().map(|(p, _)| p.clone()).collect()]
        };
    };
    let mut waves: Vec<Vec<Placement>> = Vec::new();
    let mut loads: Vec<u64> = Vec::new();
    for (p, cost) in survivors {
        // A sibling seat shares the instance this wave already loads, at no cost. Why: #3508.
        if let Some(w_idx) = waves.iter().position(|w| w.iter().any(|q| q.identifier == p.identifier)) {
            waves[w_idx].push(p.clone());
            continue;
        }
        // A survivor over the limit fits no wave, so it runs alone.
        match loads.iter().position(|&w| w + cost <= l) {
            Some(w_idx) => {
                waves[w_idx].push(p.clone());
                loads[w_idx] += cost;
            }
            None => {
                waves.push(vec![p.clone()]);
                loads.push(*cost);
            }
        }
    }
    waves
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::estimator::{ArchEstimator, ArchFacts, FixedEstimator};
    use crate::facts::{Budget, CatalogFact, Facts, PoolFact, PoolId, Pools, ResidentFact};
    use std::collections::{BTreeMap, BTreeSet};

    const GB: u64 = 1_000_000_000;
    // Weights, KV at the profile's context and a margin, measured on an M5 Max: #1286.
    const JUDGE_65K: u64 = 19 * GB; // 19.0GB@65k
    const DEVSTRAL_32K: u64 = 18_750_000_000; // 18.75GB@32k
    const QWEN_4B_32K: u64 = 7_250_000_000; // 7.25GB@32k
    const QWEN_9B_32K: u64 = 7_350_000_000; // 7.35GB@32k

    fn placement(model_key: &str, min_ctx: u32) -> Placement {
        Placement {
            model_key: model_key.to_string(),
            identifier: format!("darkmux:{model_key}"),
            min_ctx,
            seat: "test".to_string(),
        }
    }

    fn aliased(model_key: &str, min_ctx: u32, alias: &str) -> Placement {
        Placement {
            model_key: model_key.to_string(),
            identifier: alias.to_string(),
            min_ctx,
            seat: "test".to_string(),
        }
    }

    fn resident(identifier: &str, model_key: &str, ctx: u64, est_bytes: Option<u64>) -> ResidentFact {
        ResidentFact {
            identifier: identifier.to_string(),
            model_key: model_key.to_string(),
            ctx,
            est_bytes,
            parallel: 0,
        }
    }

    fn budget_gb(gb: u64) -> Facts {
        Facts { budget: Budget { max_darkmux_bytes: Some(gb * GB) }, ..Default::default() }
    }

    fn est_map(pairs: &[(&str, u64)]) -> FixedEstimator {
        FixedEstimator(pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect())
    }

    fn probed() -> FixedEstimator {
        est_map(&[
            ("judge", JUDGE_65K),
            ("devstral", DEVSTRAL_32K),
            ("qwen-4b", QWEN_4B_32K),
            ("qwen-9b", QWEN_9B_32K),
        ])
    }

    fn single_pool(available: u64) -> Pools {
        BTreeMap::from([(
            PoolId("unified".into()),
            PoolFact { capacity_bytes: 128 * GB, available_bytes: available },
        )])
    }


    type SweptSchedule = (Vec<Placement>, Facts, WaveMode, Result<WaveSchedule, ForceParallelRefused>);

    fn wave_sweep() -> Vec<SweptSchedule> {
        let placement_sets: Vec<Vec<Placement>> = vec![
            vec![],
            vec![placement("a", 32_000)],
            vec![placement("a", 32_000), aliased("b", 32_000, "alias-b"), placement("c", 8_000)],
            vec![placement("big", 8_000), placement("b", 8_000), placement("a", 32_000), placement("c", 8_000)],
        ];
        // "c" is deliberately unpriced: the unknown-estimate path.
        let est = est_map(&[("a", 10 * GB), ("b", 6 * GB), ("big", 30 * GB)]);
        let mut out = Vec::new();
        for own in [None, Some(4_096u64), Some(64_000)] {
            for bits in 0u8..8 {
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
                    residents.push(resident("darkmux:idle", "idle", 8_000, Some(8 * GB)));
                    residents.push(resident("darkmux:nosize", "nosize", 8_000, None));
                }
                for placements in &placement_sets {
                    for budget in [None, Some(15 * GB), Some(25 * GB)] {
                        for pools in [Pools::new(), single_pool(9 * GB), single_pool(20 * GB)] {
                            for mode in [WaveMode::Auto, WaveMode::ForceParallel, WaveMode::ForceSequential] {
                                let facts = Facts {
                                    residents: residents.clone(),
                                    pools: pools.clone(),
                                    budget: Budget { max_darkmux_bytes: budget },
                                    ..Default::default()
                                };
                                let r = plan_waves(placements, &facts, &est, mode);
                                out.push((placements.clone(), facts, mode, r));
                            }
                        }
                    }
                }
            }
        }
        out
    }

    #[test]
    fn every_placement_is_scheduled_exactly_once_across_a_sweep() {
        let mut seen_refusal_kinds: BTreeSet<&str> = BTreeSet::new();
        let mut seen_multi_wave = false;
        let mut seen_force_parallel_refused = false;
        for (placements, facts, mode, result) in wave_sweep() {
            let ctx = format!("placements={placements:?}\nfacts={facts:?}\nmode={mode:?}\nresult={result:?}");
            let schedule = match (mode, result) {
                (WaveMode::ForceParallel, Err(refused)) => {
                    assert!(refused.need_bytes > refused.limit_bytes, "{ctx}");
                    seen_force_parallel_refused = true;
                    continue;
                }
                (WaveMode::ForceParallel, Ok(s)) => {
                    assert!(s.waves.len() <= 1 && s.refusals.is_empty(), "{ctx}");
                    s
                }
                (WaveMode::Auto | WaveMode::ForceSequential, Err(_)) => panic!("only ForceParallel errs\n{ctx}"),
                (WaveMode::Auto | WaveMode::ForceSequential, Ok(s)) => s,
            };
            assert_eq!(schedule.mode, mode, "{ctx}");
            let mut scheduled: Vec<&Placement> = schedule.waves.iter().flatten().collect();
            scheduled.extend(schedule.refusals.iter().map(|r| &r.placement));
            assert_eq!(scheduled.len(), placements.len(), "{ctx}");
            for p in &placements {
                assert!(scheduled.contains(&p), "{p:?} lost\n{ctx}");
            }
            let position = |p: &Placement| placements.iter().position(|q| q == p).unwrap();
            for w in &schedule.waves {
                assert!(!w.is_empty(), "empty wave\n{ctx}");
                assert!(w.windows(2).all(|x| position(&x[0]) < position(&x[1])), "{ctx}");
            }
            if mode == WaveMode::ForceSequential {
                assert!(schedule.waves.iter().all(|w| w.len() == 1), "{ctx}");
            }
            seen_multi_wave |= schedule.waves.len() > 1;
            for r in &schedule.refusals {
                match &r.reason {
                    Reason::BudgetRefuse { budget_bytes, .. } => {
                        assert_eq!(Some(*budget_bytes), facts.budget.max_darkmux_bytes, "names the configured budget\n{ctx}");
                        seen_refusal_kinds.insert("budget");
                    }
                    Reason::ForeignDuplicateNoCapacity { foreign_identifier, .. } => {
                        assert!(!foreign_identifier.starts_with("darkmux:"), "{ctx}");
                        seen_refusal_kinds.insert("foreign");
                    }
                    other => panic!("unexpected refusal reason {other:?}\n{ctx}"),
                }
            }
        }
        assert_eq!(seen_refusal_kinds.len(), 2, "{seen_refusal_kinds:?}");
        assert!(seen_multi_wave && seen_force_parallel_refused);
    }


    fn exec_mode_schedule(n_waves: usize) -> WaveSchedule {
        WaveSchedule {
            waves: (0..n_waves).map(|i| vec![placement(&format!("m{i}"), 8_000)]).collect(),
            refusals: Vec::new(),
            mode: WaveMode::Auto,
            effective_limit_bytes: None,
            warnings: Vec::new(),
        }
    }

    #[test]
    fn wave_schedule_to_exec_mode_table() {
        assert_eq!(
            wave_schedule_to_exec_mode(&exec_mode_schedule(0)),
            ExecMode::Parallel,
            "zero waves (nothing to co-reside) is Parallel"
        );
        assert_eq!(
            wave_schedule_to_exec_mode(&exec_mode_schedule(1)),
            ExecMode::Parallel,
            "one wave (everything fits together) is Parallel"
        );
        assert_eq!(
            wave_schedule_to_exec_mode(&exec_mode_schedule(2)),
            ExecMode::Sequential,
            "two waves (doesn't all fit) is Sequential"
        );
        assert_eq!(
            wave_schedule_to_exec_mode(&exec_mode_schedule(3)),
            ExecMode::Sequential,
            "more than two waves is still Sequential"
        );
    }


    #[test]
    fn auto_splits_two_waves_when_sum_exceeds_budget() {
        // 18.75 + 7.25 = 26 GB, over 24.
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &budget_gb(24), &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![vec![placements[0].clone()], vec![placements[1].clone()]],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(24 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn auto_single_wave_when_everything_fits() {
        // 45 GB, under 96.
        let placements = vec![
            placement("judge", 65_536),
            placement("devstral", 32_768),
            placement("qwen-4b", 32_768),
        ];
        let schedule = plan_waves(&placements, &budget_gb(96), &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![placements.clone()],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(96 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn auto_refuses_model_bigger_than_budget() {
        let placements = vec![placement("big-27b", 32_768)];
        let schedule = plan_waves(
            &placements,
            &budget_gb(24),
            &est_map(&[("big-27b", 27 * GB)]),
            WaveMode::Auto,
        )
        .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![],
                refusals: vec![WaveRefusal {
                    placement: placements[0].clone(),
                    reason: Reason::BudgetRefuse { est_bytes: 27 * GB, budget_bytes: 24 * GB },
                }],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(24 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn force_parallel_under_capacity_refuses_loud() {
        // 26 GB, over 24. Why: #1285.
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let err = plan_waves(&placements, &budget_gb(24), &probed(), WaveMode::ForceParallel)
            .unwrap_err();
        assert_eq!(
            err,
            ForceParallelRefused { need_bytes: 26 * GB, limit_bytes: 24 * GB }
        );
        let s = err.to_string();
        assert!(s.contains("never silently falls back to sequential"), "{s}");
    }

    #[test]
    fn force_parallel_fits_single_wave() {
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &budget_gb(96), &probed(), WaveMode::ForceParallel)
            .expect("26GB fits the 96GB budget");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![placements.clone()],
                refusals: vec![],
                mode: WaveMode::ForceParallel,
                effective_limit_bytes: Some(96 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn force_parallel_exact_fit_proceeds() {
        // Exactly 26 GB: separates `>` from `>=` in ForceParallel's own comparison.
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &budget_gb(26), &probed(), WaveMode::ForceParallel)
            .expect("need == limit is a fit, not a refusal");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![placements.clone()],
                refusals: vec![],
                mode: WaveMode::ForceParallel,
                effective_limit_bytes: Some(26 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn force_sequential_one_placement_per_wave() {
        let placements = vec![placement("devstral", 32_768), placement("qwen-9b", 32_768)];
        let schedule =
            plan_waves(&placements, &budget_gb(96), &probed(), WaveMode::ForceSequential)
                .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![vec![placements[0].clone()], vec![placements[1].clone()]],
                refusals: vec![],
                mode: WaveMode::ForceSequential,
                effective_limit_bytes: Some(96 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn exact_fit_is_one_wave() {
        // Exactly 26 GB: separates `<=` from `<` in the packing.
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &budget_gb(26), &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(schedule.waves, vec![placements]);
        assert_eq!(schedule.refusals, vec![]);
    }

    #[test]
    fn estimate_exactly_at_the_budget_headroom_is_not_refused() {
        // Equal to the whole budget, then to the headroom above a resident.
        let placements = vec![placement("devstral", 32_768)];
        let schedule =
            plan_waves(&placements, &budget_gb(26), &est_map(&[("devstral", 26 * GB)]), WaveMode::Auto)
                .expect("only ForceParallel refuses the whole schedule");
        assert_eq!((schedule.waves, schedule.refusals), (vec![placements.clone()], vec![]));

        let facts = Facts {
            residents: vec![resident("darkmux:other", "other", 8_000, Some(6 * GB))],
            ..budget_gb(26)
        };
        let schedule =
            plan_waves(&placements, &facts, &est_map(&[("devstral", 20 * GB)]), WaveMode::Auto)
                .expect("only ForceParallel refuses the whole schedule");
        assert_eq!((schedule.waves, schedule.refusals), (vec![placements], vec![]));
    }


    #[test]
    fn first_fit_backfills_earlier_waves() {
        // The example in #1285.
        let placements =
            vec![placement("a", 8_000), placement("b", 8_000), placement("c", 8_000)];
        let est = est_map(&[("a", 18_500_000_000), ("b", 14 * GB), ("c", 2_300_000_000)]);
        let schedule = plan_waves(&placements, &budget_gb(24), &est, WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule.waves,
            vec![
                vec![placements[0].clone(), placements[2].clone()],
                vec![placements[1].clone()],
            ]
        );
    }

    #[test]
    fn reuse_rides_wave_one_at_zero_cost() {
        // 44 GB less the resident judge's 19 leaves 25.
        let f = Facts {
            residents: vec![resident("darkmux:judge", "judge", 65_536, Some(JUDGE_65K))],
            budget: Budget { max_darkmux_bytes: Some(44 * GB) },
            ..Default::default()
        };
        let placements = vec![
            placement("judge", 65_536),
            placement("devstral", 32_768),
            placement("qwen-4b", 32_768),
        ];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![
                    vec![placements[0].clone(), placements[1].clone()],
                    vec![placements[2].clone()],
                ],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(25 * GB),
                warnings: vec![],
            }
        );
    }


    #[test]
    fn foreign_residents_shrink_pool_headroom_never_budget() {
        // The user's 20 GB is already out of `available_bytes`, and the budget never counts it. Why: #1274.
        let f = Facts {
            residents: vec![resident("user-model", "user-model", 8_000, Some(20 * GB))],
            pools: single_pool(20 * GB),
            budget: Budget { max_darkmux_bytes: Some(30 * GB) },
            ..Default::default()
        };
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![vec![placements[0].clone()], vec![placements[1].clone()]],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(20 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn reconcile_stale_frees_into_the_limit() {
        // The stale 18.75 GB is freed before the reload, so the pool's limit is 23.75 GB.
        let f = Facts {
            residents: vec![resident("darkmux:devstral", "devstral", 4_096, Some(DEVSTRAL_32K))],
            pools: single_pool(5 * GB),
            budget: Budget { max_darkmux_bytes: Some(24 * GB) },
            ..Default::default()
        };
        let placements = vec![placement("devstral", 32_768)];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![placements.clone()],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(5 * GB + DEVSTRAL_32K),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn sibling_seats_copy_earns_no_stale_credit_3076() {
        // Counting the sibling's copy as freed would let both fit.
        let f = Facts {
            residents: vec![resident("darkmux:other", "devstral", 32_768, Some(DEVSTRAL_32K))],
            budget: Budget { max_darkmux_bytes: Some(24 * GB) },
            ..Default::default()
        };
        let placements =
            vec![placement("devstral", 32_768), aliased("devstral", 32_768, "darkmux:other")];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert!(!schedule.refusals.is_empty(), "{schedule:?}");
    }

    #[test]
    fn refused_reconcile_stays_counted_no_phantom_headroom() {
        // The 27 GB reconcile runs alone in wave 1 and frees the stale 18.75 GB there, so the 4B waits for wave 2:
        // packed beside it, the 4B would use memory not yet free. Why: #1289.
        let f = Facts {
            // Not equal to the key: that is LM Studio's name for a load made without one. Why: #3652.
            residents: vec![resident("devstral-alias", "devstral", 4_096, Some(DEVSTRAL_32K))],
            pools: single_pool(5 * GB),
            ..Default::default()
        };
        let placements = vec![
            aliased("devstral", 262_144, "devstral-alias"),
            placement("qwen-4b", 32_768),
        ];
        let est = est_map(&[("devstral", 27 * GB), ("qwen-4b", QWEN_4B_32K)]);
        let schedule = plan_waves(&placements, &f, &est, WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![vec![placements[0].clone()], vec![placements[1].clone()]],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(5 * GB + DEVSTRAL_32K),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn budget_refused_reconcile_keeps_stale_counted() {
        // The refused reconcile keeps its 18.75 GB resident, which leaves 5.25 GB: too little for the 4B. Why: #1289.
        let f = Facts {
            residents: vec![resident("darkmux:devstral", "devstral", 4_096, Some(DEVSTRAL_32K))],
            budget: Budget { max_darkmux_bytes: Some(24 * GB) },
            ..Default::default()
        };
        let placements = vec![placement("devstral", 262_144), placement("qwen-4b", 32_768)];
        let est = est_map(&[("devstral", 27 * GB), ("qwen-4b", QWEN_4B_32K)]);
        let schedule = plan_waves(&placements, &f, &est, WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![],
                refusals: vec![
                    WaveRefusal {
                        placement: placements[0].clone(),
                        reason: Reason::BudgetRefuse {
                            est_bytes: 27 * GB,
                            budget_bytes: 24 * GB,
                        },
                    },
                    WaveRefusal {
                        placement: placements[1].clone(),
                        reason: Reason::BudgetRefuse {
                            est_bytes: QWEN_4B_32K,
                            budget_bytes: 24 * GB,
                        },
                    },
                ],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(24 * GB - DEVSTRAL_32K),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn budget_refusal_names_configured_budget_not_effective_limit() {
        // The packing ran against 10 GB; the refusal names the configured 24. Why: #1243.
        let f = Facts {
            residents: vec![resident("darkmux:idle", "idle", 8_000, Some(14 * GB))],
            pools: single_pool(30 * GB),
            budget: Budget { max_darkmux_bytes: Some(24 * GB) },
            ..Default::default()
        };
        let placements = vec![placement("mid", 8_000)];
        let schedule =
            plan_waves(&placements, &f, &est_map(&[("mid", 12 * GB)]), WaveMode::Auto)
                .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![],
                refusals: vec![WaveRefusal {
                    placement: placements[0].clone(),
                    reason: Reason::BudgetRefuse { est_bytes: 12 * GB, budget_bytes: 24 * GB },
                }],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(10 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn foreign_duplicate_pool_bound_names_the_instance() {
        // Why: #1274.
        let f = Facts {
            residents: vec![resident("devstral-manual", "devstral", 40_960, Some(20 * GB))],
            pools: single_pool(5 * GB),
            ..Default::default()
        };
        let placements = vec![placement("devstral", 32_768)];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![],
                refusals: vec![WaveRefusal {
                    placement: placements[0].clone(),
                    reason: Reason::ForeignDuplicateNoCapacity {
                        foreign_identifier: "devstral-manual".into(),
                        foreign_bytes: Some(20 * GB),
                        est_bytes: DEVSTRAL_32K,
                        limit_bytes: 5 * GB,
                    },
                }],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(5 * GB),
                warnings: vec![],
            }
        );
    }

    /// Why: #3508.
    #[test]
    fn sibling_seats_on_one_identifier_share_a_wave_at_no_cost() {
        let f = Facts { pools: single_pool(20 * GB), ..Default::default() };
        let seat = |s: &str| Placement { seat: s.into(), ..placement("devstral", 32_768) };
        let placements = vec![seat("a"), seat("b"), seat("c"), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto).unwrap();
        assert_eq!(
            schedule.waves,
            vec![placements[..3].to_vec(), vec![placements[3].clone()]],
            "the three siblings cost devstral once; qwen-4b on top of it would not fit 20 GB"
        );
    }

    #[test]
    fn pool_bound_placement_rides_alone_never_refused() {
        // Pool figures are advisory: the host refuses a real shortfall. Why: #1139.
        let f = Facts { pools: single_pool(10 * GB), ..Default::default() };
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![vec![placements[0].clone()], vec![placements[1].clone()]],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(10 * GB),
                warnings: vec![],
            }
        );
    }

    #[test]
    fn multiple_pools_skip_the_pool_arm() {
        // Nothing maps a placement to one of two pools.
        let pools: Pools = BTreeMap::from([
            (
                PoolId("system-ram".into()),
                PoolFact { capacity_bytes: 64 * GB, available_bytes: 10 * GB },
            ),
            (
                PoolId("gpu0-vram".into()),
                PoolFact { capacity_bytes: 24 * GB, available_bytes: 10 * GB },
            ),
        ]);
        let f = Facts {
            pools,
            budget: Budget { max_darkmux_bytes: Some(24 * GB) },
            ..Default::default()
        };
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(schedule.effective_limit_bytes, Some(24 * GB));
        assert_eq!(
            schedule.waves,
            vec![vec![placements[0].clone()], vec![placements[1].clone()]]
        );
    }

    #[test]
    fn no_known_constraint_is_one_wave() {
        let placements = vec![placement("judge", 65_536), placement("devstral", 32_768)];
        let schedule = plan_waves(&placements, &Facts::default(), &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![placements.clone()],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: None,
                warnings: vec![],
            }
        );
    }


    #[test]
    fn unknown_estimate_counts_zero_and_warns() {
        let placements = vec![placement("devstral", 32_768), placement("mystery", 8_000)];
        let schedule = plan_waves(&placements, &budget_gb(24), &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![placements.clone()],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(24 * GB),
                warnings: vec![Warning::LoadEstimateUnknown { model_key: "mystery".into() }],
            }
        );
    }

    #[test]
    fn resident_bytes_unknown_warns_under_budget() {
        let f = Facts {
            residents: vec![resident("darkmux:idle", "idle", 8_000, None)],
            budget: Budget { max_darkmux_bytes: Some(24 * GB) },
            ..Default::default()
        };
        let placements = vec![placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &f, &probed(), WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule.warnings,
            vec![Warning::ResidentBytesUnknown { identifier: "darkmux:idle".into() }]
        );
        assert_eq!(schedule.effective_limit_bytes, Some(24 * GB));
        assert_eq!(schedule.waves, vec![placements]);
    }

    #[test]
    fn force_sequential_still_refuses_impossible_placement() {
        let placements = vec![placement("big-27b", 32_768), placement("qwen-4b", 32_768)];
        let est = est_map(&[("big-27b", 27 * GB), ("qwen-4b", QWEN_4B_32K)]);
        let schedule = plan_waves(&placements, &budget_gb(24), &est, WaveMode::ForceSequential)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(schedule.waves, vec![vec![placements[1].clone()]]);
        assert_eq!(
            schedule.refusals,
            vec![WaveRefusal {
                placement: placements[0].clone(),
                reason: Reason::BudgetRefuse { est_bytes: 27 * GB, budget_bytes: 24 * GB },
            }]
        );
    }


    /// The dense 24B probed in `estimator.rs`.
    fn devstral_arch() -> ArchFacts {
        ArchFacts {
            total_layers: 40,
            full_attention_layers: 40,
            kv_heads: 8,
            head_dim: 128,
            kv_bytes_per_element: 2,
        }
    }

    /// The dense 4B probed in `estimator.rs`.
    fn qwen_4b_arch() -> ArchFacts {
        ArchFacts {
            total_layers: 36,
            full_attention_layers: 36,
            kv_heads: 8,
            head_dim: 128,
            kv_bytes_per_element: 2,
        }
    }

    #[test]
    fn arch_estimator_composes_into_wave_split() {
        // 19.119 + 7.882 = 27.0 GB, over 24, from the architecture facts alone. Why: #1285, #1286.
        let arch = ArchEstimator::new(BTreeMap::from([
            ("devstral".to_string(), devstral_arch()),
            ("qwen-4b".to_string(), qwen_4b_arch()),
        ]));
        let f = Facts {
            catalog: Some(vec![
                CatalogFact { model_key: "devstral".into(), size_bytes: Some(13_000_000_000) },
                CatalogFact { model_key: "qwen-4b".into(), size_bytes: Some(2_300_000_000) },
            ]),
            budget: Budget { max_darkmux_bytes: Some(24 * GB) },
            ..Default::default()
        };
        let placements = vec![placement("devstral", 32_768), placement("qwen-4b", 32_768)];
        let schedule = plan_waves(&placements, &f, &arch, WaveMode::Auto)
            .expect("only ForceParallel refuses the whole schedule");
        assert_eq!(
            schedule,
            WaveSchedule {
                waves: vec![vec![placements[0].clone()], vec![placements[1].clone()]],
                refusals: vec![],
                mode: WaveMode::Auto,
                effective_limit_bytes: Some(24 * GB),
                warnings: vec![],
            }
        );
    }


    #[test]
    fn empty_placements_schedule_no_waves() {
        for mode in [WaveMode::Auto, WaveMode::ForceParallel, WaveMode::ForceSequential] {
            let schedule = plan_waves(&[], &budget_gb(24), &probed(), mode)
                .expect("an empty wave never exceeds any limit");
            assert_eq!(schedule.waves, Vec::<Vec<Placement>>::new(), "{mode:?}");
        }
    }

    #[test]
    fn schedule_total_equality_determinism() {
        let f = Facts {
            residents: vec![
                resident("darkmux:judge", "judge", 65_536, Some(JUDGE_65K)),
                resident("user-model", "user-model", 8_000, Some(20 * GB)),
            ],
            pools: single_pool(40 * GB),
            budget: Budget { max_darkmux_bytes: Some(44 * GB) },
            ..Default::default()
        };
        let placements = vec![
            placement("judge", 65_536),
            placement("devstral", 32_768),
            placement("qwen-4b", 32_768),
        ];
        let a = plan_waves(&placements, &f, &probed(), WaveMode::Auto);
        let b = plan_waves(&placements.clone(), &f.clone(), &probed(), WaveMode::Auto);
        assert_eq!(a, b);
    }

    #[test]
    fn schedule_serializes_for_artifacts() {
        let schedule = plan_waves(
            &[placement("devstral", 32_768)],
            &budget_gb(24),
            &probed(),
            WaveMode::Auto,
        )
        .expect("only ForceParallel refuses the whole schedule");
        let json = serde_json::to_string(&schedule).expect("schedule serializes");
        assert!(json.contains("darkmux:devstral"), "{json}");
    }
}
