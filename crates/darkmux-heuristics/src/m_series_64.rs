//! Apple Silicon at 33-64 GB: derived from the 128 GB tier, not measured. 262K with a 120K compactor does
//! not reliably fit beside macOS and apps here. Why: #3952.

use darkmux_hardware::{HardwareSpec, Platform, RamTier};
use crate::{HeuristicsProvider, Rule, RulesTable};

pub struct Provider;
pub static PROVIDER: Provider = Provider;

const NOTE_DERIVED: &str =
    "Provider `m-series-64` rules are extrapolated from the validated 128GB tier — \
     not independently measured. Treat n_ctx values as starting points; tune down \
     if you see swap pressure or load failures.";

/// Rows are size buckets, columns Fast / Mid / Long.
static RULES: RulesTable = RulesTable([
    // Tiny: as at 128 GB; memory does not bound its context.
    [Rule::solo(32_000), Rule::solo(64_000), Rule::solo(131_072)],
    // Small: as at 128 GB.
    [Rule::solo(32_000), Rule::solo(64_000), Rule::solo(131_072)],
    // Medium: 131K + 64K takes about the memory 101K + 68K does at 128 GB.
    [Rule::solo(32_000), Rule::paired(64_000, 32_000), Rule::paired(131_072, 64_000)],
    // Large (50-100B): no compactor on Mid; Long is tight.
    [Rule::solo(32_000), Rule::solo(32_000), Rule::paired(64_000, 32_000)],
    // Xl (100B+): Mid and Long are likely to run out of memory.
    [Rule::solo(16_000), Rule::solo(32_000), Rule::solo(32_000)],
]);

impl HeuristicsProvider for Provider {
    fn id(&self) -> &'static str {
        "m-series-64"
    }

    fn is_generic(&self) -> bool {
        false
    }

    fn matches(&self, hw: &HardwareSpec) -> bool {
        matches!(hw.platform, Platform::AppleSilicon) && matches!(hw.ram_tier(), RamTier::Medium)
    }

    fn rules(&self) -> &'static RulesTable {
        &RULES
    }

    fn extra_notes(&self) -> &[&'static str] {
        &[NOTE_DERIVED]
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
            physical_cores: 12,
            performance_cores: Some(8),
            efficiency_cores: Some(4),
            has_unified_memory: true,
        }
    }

    #[test]
    fn matches_apple_silicon_at_medium_ram_only() {
        assert!(PROVIDER.matches(&hw_at(64)));
        assert!(PROVIDER.matches(&hw_at(48)));
        assert!(!PROVIDER.matches(&hw_at(96))); // Large tier — 128 provider claims this
        assert!(!PROVIDER.matches(&hw_at(16))); // Small tier — m_series_32 claims this
    }

    #[test]
    fn medium_long_is_smaller_than_128_tier_bigctx() {
        let r = PROVIDER.suggest(SizeBucket::Medium, TaskClass::Long, 262_144);
        // 262K at 128 GB.
        assert_eq!(r.primary_n_ctx, 131_072);
        assert!(r.compactor.is_some());
        assert!(r.compactor.as_ref().unwrap().n_ctx < 120_000);
    }

    #[test]
    fn xl_long_keeps_ctx_minimal() {
        let r = PROVIDER.suggest(SizeBucket::Xl, TaskClass::Long, 262_144);
        assert!(r.primary_n_ctx <= 32_000);
        assert!(r.compactor.is_none());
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
}
