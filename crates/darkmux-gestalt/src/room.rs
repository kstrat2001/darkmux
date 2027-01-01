//! A plan's half of the machine's one memory budget. The caller has the other half: it reads what is free and
//! stops idle engine servers until the plan fits. Why: #3506, #3508.

use crate::estimator::FootprintEstimator;
use crate::facts::Facts;
use crate::plan::{Action, Plan};
use crate::planner::resident_bytes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanRoom {
    /// Weights, the KV cache at the asked context, and a margin.
    pub need_bytes: u64,
    /// An unknown size frees 0.
    pub freed_bytes: u64,
}

impl PlanRoom {
    /// `free` is before the plan's own unloads.
    pub fn fits(&self, free: u64) -> bool {
        free.saturating_add(self.freed_bytes) >= self.need_bytes
    }
}

/// `None` when it loads nothing, refuses, or loads a model `est` cannot price: no sum has an unknown term.
pub fn plan_room(plan: &Plan, facts: &Facts, est: &dyn FootprintEstimator) -> Option<PlanRoom> {
    if plan.actions.iter().any(|a| matches!(a.action, Action::Block { .. })) {
        return None;
    }
    let loads: Vec<(&str, u32)> = plan
        .actions
        .iter()
        .filter_map(|a| match &a.action {
            Action::Load { model_key, min_ctx, .. } => Some((model_key.as_str(), *min_ctx)),
            _ => None,
        })
        .collect();
    if loads.is_empty() {
        return None;
    }
    let mut need_bytes = 0u64;
    for (key, ctx) in loads {
        need_bytes = need_bytes.saturating_add(est.estimate_bytes(key, ctx, facts.catalog.as_deref())?);
    }
    let freed_bytes = plan
        .actions
        .iter()
        .filter_map(|a| match &a.action {
            Action::Unload { target } => resident_bytes(facts, target.identifier()),
            _ => None,
        })
        .sum();
    Some(PlanRoom { need_bytes, freed_bytes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimator::FixedEstimator;
    use crate::facts::ResidentFact;
    use crate::plan::{OwnedTarget, PlannedAction, Precondition, Reason};

    fn load(key: &str) -> PlannedAction {
        PlannedAction {
            action: Action::Load { model_key: key.into(), identifier: format!("darkmux:{key}"), min_ctx: 8_000 },
            reason: Reason::NoResident,
            precondition: Precondition::NoResidentForModelKey { model_key: key.into() },
        }
    }

    fn unload(id: &str) -> PlannedAction {
        PlannedAction {
            action: Action::Unload { target: OwnedTarget::claim(id, None).unwrap() },
            reason: Reason::NoLongerDesired,
            precondition: Precondition::ResidentPresent { identifier: id.into(), at_ctx: None },
        }
    }

    fn priced(pairs: &[(&str, u64)]) -> FixedEstimator {
        FixedEstimator(pairs.iter().map(|(k, b)| (k.to_string(), *b)).collect())
    }

    fn resident(id: &str, bytes: Option<u64>) -> ResidentFact {
        ResidentFact { identifier: id.into(), model_key: id.trim_start_matches("darkmux:").into(), ctx: 8_000, est_bytes: bytes, parallel: 0 }
    }

    #[test]
    fn a_plan_needs_its_loads_weights_less_what_its_unloads_free() {
        let plan = Plan { actions: vec![unload("darkmux:old"), unload("darkmux:unsized"), load("a"), load("b")], ..Default::default() };
        let facts = Facts {
            residents: vec![resident("darkmux:old", Some(5)), resident("darkmux:unsized", None)],
            ..Default::default()
        };
        let room = plan_room(&plan, &facts, &priced(&[("a", 10), ("b", 20)])).expect("a figure");
        assert_eq!(room, PlanRoom { need_bytes: 30, freed_bytes: 5 });
        assert!(room.fits(25), "25 free plus 5 freed holds 30");
        assert!(!room.fits(24), "24 free plus 5 freed does not");
    }

    #[test]
    fn a_plan_has_no_figure_without_a_sized_load() {
        let facts = Facts::default();
        let est = priced(&[("a", 10)]);
        let none = |actions: Vec<PlannedAction>| plan_room(&Plan { actions, ..Default::default() }, &facts, &est);
        assert_eq!(none(vec![unload("darkmux:x")]), None, "loads nothing");
        let block = PlannedAction {
            action: Action::Block { model_key: "a".into(), resident_identifier: None },
            reason: Reason::UnknownModelKey { nearest: Vec::new() },
            precondition: Precondition::None,
        };
        assert_eq!(none(vec![block, load("a")]), None, "refuses");
        assert_eq!(none(vec![load("a"), load("absent")]), None, "a load the estimator cannot price");
        assert_eq!(none(vec![load("a")]), Some(PlanRoom { need_bytes: 10, freed_bytes: 0 }));
    }

    /// Comments are not read, and `ports` and `mock` are exempt. Why: #1274.
    #[test]
    fn the_planning_core_performs_no_io() {
        let core = [
            ("desired.rs", include_str!("desired.rs")),
            ("estimator.rs", include_str!("estimator.rs")),
            ("facts.rs", include_str!("facts.rs")),
            ("lib.rs", include_str!("lib.rs")),
            ("load_check.rs", include_str!("load_check.rs")),
            ("ownership.rs", include_str!("ownership.rs")),
            ("plan.rs", include_str!("plan.rs")),
            ("planner.rs", include_str!("planner.rs")),
            ("residency.rs", include_str!("residency.rs")),
            ("room.rs", include_str!("room.rs")),
            ("waves.rs", include_str!("waves.rs")),
        ];
        let forbidden = ["std::process", "std::fs", "std::env", "std::net", "SystemTime", "Instant::now", "Command::new"];
        for (name, src) in core {
            // Production code only: a test module may read a fixture.
            let production = src.split("#[cfg(test)]\nmod tests").next().unwrap_or_default();
            for (n, line) in production.lines().enumerate() {
                let code = line.split("//").next().unwrap_or_default();
                if let Some(f) = forbidden.iter().find(|f| code.contains(**f)) {
                    panic!("{name}:{}: the pure core names `{f}`: {line}", n + 1);
                }
            }
        }
        let listed: Vec<&str> = core.iter().map(|(n, _)| *n).collect();
        let declared: Vec<String> = include_str!("lib.rs")
            .lines()
            .filter_map(|l| l.strip_prefix("pub mod "))
            .map(|m| format!("{}.rs", m.trim_end_matches(';')))
            .filter(|m| !["mock.rs", "ports.rs"].contains(&m.as_str()))
            .collect();
        for m in &declared {
            assert!(listed.contains(&m.as_str()), "module `{m}` is outside this check: list it");
        }
        assert_eq!(declared.len() + 1, listed.len(), "`lib.rs` declares every other file listed: {declared:?}");
    }
}
