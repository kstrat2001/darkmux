//! What loading a model will take. Every estimate assumes one KV cache per loaded model (`streams = 1`): #1286.

use crate::facts::CatalogFact;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Must do no I/O: the catalog is passed in.
pub trait FootprintEstimator {
    /// `None` is unknown: the planner warns ([`crate::plan::Warning::LoadEstimateUnknown`]) and counts 0.
    fn estimate_bytes(
        &self,
        model_key: &str,
        min_ctx: u32,
        catalog: Option<&[CatalogFact]>,
    ) -> Option<u64>;
}

/// Catalog size plus a fixed KV margin per context token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V1Estimator {
    pub kv_bytes_per_ctx_token: u64,
}

impl FootprintEstimator for V1Estimator {
    fn estimate_bytes(
        &self,
        model_key: &str,
        min_ctx: u32,
        catalog: Option<&[CatalogFact]>,
    ) -> Option<u64> {
        let size = catalog?
            .iter()
            .find(|c| c.model_key == model_key)?
            .size_bytes?;
        Some(size + self.kv_bytes_per_ctx_token * u64::from(min_ctx))
    }
}

/// Measured on an M5 Max: runtime buffers and the Metal working set, above weights and KV. Why: #1286.
pub const DEFAULT_TRANSIENT_MARGIN_BYTES: u64 = 750_000_000;

/// From the model's own `config.json`, read by the host adapter. Only full-attention layers hold a KV cache,
/// so a hybrid 35B can cost less per token than a dense 4B. Why: #1286.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchFacts {
    /// Provenance only: not a term in the KV arithmetic.
    pub total_layers: u32,
    /// The layers that hold a KV cache.
    pub full_attention_layers: u32,
    pub kv_heads: u32,
    pub head_dim: u32,
    /// 2 is an fp16 cache.
    pub kv_bytes_per_element: u32,
}

impl ArchFacts {
    /// The leading 2 is K and V.
    pub fn kv_per_token(&self) -> u64 {
        2 * u64::from(self.full_attention_layers)
            * u64::from(self.kv_heads)
            * u64::from(self.head_dim)
            * u64::from(self.kv_bytes_per_element)
    }
}

/// `None` without arch facts, never a [`V1Estimator`] fallback: that would hide the error this one corrects.
/// A caller that wants a fallback composes it in the open. Why: #1286.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchEstimator {
    pub arch: BTreeMap<String, ArchFacts>,
    pub transient_margin_bytes: u64,
}

impl ArchEstimator {
    pub fn new(arch: BTreeMap<String, ArchFacts>) -> Self {
        ArchEstimator { arch, transient_margin_bytes: DEFAULT_TRANSIENT_MARGIN_BYTES }
    }
}

impl FootprintEstimator for ArchEstimator {
    fn estimate_bytes(
        &self,
        model_key: &str,
        min_ctx: u32,
        catalog: Option<&[CatalogFact]>,
    ) -> Option<u64> {
        let arch = self.arch.get(model_key)?;
        let size = catalog?
            .iter()
            .find(|c| c.model_key == model_key)?
            .size_bytes?;
        Some(size + arch.kv_per_token() * u64::from(min_ctx) + self.transient_margin_bytes)
    }
}

/// For tests: fixed answers by model key; an absent key is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FixedEstimator(pub BTreeMap<String, u64>);

