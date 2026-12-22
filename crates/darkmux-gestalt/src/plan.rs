//! What a plan can do, why, and what must still hold when it runs. Why: #1274.

use crate::ownership::is_darkmux_owned;
use serde::{Deserialize, Serialize};
use std::fmt;

/// A mutation target that cannot name a user's model: [`OwnedTarget::claim`] is the only constructor. No
/// `Deserialize`: a saved plan is a record and cannot be read back into one that runs. Why: #1274, #1284.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnedTarget {
    identifier: String,
}

/// The identifier is user state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignTargetError {
    pub identifier: String,
}

impl fmt::Display for ForeignTargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "\"{}\" is not darkmux-owned (user/operator state) — refused as a mutation target",
            self.identifier
        )
    }
}

impl std::error::Error for ForeignTargetError {}

impl OwnedTarget {
    /// Accepts a `darkmux:*` identifier, or the exact alias this call loads under. Why: #1274.
    pub fn claim(identifier: &str, own_alias: Option<&str>) -> Result<Self, ForeignTargetError> {
        if is_darkmux_owned(identifier) || own_alias == Some(identifier) {
            Ok(Self { identifier: identifier.to_string() })
        } else {
            Err(ForeignTargetError { identifier: identifier.to_string() })
        }
    }

    pub fn identifier(&self) -> &str {
        &self.identifier
    }
}

/// Checked against live state just before the action, since facts are a snapshot: drift aborts and replans.
/// Why: #1274.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Precondition {
    /// A resident that appeared since plan time makes the plan stale.
    NoResidentForModelKey { model_key: String },
    /// A user's copy may stay: only one darkmux owns, or one under `identifier`, makes the plan stale.
    NoOwnedResidentForModelKey { model_key: String, identifier: String },
    /// `at_ctx` is the context seen at plan time, when known.
    ResidentPresent { identifier: String, at_ctx: Option<u64> },
    /// Only on an action that changes nothing.
    None,
}

/// A reconcile is two actions, an Unload and a Load, so that every free runs before any load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Action {
    Load { model_key: String, identifier: String, min_ctx: u32 },
    Unload { target: OwnedTarget },
    Reuse { identifier: String, resident_ctx: u64, min_ctx: u32 },
    Block { model_key: String, resident_identifier: Option<String> },
}

impl Action {
    /// A mutating action must carry a real [`Precondition`].
    pub fn is_mutating(&self) -> bool {
        matches!(self, Action::Load { .. } | Action::Unload { .. })
    }
}

/// Not LRU: the host reports no last-used time (#1257), so eviction follows its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvictionOrder {
    HostReported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    NoResident,
    /// Enough context, or more: never reloaded smaller. Why: #600.
    SufficientCtxResident,
    /// On both halves of a reconcile. Why: #1135, #1271.
    InsufficientCtx,
    /// On the Unload that replaces that copy, or on the Load beside it when a sibling seat addresses it.
    /// Why: #3074, #3076.
    OtherOwnedCopy { identifier: String },
    /// A user's copy has an unknown load config, so darkmux loads its own beside it. Why: #1274.
    ForeignDuplicateLoadAlongside { foreign_identifier: String },
    /// `limit_bytes` is the pool's headroom after every planned free: the user's copy may not be freed. Why: #1274.
    ForeignDuplicateNoCapacity {
        foreign_identifier: String,
        foreign_bytes: Option<u64>,
        est_bytes: u64,
        limit_bytes: u64,
    },
    /// Refused before a load can hang. Why: #1276.
    UnknownModelKey { nearest: Vec<String> },
    NoLongerDesired,
    /// `seats` is sorted. Why: #1279.
    LastWanterReleased { seats: Vec<String> },
    /// `budget_bytes` is the limit that bound: the budget (#1243), or the pool's free bytes (#1140).
    BudgetEvict {
        freeing_bytes: u64,
        need_bytes: u64,
        budget_bytes: u64,
        eviction_order: EvictionOrder,
    },
    /// No eviction would make it fit. A model larger than the whole budget is refused for both intents. Why: #1243.
    BudgetRefuse { est_bytes: u64, budget_bytes: u64 },
    /// The resident is in use, by another command or by an earlier decision in this plan: #1487, #2669.
    /// `clearable` is false for the second, which no retry can clear: #2672.
    ClaimedResidentInsufficientCtx { identifier: String, resident_ctx: u64, min_ctx: u32, clearable: bool },
    /// It would fit if the utility model were released, which no plan does. Why: #3008.
    UtilityHeldResident { identifier: String, held_bytes: u64, est_bytes: u64, over_bytes: u64, budget_bytes: u64 },
}

