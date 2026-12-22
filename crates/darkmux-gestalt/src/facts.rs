//! Snapshots of the host: each action's [`crate::plan::Precondition`] is checked against live state before it
//! runs. Why: #1274.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `Vec<ResidentFact>` order is the host's, and it decides which copy is taken and which is evicted first:
/// an adapter must not sort it. Why: #1243.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidentFact {
    pub identifier: String,
    /// The weights' identity, which residency matches on.
    pub model_key: String,
    /// 0 is unknown and compares as a tiny load: at worst a reload, never a silent wrong context. Why: #1135.
    pub ctx: u64,
    /// `None` warns under a budget ([`crate::plan::Warning::ResidentBytesUnknown`]) and counts 0.
    pub est_bytes: Option<u64>,
    /// Requests this instance serves at once, as the host declares. 0 is unknown: read it as 1, never as unbounded.
    /// Why: #2772.
    pub parallel: u32,
}

/// What the unknown-model refusal reads: #1276.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogFact {
    pub model_key: String,
    /// On disk.
    pub size_bytes: Option<u64>,
}

/// `unified` on Apple Silicon, `system-ram` and `gpu0-vram` on a CUDA box. The core branches on pools, never on
/// the platform. Why: #1274.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PoolId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolFact {
    pub capacity_bytes: u64,
    pub available_bytes: u64,
}

pub type Pools = BTreeMap<PoolId, PoolFact>;

/// Counts only darkmux-owned residents, never user loads. Why: #1243.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Budget {
    pub max_darkmux_bytes: Option<u64>,
}

/// An automatic path never breaches the budget; an operator's command warns and proceeds. Why: #1243, #44.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallerIntent {
    Auto,
    OperatorExplicit,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Facts {
    pub residents: Vec<ResidentFact>,
    /// `None` skips the unknown-model check, never fails it: #1276.
    pub catalog: Option<Vec<CatalogFact>>,
    pub pools: Pools,
    pub budget: Budget,
    /// The `internal.utility` model's identifier. No plan unloads it, and a caller that leaves this `None` gives
    /// that up; only `darkmux machine eject` releases it. Why: #3008.
    pub utility_binding: Option<String>,
}