impl FootprintEstimator for FixedEstimator {
    fn estimate_bytes(
        &self,
        model_key: &str,
        _min_ctx: u32,
        _catalog: Option<&[CatalogFact]>,
    ) -> Option<u64> {
        self.0.get(model_key).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_estimator_answers_from_its_map() {
        let est = FixedEstimator(BTreeMap::from([("m".to_string(), 42_u64)]));
        assert_eq!(est.estimate_bytes("m", 8_000, None), Some(42));
        assert_eq!(est.estimate_bytes("absent", 8_000, None), None);
    }

    #[test]
    fn v1_estimator_adds_kv_margin_to_catalog_size() {
        let catalog = vec![CatalogFact { model_key: "m".into(), size_bytes: Some(1_000_000) }];
        let est = V1Estimator { kv_bytes_per_ctx_token: 10 };
        assert_eq!(
            est.estimate_bytes("m", 8_000, Some(&catalog)),
            Some(1_000_000 + 10 * 8_000)
        );
    }

    #[test]
    fn v1_estimator_is_unknowable_without_a_catalog_size() {
        let est = V1Estimator { kv_bytes_per_ctx_token: 10 };
        assert_eq!(est.estimate_bytes("m", 8_000, None), None);
        let sizeless = vec![CatalogFact { model_key: "m".into(), size_bytes: None }];
        assert_eq!(est.estimate_bytes("m", 8_000, Some(&sizeless)), None);
        let other = vec![CatalogFact { model_key: "other".into(), size_bytes: Some(1) }];
        assert_eq!(est.estimate_bytes("m", 8_000, Some(&other)), None);
    }

    // `config.json` values probed on an M5 Max: #1286.

    /// 35B MoE, hybrid: 10 of its 40 layers hold a cache.
    fn judge_arch() -> ArchFacts {
        ArchFacts {
            total_layers: 40,
            full_attention_layers: 10,
            kv_heads: 2,
            head_dim: 256,
            kv_bytes_per_element: 2,
        }
    }

    /// Dense 24B.
    fn devstral_arch() -> ArchFacts {
        ArchFacts {
            total_layers: 40,
            full_attention_layers: 40,
            kv_heads: 8,
            head_dim: 128,
            kv_bytes_per_element: 2,
        }
    }

    /// Dense 4B.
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
    fn arch_kv_per_token_matches_probed_configs() {
        // The hybrid 35B is the cheapest per token: 1/8 of the dense 24B, 1/7 of the 4B. Why: #1286.
        assert_eq!(judge_arch().kv_per_token(), 20_480); // 20 KB/token
        assert_eq!(devstral_arch().kv_per_token(), 163_840); // 160 KB/token
        assert_eq!(qwen_4b_arch().kv_per_token(), 147_456); // 144 KB/token
    }

    #[test]
    fn arch_estimator_exact_bytes_from_probed_configs() {
        let est = ArchEstimator::new(BTreeMap::from([
            ("judge".to_string(), judge_arch()),
            ("devstral".to_string(), devstral_arch()),
            ("qwen-4b".to_string(), qwen_4b_arch()),
        ]));
        let catalog = vec![
            CatalogFact { model_key: "judge".into(), size_bytes: Some(17_180_000_000) },
            CatalogFact { model_key: "devstral".into(), size_bytes: Some(13_000_000_000) },
            CatalogFact { model_key: "qwen-4b".into(), size_bytes: Some(2_300_000_000) },
        ];
        // 17.18 GB of weights + 1,342,177,280 bytes of KV + the margin.
        assert_eq!(
            est.estimate_bytes("judge", 65_536, Some(&catalog)),
            Some(17_180_000_000 + 1_342_177_280 + 750_000_000)
        );
        // 5,368,709,120 bytes of KV.
        assert_eq!(
            est.estimate_bytes("devstral", 32_768, Some(&catalog)),
            Some(13_000_000_000 + 5_368_709_120 + 750_000_000)
        );
        // 4,831,838,208 bytes of KV.
        assert_eq!(
            est.estimate_bytes("qwen-4b", 32_768, Some(&catalog)),
            Some(2_300_000_000 + 4_831_838_208 + 750_000_000)
        );
    }

    #[test]
    fn arch_estimator_default_margin_is_probe_measured() {
        let est = ArchEstimator::new(BTreeMap::new());
        assert_eq!(est.transient_margin_bytes, DEFAULT_TRANSIENT_MARGIN_BYTES);
        assert_eq!(DEFAULT_TRANSIENT_MARGIN_BYTES, 750_000_000);
    }

    #[test]
    fn arch_estimator_unknowable_without_arch_facts() {
        let catalog = vec![CatalogFact { model_key: "judge".into(), size_bytes: Some(1) }];
        let est = ArchEstimator::new(BTreeMap::new());
        assert_eq!(est.estimate_bytes("judge", 65_536, Some(&catalog)), None);
    }

    #[test]
    fn arch_estimator_unknowable_without_a_catalog_size() {
        let est = ArchEstimator::new(BTreeMap::from([("judge".to_string(), judge_arch())]));
        assert_eq!(est.estimate_bytes("judge", 65_536, None), None);
        let sizeless = vec![CatalogFact { model_key: "judge".into(), size_bytes: None }];
        assert_eq!(est.estimate_bytes("judge", 65_536, Some(&sizeless)), None);
    }
}