/// For display only: plan data stays in exact bytes.
fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::NoResident => {
                write!(f, "no resident shares this modelKey — loading fresh")
            }
            Reason::SufficientCtxResident => write!(
                f,
                "a darkmux-managed resident already satisfies the context minimum — reusing it (a larger load is never reloaded down)"
            ),
            Reason::InsufficientCtx => write!(
                f,
                "the resident context is below the required minimum — the stale instance is unloaded in the free phase and reloaded at the required context in the load phase (silently reusing the wrong context is the #1135 bug class)"
            ),
            Reason::OtherOwnedCopy { identifier } => write!(
                f,
                "the darkmux-managed instance \"{identifier}\" of this model is loaded under a different identifier than the one this seat addresses, so this seat never reuses it (its context may be ample; that is not why it is touched)"
            ),
            Reason::ForeignDuplicateLoadAlongside { foreign_identifier } => write!(
                f,
                "user-loaded instance \"{foreign_identifier}\" of the needed model is resident, but its load configuration is unknown (the #1135 ghost) — never reused; loading darkmux's own namespaced copy alongside it (absolute namespace ownership, #1274)"
            ),
            Reason::ForeignDuplicateNoCapacity {
                foreign_identifier,
                foreign_bytes,
                est_bytes,
                limit_bytes,
            } => fmt_foreign_no_capacity(f, foreign_identifier, *foreign_bytes, *est_bytes, *limit_bytes),
            Reason::UnknownModelKey { nearest } => fmt_unknown_model_key(f, nearest),
            Reason::NoLongerDesired => write!(
                f,
                "this darkmux-owned resident is not in the desired set — unloading (exclusive-scope reconciliation, pass 1)"
            ),
            Reason::LastWanterReleased { seats } => write!(
                f,
                "every seat wanting this resident has released it (seats: {}) — unloading once (#1279 refcount)",
                seats.join(", ")
            ),
            Reason::BudgetEvict { freeing_bytes, need_bytes, budget_bytes, eviction_order } => write!(
                f,
                "evicting an idle darkmux-owned resident in {} to free {freeing_bytes} bytes toward {need_bytes} bytes of pending loads under a {budget_bytes}-byte limit (#1243/#1140)",
                eviction_order.describe()
            ),
            Reason::BudgetRefuse { est_bytes, budget_bytes } => write!(
                f,
                "an estimated {est_bytes}-byte load cannot be satisfied within the {budget_bytes}-byte AI RAM budget by any eviction of darkmux-owned residents — refused (#1243, applies to every caller intent)"
            ),
            Reason::ClaimedResidentInsufficientCtx { identifier, resident_ctx, min_ctx, clearable } => {
                fmt_claimed_resident(f, identifier, *resident_ctx, *min_ctx, *clearable)
            }
            Reason::UtilityHeldResident { identifier, held_bytes, est_bytes, over_bytes, budget_bytes } => write!(
                f,
                "an estimated {} load exceeds the {} AI RAM budget by {}; it would fit if the utility model \"{identifier}\" ({}, held resident by policy) were released. Lasting remedies: a smaller `internal.utility` model or context, or a larger budget (`darkmux machine eject` releases it only until the next dispatch's compactor preflight reloads it)",
                gb(*est_bytes),
                gb(*budget_bytes),
                gb(*over_bytes),
                gb(*held_bytes)
            ),
        }
    }
}

impl EvictionOrder {
    fn describe(self) -> &'static str {
        match self {
            EvictionOrder::HostReported => {
                "host-reported order (no recency fact exists yet: this is not LRU)"
            }
        }
    }
}

fn fmt_foreign_no_capacity(
    f: &mut fmt::Formatter<'_>,
    foreign_identifier: &str,
    foreign_bytes: Option<u64>,
    est_bytes: u64,
    limit_bytes: u64,
) -> fmt::Result {
    match foreign_bytes {
        Some(b) => write!(
            f,
            "user-loaded instance \"{foreign_identifier}\" of the needed model occupies {}",
            gb(b)
        )?,
        None => write!(
            f,
            "user-loaded instance \"{foreign_identifier}\" of the needed model occupies an unknown amount of memory"
        )?,
    }
    write!(
        f,
        "; eject it (`lms unload \"{foreign_identifier}\"`) or load it via darkmux: darkmux never touches user state (absolute namespace ownership, #1274), and its own estimated {} copy cannot fit alongside within the {} of pool headroom left after every planned free",
        gb(est_bytes),
        gb(limit_bytes)
    )
}

fn fmt_unknown_model_key(f: &mut fmt::Formatter<'_>, nearest: &[String]) -> fmt::Result {
    write!(
        f,
        "the model key is not in the host catalog: refused before any load attempt could hang or prompt a download (#1276)"
    )?;
    if !nearest.is_empty() {
        write!(f, "; nearest catalog keys: {}", nearest.join(", "))?;
    }
    Ok(())
}

