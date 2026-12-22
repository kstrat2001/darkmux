//! Apple Silicon at 32 GB and below: extrapolated from `m_series_64`, not measured. Only Medium Long pairs a
//! compactor; elsewhere its weights and KV cache cost more headroom than it saves. Why: #41.

use darkmux_hardware::{HardwareSpec, Platform, RamTier};
use crate::{HeuristicsProvider, Rule, RulesTable};

pub struct Provider;
pub static PROVIDER: Provider = Provider;

const NOTE_EXTRAPOLATED: &str =
    "Provider `m-series-32` rules are extrapolated from the m-series-64 tier (itself derived from \
     the validated 128GB tier) with further reductions for a ~32 GB unified memory budget. Compactor pairing is conservative (only \
     Medium Long); tune down `n_ctx` if you see swap pressure.";

/// Rows are size buckets, columns Fast / Mid / Long.
static RULES: RulesTable = RulesTable([
    // Tiny.
    [Rule::solo(32_000), Rule::solo(64_000), Rule::solo(131_072)],
    // Small.
    [Rule::solo(32_000), Rule::solo(64_000), Rule::solo(131_072)],
    // Medium.
    [Rule::solo(32_000), Rule::solo(64_000), Rule::paired(64_000, 32_000)],
    // Large (50-100B).
    [Rule::solo(16_000), Rule::solo(32_000), Rule::solo(64_000)],
    // Xl (100B+): unlikely to fit reliably.
    [Rule::solo(8_000), Rule::solo(16_000), Rule::solo(32_000)],
]);

impl HeuristicsProvider for Provider {
    fn id(&self) -> &'static str {
        "m-series-32"
    }

    fn is_generic(&self) -> bool {
        false
    }

    fn matches(&self, hw: &HardwareSpec) -> bool {
        matches!(hw.platform, Platform::AppleSilicon) && matches!(hw.ram_tier(), RamTier::Small)
    }

    fn rules(&self) -> &'static RulesTable {
        &RULES
    }

    fn extra_notes(&self) -> &[&'static str] {
        &[NOTE_EXTRAPOLATED]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SizeBucket, TaskClass};

    fn hw_at(ram_gb: u32) -> HardwareSpec {
        HardwareSpec {
            platform: Platform::AppleSilicon,
            arch: "aarch64".into(),
            total_ram_gb: ram_gb,
            physical_cores: 10,
            performance_cores: Some(6),
            efficiency_cores: Some(4),
            has_unified_memory: true,
        }
    }

    #[test]
    fn matches_apple_silicon_at_small_ram_only() {
        assert!(PROVIDER.matches(&hw_at(8)));
        assert!(PROVIDER.matches(&hw_at(16)));
        assert!(PROVIDER.matches(&hw_at(32)));

        assert!(!PROVIDER.matches(&hw_at(33)));
        assert!(!PROVIDER.matches(&hw_at(48)));
        assert!(!PROVIDER.matches(&hw_at(64)));

        assert!(!PROVIDER.matches(&hw_at(96))); // Large tier — m_series_128 claims this
        assert!(!PROVIDER.matches(&hw_at(128))); // Xl tier

        let mut non_as = hw_at(16);
        non_as.platform = Platform::Linux;
        assert!(!PROVIDER.matches(&non_as));

        let mut mac_intel = hw_at(16);
        mac_intel.platform = Platform::MacIntel;
        assert!(!PROVIDER.matches(&mac_intel));
    }

    #[test]
    fn medium_long_has_compactor_with_reduced_ctx() {
        let r = PROVIDER.suggest(SizeBucket::Medium, TaskClass::Long, 262_144);
        assert_eq!(r.primary_n_ctx, 64_000);
        assert!(r.compactor.is_some());
        assert_eq!(r.compactor.as_ref().unwrap().n_ctx, 32_000);
    }

    #[test]
    fn medium_mid_no_compactor() {
        let r = PROVIDER.suggest(SizeBucket::Medium, TaskClass::Mid, 262_144);
        assert_eq!(r.primary_n_ctx, 64_000);
        assert!(r.compactor.is_none());
    }

    #[test]
    fn xl_long_keeps_ctx_minimal() {
        let r = PROVIDER.suggest(SizeBucket::Xl, TaskClass::Long, 262_144);
        assert!(r.primary_n_ctx <= 32_000);
        assert!(r.compactor.is_none());
    }

    #[test]
    fn fast_never_pairs_compactor() {
        for bucket in [
            SizeBucket::Tiny,
            SizeBucket::Small,
            SizeBucket::Medium,
            SizeBucket::Large,
            SizeBucket::Xl,
        ] {
            let r = PROVIDER.suggest(bucket, TaskClass::Fast, 100_000);
            assert!(r.compactor.is_none(), "fast bucket {bucket:?} got compactor");
        }
    }

    #[test]
    fn extra_notes_warn_about_extrapolation() {
        let n = PROVIDER.extra_notes();
        assert!(!n.is_empty());
        assert!(
            n.iter().any(|s| s.contains("extrapolated")),
            "expected extrapolation warning: {n:?}"
        );
    }

    #[test]
    fn extra_notes_do_not_call_the_64gb_tier_validated() {
        // The 64 GB tier is itself extrapolated.
        for n in PROVIDER.extra_notes() {
            assert!(!n.contains("validated 64GB"), "note claims a validated 64GB tier: {n}");
            assert!(n.contains("128GB"), "note should name the validated 128GB root: {n}");
        }
    }

    #[test]
    fn large_no_compactor_anywhere() {
        for task in [TaskClass::Fast, TaskClass::Mid, TaskClass::Long] {
            let r = PROVIDER.suggest(SizeBucket::Large, task, 100_000);
            assert!(r.compactor.is_none(), "large + {task:?} got compactor");
        }
    }

    #[test]
    fn xl_also_no_compactor() {
        for task in [TaskClass::Fast, TaskClass::Mid, TaskClass::Long] {
            let r = PROVIDER.suggest(SizeBucket::Xl, task, 100_000);
            assert!(r.compactor.is_none(), "xl + {task:?} got compactor");
        }
    }

    #[test]
    fn ctx_capped_at_max_context_length() {
        // The table says 64K here.
        let r = PROVIDER.suggest(SizeBucket::Medium, TaskClass::Mid, 20_000);
        assert_eq!(r.primary_n_ctx, 20_000);
    }
}
