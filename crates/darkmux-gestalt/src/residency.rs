//! What acquiring a placement does about the current residents. The dispatch preflight still has its own rule:
//! #2985.

use crate::desired::Placement;
use crate::facts::ResidentFact;
use crate::ownership::{ctx_sufficient, is_darkmux_owned, is_own_instance};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResidencyDecision {
    LoadFresh,
    /// Carries the actual context, so a caller can report it when it differs from the declared one.
    Reuse { identifier: String, resident_ctx: u64 },
    /// Too small a context is never reused (#1135), and a second load of the same weights can run out of
    /// memory (#1271).
    Reconcile { stale_identifier: String, stale_ctx: u64 },
    /// Another `darkmux:` copy, under a name this seat does not address: replaced, unless a sibling seat uses it.
    /// Why: #3074, #3076.
    OtherOwnedCopy { other_identifier: String, other_ctx: u64 },
    /// A user's copy: its load config is unknown, so it is never reused, and it is never touched. Why: #1274.
    ForeignDuplicate { foreign_identifier: String },
}

/// Matches on the model key, not the identifier: a machine may not hold the same weights twice (#1271). Only the
/// instance [`is_own_instance`] names is reusable (#3074), and a user's copy is never a candidate (#1274).
pub fn decide_residency(residents: &[ResidentFact], p: &Placement) -> ResidencyDecision {
    let same_key = || residents.iter().filter(|r| r.model_key == p.model_key);
    let exact = residents.iter().find(|r| is_own_instance(&r.identifier, &r.model_key, &p.model_key, &p.identifier));
    let other_owned = same_key().find(|r| is_darkmux_owned(&r.identifier));
    if let Some(found) = exact {
        return if ctx_sufficient(found.ctx, p.min_ctx) {
            ResidencyDecision::Reuse {
                identifier: found.identifier.clone(),
                resident_ctx: found.ctx,
            }
        } else {
            ResidencyDecision::Reconcile {
                stale_identifier: found.identifier.clone(),
                stale_ctx: found.ctx,
            }
        };
    }
    if let Some(other) = other_owned {
        return ResidencyDecision::OtherOwnedCopy {
            other_identifier: other.identifier.clone(),
            other_ctx: other.ctx,
        };
    }
    match same_key().next() {
        Some(foreign) => {
            ResidencyDecision::ForeignDuplicate { foreign_identifier: foreign.identifier.clone() }
        }
        None => ResidencyDecision::LoadFresh,
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    fn resident(identifier: &str, model_key: &str, ctx: u64) -> ResidentFact {
        ResidentFact {
            identifier: identifier.to_string(),
            model_key: model_key.to_string(),
            ctx,
            est_bytes: Some(14_000_000_000),
            parallel: 0,
        }
    }

    fn placement(model_key: &str, min_ctx: u32, explicit: Option<&str>) -> Placement {
        Placement {
            model_key: model_key.to_string(),
            identifier: crate::ownership::namespaced_identifier(model_key, explicit),
            min_ctx,
            seat: "test".to_string(),
        }
    }

    #[test]
    fn load_fresh_when_no_resident_shares_model_key() {
        let p = placement("devstral", 32_768, None);
        assert_eq!(decide_residency(&[], &p), ResidencyDecision::LoadFresh);
    }

    #[test]
    fn reuse_when_darkmux_owned_sufficient() {
        let residents = vec![resident("darkmux:devstral", "devstral", 40_960)];
        let p = placement("devstral", 32_768, None);
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reuse { identifier: "darkmux:devstral".into(), resident_ctx: 40_960 }
        );
    }

    #[test]
    fn reconcile_when_darkmux_owned_insufficient() {
        // Why: #1271.
        let residents = vec![resident("darkmux:devstral", "devstral", 20_000)];
        let p = placement("devstral", 32_768, None);
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reconcile {
                stale_identifier: "darkmux:devstral".into(),
                stale_ctx: 20_000,
            }
        );
    }

    #[test]
    fn foreign_duplicate_when_foreign_shares_model_key() {
        // It has enough context and is still never reused. Why: #1274.
        let residents = vec![resident("devstral-manual", "devstral", 40_960)];
        let p = placement("devstral", 32_768, None);
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::ForeignDuplicate { foreign_identifier: "devstral-manual".into() }
        );
    }

    #[test]
    fn explicit_alias_sufficient_reuses_not_blocked() {
        let residents = vec![resident("custom", "devstral", 32_768)];
        let p = placement("devstral", 32_768, Some("custom"));
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reuse { identifier: "custom".into(), resident_ctx: 32_768 }
        );
    }

    #[test]
    fn explicit_alias_insufficient_reconciles() {
        let residents = vec![resident("custom", "devstral", 20_000)];
        let p = placement("devstral", 32_768, Some("custom"));
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reconcile { stale_identifier: "custom".into(), stale_ctx: 20_000 }
        );
    }

    #[test]
    fn foreign_first_no_longer_shadows_darkmux_copy() {
        // Why: #1274.
        let residents = vec![
            resident("devstral-manual", "devstral", 40_960),
            resident("darkmux:devstral", "devstral", 20_000),
        ];
        let p = placement("devstral", 32_768, None);
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reconcile {
                stale_identifier: "darkmux:devstral".into(),
                stale_ctx: 20_000,
            }
        );
    }

    #[test]
    fn foreign_duplicate_only_when_no_owned_resident() {
        let residents = vec![
            resident("devstral-manual", "devstral", 20_000),
            resident("darkmux:devstral", "devstral", 40_960),
        ];
        let p = placement("devstral", 32_768, None);
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reuse { identifier: "darkmux:devstral".into(), resident_ctx: 40_960 }
        );
    }

    #[test]
    fn first_match_darkmux_stale_reconciles_despite_later_foreign() {
        let residents = vec![
            resident("darkmux:devstral", "devstral", 20_000),
            resident("devstral-manual", "devstral", 40_960),
        ];
        let p = placement("devstral", 32_768, None);
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reconcile {
                stale_identifier: "darkmux:devstral".into(),
                stale_ctx: 20_000,
            }
        );
    }

    #[test]
    fn other_darkmux_copy_is_not_a_reuse_candidate() {
        // Its context would suffice, but the seat never reaches it. Why: #3074.
        let p = placement("m", 32_000, Some("darkmux:m"));
        let big_other = vec![resident("darkmux:other", "m", 100_000)];
        assert_eq!(
            decide_residency(&big_other, &p),
            ResidencyDecision::OtherOwnedCopy {
                other_identifier: "darkmux:other".into(),
                other_ctx: 100_000
            }
        );
        let both = vec![resident("darkmux:other", "m", 100_000), resident("darkmux:m", "m", 4_096)];
        assert_eq!(
            decide_residency(&both, &p),
            ResidencyDecision::Reconcile { stale_identifier: "darkmux:m".into(), stale_ctx: 4_096 }
        );
    }

    #[test]
    fn exact_identifier_wins_over_earlier_darkmux_copy() {
        // Why: #3074.
        let p = placement("m", 32_000, Some("darkmux:m"));
        let residents =
            vec![resident("darkmux:other", "m", 4_096), resident("darkmux:m", "m", 100_000)];
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reuse { identifier: "darkmux:m".into(), resident_ctx: 100_000 }
        );
    }

    // LM Studio may list a variant's load under its base key. Why: #3652.

    #[test]
    fn a_variant_id_reuses_its_own_load_reported_under_the_base_key() {
        let residents = vec![resident("darkmux:qwen/qwen3.8-27b@4bit", "qwen/qwen3.8-27b", 262_144)];
        let p = placement("qwen/qwen3.8-27b@4bit", 262_144, None);
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reuse { identifier: "darkmux:qwen/qwen3.8-27b@4bit".into(), resident_ctx: 262_144 }
        );
    }

    #[test]
    fn a_path_id_reconciles_its_own_undersized_load() {
        let residents =
            vec![resident("darkmux:lmstudio-community/Qwen3-Coder-30B-MLX-4bit", "qwen3-coder-30b", 4_096)];
        let p = placement("lmstudio-community/Qwen3-Coder-30B-MLX-4bit", 32_768, None);
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::Reconcile {
                stale_identifier: "darkmux:lmstudio-community/Qwen3-Coder-30B-MLX-4bit".into(),
                stale_ctx: 4_096,
            }
        );
    }

    #[test]
    fn an_opt_out_identifier_on_another_model_is_not_ours() {
        let residents = vec![resident("custom", "phi-4", 32_768)];
        let p = placement("devstral", 32_768, Some("custom"));
        assert_eq!(decide_residency(&residents, &p), ResidencyDecision::LoadFresh);
    }

    #[test]
    fn a_load_named_by_its_own_key_is_never_ours() {
        // LM Studio names a load made without an identifier by its model key. Why: #3652.
        let residents = vec![resident("devstral", "devstral", 4_096)];
        let p = placement("devstral", 32_768, Some("devstral"));
        assert_eq!(
            decide_residency(&residents, &p),
            ResidencyDecision::ForeignDuplicate { foreign_identifier: "devstral".into() }
        );
    }

    #[test]
    fn an_explicit_darkmux_identifier_left_on_another_model_is_not_reused() {
        // The operator changed the model's `id` and kept the alias, so the old model is still loaded. Why: #3652.
        let residents = vec![resident("darkmux:coder", "qwen3.6-27b", 262_144)];
        let p = placement("qwen/qwen3.8-27b", 32_768, Some("darkmux:coder"));
        assert_eq!(decide_residency(&residents, &p), ResidencyDecision::LoadFresh);
    }

    #[test]
    fn an_explicit_identifier_never_reuses_another_quantization_under_the_base_key() {
        // The id went from `q@8bit` to `q@4bit`, and LM Studio may list the 8bit load as `q`. Why: #3652.
        for alias in ["darkmux:coder", "my-coder"] {
            let residents = vec![resident(alias, "q", 262_144)];
            let p = placement("q@4bit", 32_768, Some(alias));
            assert_eq!(decide_residency(&residents, &p), ResidencyDecision::LoadFresh, "{alias}");
        }
    }
}