/// The advice depends on whether waiting can clear the claim.
fn fmt_claimed_resident(
    f: &mut fmt::Formatter<'_>,
    identifier: &str,
    resident_ctx: u64,
    min_ctx: u32,
    clearable: bool,
) -> fmt::Result {
    write!(
        f,
        "\"{identifier}\" shares this model key but is resident at {resident_ctx} context, below the {min_ctx} this placement needs: it is already claimed"
    )?;
    if clearable {
        write!(
            f,
            " (a live pinned dispatch, same-process or a concurrent darkmux command), so it is never unloaded to reconcile; wait for the claim to clear (a concurrent acquirer racing for this same identifier resolves this automatically once its own load lands: #2672), or lower this placement's own minimum context to {resident_ctx} or below so it reuses the resident as-is instead of reconciling: pointing it at a DIFFERENT identifier does NOT help: residency is decided by model key, not identifier, so an aliased placement collides with this identical claimed resident just the same (#2669)"
        )
    } else {
        write!(
            f,
            " by ANOTHER placement already targeting it earlier in this SAME plan, so it is never unloaded to reconcile; this can never resolve by waiting: the plan is decided from one fixed snapshot, so retrying regenerates the identical collision every time (#2672): lower this placement's own minimum context to {resident_ctx} or below so it reuses the resident as-is instead of reconciling"
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedAction {
    pub action: Action,
    pub reason: Reason,
    pub precondition: Precondition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Warning {
    /// The load is still planned: the operator asked for it. Why: #1243.
    BudgetExceededOperatorOverride {
        est_new_bytes: u64,
        darkmux_resident_bytes: u64,
        budget_bytes: u64,
    },
    /// Reused at a larger context than was asked: #1257.
    CtxDivergence { identifier: String, requested: u32, resident: u64 },
    /// Counted as 0 against the budget.
    ResidentBytesUnknown { identifier: String },
    /// A user's copy of a wanted model, never reused; `None` when its size is unknown. Why: #1274.
    ForeignDuplicateResident { foreign_identifier: String, est_bytes: Option<u64> },
    /// Counted as 0 against the budget and the pool.
    LoadEstimateUnknown { model_key: String },
}

/// Every Block first, so a refused plan changes nothing (#2674); then every Unload, in host order; then Loads
/// and Reuses, in input order. Memory is freed before it is taken.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Plan {
    pub actions: Vec<PlannedAction>,
    /// Left empty by [`crate::planner::plan_acquire`]: a caller adds the list [`crate::desired::ingest`] returns.
    pub quarantined: Vec<crate::desired::Quarantined>,
    /// User residents left alone and unused, in host order. Empty under an Additive scope.
    pub user_state_respected: Vec<String>,
    /// Emission order: per-desired decision warnings first (in desired-input
    /// order), then pass-1 warnings, then budget/headroom warnings.
    pub warnings: Vec<Warning>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_target_claims_namespaced() {
        let t = OwnedTarget::claim("darkmux:m", None).expect("namespaced claims");
        assert_eq!(t.identifier(), "darkmux:m");
    }

    #[test]
    fn owned_target_claims_exact_alias() {
        let t = OwnedTarget::claim("custom", Some("custom")).expect("own alias claims");
        assert_eq!(t.identifier(), "custom");
    }

    #[test]
    fn owned_target_refuses_foreign() {
        // Why: #1274, #1284.
        let err = OwnedTarget::claim("their-model", None).unwrap_err();
        assert_eq!(err.identifier, "their-model");
        // Another alias is not this call's own.
        assert!(OwnedTarget::claim("their-model", Some("custom")).is_err());
    }

    #[test]
    fn budget_evict_display_is_honest_about_ordering() {
        let r = Reason::BudgetEvict {
            freeing_bytes: 20,
            need_bytes: 15,
            budget_bytes: 30,
            eviction_order: EvictionOrder::HostReported,
        };
        let s = r.to_string();
        assert!(s.contains("host-reported order"), "{s}");
        assert!(!s.contains("LRU eviction"), "{s}");
    }

    #[test]
    fn reason_display_renders_every_variant() {
        let all = vec![
            Reason::NoResident,
            Reason::SufficientCtxResident,
            Reason::InsufficientCtx,
            Reason::ForeignDuplicateLoadAlongside { foreign_identifier: "m-manual".into() },
            Reason::ForeignDuplicateNoCapacity {
                foreign_identifier: "m-manual".into(),
                foreign_bytes: Some(30_000_000_000),
                est_bytes: 15_000_000_000,
                limit_bytes: 10_000_000_000,
            },
            Reason::ForeignDuplicateNoCapacity {
                foreign_identifier: "m-manual".into(),
                foreign_bytes: None,
                est_bytes: 15_000_000_000,
                limit_bytes: 10_000_000_000,
            },
            Reason::UnknownModelKey { nearest: vec!["qwen3-4b".into()] },
            Reason::NoLongerDesired,
            Reason::LastWanterReleased { seats: vec!["a".into(), "b".into()] },
            Reason::BudgetEvict {
                freeing_bytes: 1,
                need_bytes: 2,
                budget_bytes: 3,
                eviction_order: EvictionOrder::HostReported,
            },
            Reason::BudgetRefuse { est_bytes: 22, budget_bytes: 8 },
            Reason::ClaimedResidentInsufficientCtx {
                identifier: "darkmux:m".into(),
                resident_ctx: 32_000,
                min_ctx: 68_000,
                clearable: true,
            },
            Reason::ClaimedResidentInsufficientCtx {
                identifier: "darkmux:m".into(),
                resident_ctx: 32_000,
                min_ctx: 68_000,
                clearable: false,
            },
        ];
        for r in &all {
            assert!(!r.to_string().is_empty(), "{r:?} renders");
        }
        {
            let clearable = Reason::ClaimedResidentInsufficientCtx {
                identifier: "darkmux:m".into(),
                resident_ctx: 32_000,
                min_ctx: 68_000,
                clearable: true,
            }
            .to_string();
            let not_clearable = Reason::ClaimedResidentInsufficientCtx {
                identifier: "darkmux:m".into(),
                resident_ctx: 32_000,
                min_ctx: 68_000,
                clearable: false,
            }
            .to_string();
            assert!(
                clearable.contains("wait for the claim to clear"),
                "the clearable case must still advise waiting: {clearable}"
            );
            assert!(
                !not_clearable.contains("wait for the claim to clear"),
                "the non-clearable (same-plan collision) case must NEVER advise waiting — \
                 retrying regenerates the identical Block: {not_clearable}"
            );
            assert!(
                not_clearable.contains("never resolve by waiting"),
                "the non-clearable case must say so plainly: {not_clearable}"
            );
        }
        let s = Reason::ForeignDuplicateNoCapacity {
            foreign_identifier: "m-manual".into(),
            foreign_bytes: Some(30_000_000_000),
            est_bytes: 15_000_000_000,
            limit_bytes: 10_000_000_000,
        }
        .to_string();
        assert!(s.contains("\"m-manual\""), "{s}");
        assert!(s.contains("occupies 30.0 GB"), "{s}");
        assert!(s.contains("lms unload"), "{s}");
        assert!(s.contains("load it via darkmux"), "{s}");
        assert!(
            Reason::ForeignDuplicateLoadAlongside { foreign_identifier: "m-manual".into() }
                .to_string()
                .contains("never reused")
        );
        assert!(
            Reason::UnknownModelKey { nearest: vec!["qwen3-4b".into()] }
                .to_string()
                .contains("qwen3-4b")
        );
    }

    #[test]
    fn reason_display_propagates_a_failing_writer() {
        struct Refuses;
        impl fmt::Write for Refuses {
            fn write_str(&mut self, _: &str) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        let multi_part = [
            Reason::ForeignDuplicateNoCapacity {
                foreign_identifier: "m-manual".into(),
                foreign_bytes: Some(1),
                est_bytes: 2,
                limit_bytes: 3,
            },
            Reason::ForeignDuplicateNoCapacity {
                foreign_identifier: "m-manual".into(),
                foreign_bytes: None,
                est_bytes: 2,
                limit_bytes: 3,
            },
            Reason::UnknownModelKey { nearest: vec!["k".into()] },
            Reason::ClaimedResidentInsufficientCtx {
                identifier: "darkmux:m".into(),
                resident_ctx: 1,
                min_ctx: 2,
                clearable: true,
            },
        ];
        for r in &multi_part {
            assert!(fmt::write(&mut Refuses, format_args!("{r}")).is_err(), "{r:?}");
        }
    }

    #[test]
    fn plan_serializes_for_artifacts() {
        let plan = Plan {
            actions: vec![PlannedAction {
                action: Action::Unload { target: OwnedTarget::claim("darkmux:m", None).unwrap() },
                reason: Reason::NoLongerDesired,
                precondition: Precondition::ResidentPresent {
                    identifier: "darkmux:m".into(),
                    at_ctx: Some(8_000),
                },
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&plan).expect("plan serializes");
        assert!(json.contains("darkmux:m"), "{json}");
    }
}
