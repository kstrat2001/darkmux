//! Global memory ledger: per resident model, potential (the commitment) vs current (the footprint), and its color.
//! Why, and the binding observer-effect constraints: #1286.

use crate::gestalt_host::lms_host::{run_bounded, StdoutMode};
use crate::gestalt_host::{ArchFactsReader, GgufFactsReader};
use darkmux_gestalt::{
    ArchEstimator, ArchFacts, CatalogFact, Deadline, FootprintEstimator, ModelArch, V1Estimator,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

/// Ledger payload schema version (contract 5); what each bump changed: #1819, #1821, #1854, #3450.
pub const LEDGER_SCHEMA_VERSION: &str = "2.2";

/// Why a named fp16 default, not a guess from weight quantization: #1286, #1257.
pub const KV_BYTES_PER_ELEMENT_V1: u32 = 2;

/// The KV rate used when neither `config.json` nor the GGUF header can be read: #1820.
/// Why phi-4's dense rate (2 x 40 layers x 10 kv_heads x 128 x 2 bytes): #1819.
pub const V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN: u64 = 204_800;

/// Why tiered by catalog size, and where it still under-reserves (pre-GQA attention): #1819.
const FALLBACK_KV_TIERS: [(u64, u64); 3] = [
    (15 * 1024 * 1024 * 1024, V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN), // ≤15 GiB: phi-4 class
    (45 * 1024 * 1024 * 1024, 327_680),                            // ≤45 GiB: 70B/72B class
    (u64::MAX, 409_600),                                           // above: 123B class and up
];

pub fn fallback_kv_rate_for_size(size_bytes: u64) -> u64 {
    FALLBACK_KV_TIERS
        .iter()
        .find(|(ceiling, _)| size_bytes <= *ceiling)
        .map(|(_, rate)| *rate)
        .unwrap_or(409_600)
}

/// Why 5 s: two calls still fit the serve daemon's 30 s request timeout: #1276.
const LMS_PROBE_BOUND: Duration = Duration::from_secs(5);

const SYS_PROBE_BOUND: Duration = Duration::from_secs(3);

// Why swap in use is a row, never a red trigger: #3907.

/// Why 15, and why "margin", not "free": #1286, #1821.
pub const MARGIN_PERCENT_RED: u64 = 15;

const SHRINK_CTX_FLOOR: u64 = 4096;


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum LedgerState {
    Green,
    Amber,
    Red,
    /// Not decidable from this snapshot (unpriceable model, no limit, …) —
    /// surfaced honestly instead of defaulting to green.
    #[serde(other)]
    Unknown,
}

impl LedgerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            LedgerState::Green => "green",
            LedgerState::Amber => "amber",
            LedgerState::Red => "red",
            LedgerState::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum Owner {
    /// `darkmux:*`-namespaced instance (darkmux-managed).
    Darkmux,
    /// Everything else — user state (the namespace contract).
    User,
    /// (#3035) A value a newer darkmux wrote that this build does not know.
    /// Never written by this build; read, never treated as any known value.
    #[serde(other)]
    Unknown,
}

/// How CURRENT bytes were attributed to models — a first-class field so a
/// degraded attribution is visible in the output itself (#1286: never
/// silently precise).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum Attribution {
    /// One inference worker per resident: workers rank-matched to models
    /// (largest RSS ↔ largest potential).
    PerProcess,
    /// Worker count ≠ resident count: the worker TOTAL is split across
    /// models proportional to potential (weights when unpriceable).
    Estimated,
    /// Worker enumeration failed or found nothing — current is unknown.
    Unavailable,
    /// (#3035) A value a newer darkmux wrote that this build does not know.
    /// Never written by this build; read, never treated as any known value.
    #[serde(other)]
    Unknown,
}

/// Logger-style severity for a [`LedgerMessage`] (#1821) — the channel the
/// old `warnings: Vec<String>` never had. Every entry rendered amber
/// regardless of what it said, so a DISCLOSURE (the #1819 estimate note —
/// working as designed, permanently true on a machine with a GGUF resident)
/// lit the same WARN lamp as a real degradation.
///
/// Named `info`, not `note`: `darkmux flow note` is an existing verb for
/// the orchestrator dashboard, and reusing the word here would give one
/// term two meanings inside the same product (the same collision class as
/// compactor/compressor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// A disclosure — nothing degraded, working as documented. The #1819
    /// estimate note lives here: an ESTIMATED model is priced by its own
    /// stated convention, not a fault.
    Info,
    /// A real degradation — the answer is worse than it would be without
    /// this condition (e.g. an unpriceable resident undercounts the sum).
    Warn,
    /// The reading itself is untrustworthy — a probe or enumeration
    /// failure (gather failed, LMStudio unreachable, worker enumeration
    /// came back empty for reasons other than "no workers").
    Error,
    /// (#3035) A value a newer darkmux wrote that this build does not know.
    /// Never written by this build; read, never treated as any known value.
    #[serde(other)]
    Unknown,
}

/// One entry in [`ModelLedger::messages`] (#1821) — replaces the old
/// `warnings: Vec<String>`. See [`Severity`] for the three levels and
/// [`LEDGER_SCHEMA_VERSION`]'s 2.0 changelog entry for why this was a
/// breaking rename rather than an additive field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct LedgerMessage {
    pub severity: Severity,
    pub text: String,
}

impl LedgerMessage {
    pub fn info(text: impl Into<String>) -> Self {
        LedgerMessage { severity: Severity::Info, text: text.into() }
    }
    pub fn warn(text: impl Into<String>) -> Self {
        LedgerMessage { severity: Severity::Warn, text: text.into() }
    }
    pub fn error(text: impl Into<String>) -> Self {
        LedgerMessage { severity: Severity::Error, text: text.into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum LimitSource {
    /// The #1243 AI-RAM budget (not yet wired into `config.json` on main —
    /// this arm activates when that field lands).
    Budget,
    /// Fallback: the physical unified-pool capacity (documented — see the
    /// module docs).
    PhysicalPool,
    /// No budget and no readable pool — no limit to color against.
    #[serde(other)]
    Unknown,
}

/// Where a row's `potential_bytes` came from (#1819) — the provenance field
/// that makes a labeled estimate distinguishable from a measurement
/// everywhere the potential figure appears (row chip, kv line, warnings).
/// Absent (not serialized) on a [`ModelRow`] with no potential at all —
/// see [`ModelRow::potential_source`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum PotentialSource {
    /// Priced from the model's own architecture facts ([`ArchEstimator`]) —
    /// a measurement, not a guess. Read from a sibling `config.json`, or
    /// (#1820) from the GGUF binary header when the download carries its
    /// architecture inside the file instead of in a sidecar. Both are the
    /// same class of fact and deliberately share this variant: a consumer
    /// cares that the number was MEASURED, not which byte layout it came
    /// from.
    Arch,
    /// Arch facts were unreadable; priced from catalog size + the
    /// conservative dense-attention KV constant instead ([`V1Estimator`]
    /// fallback, #1819). A labeled conservative estimate, never a silent
    /// one — see [`V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN`] for the assumption
    /// this carries.
    Estimated,
    /// (#3450) A server darkmux started: its measured process memory (every
    /// process in the group it leads), not a price. Such a row's potential
    /// and current are the same figure.
    Measured,
    /// (#3035) A value a newer darkmux wrote that this build does not know.
    /// Never written by this build; read, never treated as any known value.
    #[serde(other)]
    Unknown,
}

/// A single machine-wide memory decomposition, all three figures read from
/// the SAME `vm_stat` call the gather already runs (zero added probe cost,
/// #1286 observer constraint). #1821: the prior shape had only
/// `available_bytes` (truly-free pages) and no `used_bytes` at all, so the
/// page could say how much DARKMUX was using but never how full the
/// MACHINE was — the operator misread darkmux's own figure as the
/// machine's for hours because there was nothing to compare it against.
///
/// **Honest naming, not just new fields.** `available_bytes` used to MEAN
/// truly-free pages; it now means the colloquial figure, and the old
/// meaning moved to `free_bytes`. Leaving both names pointed at
/// truly-free-vs-something-else is exactly the defect this rename fixes
/// (issue finding 7: `pool free` and the `% free` tile disagreed by 51
/// points while sharing the word "free").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct PoolSnapshot {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub capacity_bytes: u64,
    /// Activity-Monitor-style: `wired + compressor_occupied + (active +
    /// inactive - purgeable)`. Cross-checked live against `top` (issue
    /// #1821): 69.3 GiB vs `top`'s ~66 GiB used, sampled seconds apart on a
    /// loaded machine — materially closer than the implied
    /// `capacity - free`, which came in at 73.4 GiB the same instant and
    /// had swung between 1.8 and 61 GiB within one earlier session.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub used_bytes: Option<u64>,
    /// The colloquial "how much is left": `free + inactive + speculative`.
    /// Neither `free_bytes` alone (too strict — charges ~26 GiB of
    /// reclaimable inactive pages as not-free) nor `kern.memorystatus_level`
    /// (too generous — the `% free` pressure tile; see its own doc) answers
    /// this; this field is the figure that was missing from the page
    /// entirely (issue finding 7).
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub available_bytes: Option<u64>,
    /// Truly-free pages only (`vm_stat` "Pages free" × page size) — the
    /// SAME conservative figure this field answered to the name
    /// `available_bytes` before #1821's honest rename. Still the same tilt
    /// as the gestalt `MacProbe` (inactive/speculative/purgeable
    /// deliberately excluded).
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub free_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct PressureSnapshot {
    /// `sysctl vm.swapusage` used bytes.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub swap_used_bytes: Option<u64>,
    /// `vm_stat` "Pages occupied by compressor" × page size. Surfaced as a
    /// row; NOT a red trigger in v1 (growth detection needs history a
    /// single snapshot doesn't have — #1247 telemetry series will).
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub compressor_bytes: Option<u64>,
    /// `sysctl kern.memorystatus_level` — `(capacity - wired - compressor) /
    /// capacity`, the kernel's own 0–100 pressure headroom. Named `margin`,
    /// not `free` (#1821): it is neither free nor available memory in the
    /// byte-count sense — see [`MARGIN_PERCENT_RED`]'s doc for the live
    /// 82%-vs-30.8% gap that motivated the rename.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub margin_percent: Option<u64>,
    /// Whether any red-zone pressure signal is active (see the thresholds).
    pub red: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct ModelRow {
    pub identifier: String,
    pub model_key: String,
    pub owner: Owner,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub loaded_ctx: u64,
    /// Catalog `size_bytes` (on-disk weights).
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub weights_bytes: Option<u64>,
    /// `kv_per_token(arch)` — `None` when arch facts are unreadable.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub kv_per_token_bytes: Option<u64>,
    /// `kv_per_token × loaded_ctx`.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub kv_bytes_at_ctx: Option<u64>,
    /// weights + KV@ctx + transient margin ([`ArchEstimator`]), OR weights +
    /// the #1819 size-based fallback estimate ([`V1Estimator`] via
    /// [`ArchWithSizeFallback`]); `None` = genuinely unpriceable (no
    /// readable arch facts AND no catalog size either — the documented
    /// unknowable path, never guessed).
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub potential_bytes: Option<u64>,
    /// Which estimator answered — `None` only when `potential_bytes` is
    /// also `None` (nothing priced it at all). Not serialized when absent
    /// (`skip_serializing_if`), matching this file's other optional-field
    /// convention (see `shrink_hint`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub potential_source: Option<PotentialSource>,
    /// Attributed current footprint — `None` under
    /// [`Attribution::Unavailable`].
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub current_bytes: Option<u64>,
    pub state: LedgerState,
    /// #1854: how much this resident holds ABOVE its priced
    /// [`Self::potential_bytes`], when that overage is material (past the
    /// flap floor in `compute_ledger`). `None` is the normal case — the
    /// resident is at or under its price, or one of the two figures is
    /// missing.
    ///
    /// A number rather than a rendered sentence, so the row hint, the
    /// machine caption's count and the CLI all read ONE server-computed
    /// condition instead of each re-deriving `current > potential` with its
    /// own floor. Not serialized when absent, like `shrink_hint`.
    ///
    /// This is an EPISTEMIC field, not a severity one: a row carrying it is
    /// not unhealthy, and it deliberately does not move [`Self::state`].
    /// What was falsified is the estimate's ceiling, not the fit — the fit
    /// is measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub over_price_bytes: Option<u64>,
    /// Amber only: the config shrink that reaches green at load time.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub shrink_hint: Option<String>,
    /// (#3450) The server darkmux started that holds this model, for a row
    /// that is one (Tensorfold, rec's Flint); absent for an LM Studio
    /// resident. Its `identifier` is the name the server answers to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub server: Option<crate::engine::server::EngineServer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct MachineTotals {
    /// Σ potential over PRICEABLE residents (arch-priced AND estimated —
    /// see [`Self::estimated_models`]). When `unpriced_models > 0` this
    /// UNDERCOUNTS — a warning names the gap.
    ///
    /// #1854: summed as `max(potential, current)` per resident, not
    /// `potential` alone. The field's meaning is unchanged — "the most this
    /// machine's residents will hold" — but a per-resident maximum sitting
    /// BELOW that resident's own measured footprint is not a conservative
    /// estimate, it is a disproved one, and summing it made this total (and
    /// every verdict downstream of it) optimistic by exactly the overage.
    /// [`Self::over_price_models`] counts how many residents were counted
    /// at their measured size, so the qualification travels with the figure.
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub potential_bytes: u64,
    /// Residents whose potential is genuinely unknowable — no readable arch
    /// facts AND no catalog size either (counted as 0 above). Distinct from
    /// [`Self::estimated_models`]: an estimated resident IS counted in
    /// `potential_bytes`, just via the #1819 fallback rather than a
    /// measurement.
    pub unpriced_models: u32,
    /// Residents priced by the #1819 size-based fallback rather than
    /// measured arch facts (#1819 decision 2 — provenance is disclosed
    /// wherever the verdict appears). These ARE counted in
    /// `potential_bytes` and do NOT block Green (decision 1) — only
    /// `unpriced_models` does that.
    ///
    /// `#[serde(default)]` (unlike its sibling fields above, which predate
    /// #1819 and were always present): contract 5 requires this schema stay
    /// lenient-on-read, and a NEW non-`Option` field breaks that in the
    /// READ direction without it — a 1.1 binary parsing a 1.0 peer's ledger
    /// (a real path on a heterogeneous fleet, `main.rs::cmd_machine_resources`)
    /// would otherwise hard-fail on the missing key and silently fall back to
    /// raw-JSON dumping instead of the table. Confirmed absent-key
    /// deserialization below (`estimated_models_defaults_to_zero_on_a_pre_
    /// 1819_payload_missing_the_field`).
    #[serde(default)]
    pub estimated_models: u32,
    /// #1854: residents whose measured footprint has materially exceeded
    /// their priced potential (`ModelRow::over_price_bytes`). These ARE
    /// counted in [`Self::potential_bytes`] — at their MEASURED size, not
    /// their priced one, which is the whole point.
    ///
    /// It qualifies the projection rather than changing it. A projection
    /// with zero here is CEILING-backed: it holds even if every resident
    /// grows to its declared maximum. With a non-zero count it is
    /// FLOOR-backed: it holds at the larger of each price and each observed
    /// size, and the declared maxima are known to be wrong for that many
    /// residents. The count is emitted so a consumer can say so; the viewer
    /// discloses it per row (`ModelRow::over_price_bytes`) and in the
    /// warning, never as a machine-level verdict.
    ///
    /// `#[serde(default)]` for the same lenient-on-read reason as
    /// [`Self::estimated_models`] above (contract 5).
    #[serde(default)]
    pub over_price_models: u32,
    /// Total inference-worker footprint, plus (#3450) the measured memory of
    /// every server darkmux started; `None` under
    /// [`Attribution::Unavailable`].
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub current_bytes: Option<u64>,
    /// #1821: what everything else on the machine is holding right now —
    /// `pool.used_bytes - current_bytes`, floored at 0. `None` when
    /// `pool.used_bytes` is unreadable (vm_stat failed). A missing
    /// `current_bytes` (attribution unavailable) is treated as 0 here —
    /// the direction that makes this an OVERESTIMATE of other tenants,
    /// never an underestimate that could hide risk behind a falsely-small
    /// commitment. Emitted so the cascade's arithmetic is checkable from
    /// the JSON, not just trusted (this page's covenant).
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub other_used_bytes: Option<u64>,
    /// #1821: `other_used_bytes + potential_bytes` — "if darkmux's own
    /// commitment fully materializes while everything else holds what it
    /// holds now, what is the machine's total?" This is what the
    /// green/amber cascade actually compares against `limit_bytes` now,
    /// replacing the old `potential_bytes <= limit` comparison that
    /// silently assumed darkmux was the machine's only tenant. `None`
    /// exactly when `other_used_bytes` is `None`.
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub projected_total_bytes: Option<u64>,
    pub state: LedgerState,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub shrink_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct ModelLedger {
    pub schema_version: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub generated_at_ms: u64,
    /// Observer-cost stamp (#1286 binding constraint 3): wall-clock ms the
    /// gather itself took. 0 for a purely-computed ledger (tests).
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub gather_ms: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub limit_bytes: Option<u64>,
    pub limit_source: LimitSource,
    pub pool: Option<PoolSnapshot>,
    pub pressure: PressureSnapshot,
    pub models: Vec<ModelRow>,
    pub machine: MachineTotals,
    pub attribution: Attribution,
    /// Prose companion to [`Self::attribution`] — says exactly what the
    /// attribution did (rank pairing / proportional split / why
    /// unavailable), so a degraded number can never read as precise.
    pub attribution_note: String,
    /// #1821: replaces the old `warnings: Vec<String>` — see
    /// [`Severity`]/[`LedgerMessage`] and [`LEDGER_SCHEMA_VERSION`]'s 2.0
    /// changelog entry. A disclosure (`info`) no longer lights the same
    /// lamp as a real degradation (`warn`/`error`).
    pub messages: Vec<LedgerMessage>,
    /// (#3616) Whether `models` lists the residents at all: "none listed" is
    /// not "none loaded". In process only: the wire already says it through
    /// `attribution` and `machine.state`.
    #[serde(skip)]
    #[cfg_attr(feature = "ts-export", ts(skip))]
    pub residents_read: ResidentsRead,
}

/// (#3616) How the ledger came by its resident list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ResidentsRead {
    #[default]
    Listed,
    /// Asking failed; the ledger's messages say why: #3616.
    Unknown,
    /// Never asked: the engine does not report what it holds: #3616.
    NotReported(String),
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentInput {
    pub identifier: String,
    pub model_key: String,
    pub loaded_ctx: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerProc {
    pub pid: i64,
    /// Includes clean file-backed pages (llama.cpp's mmapped weights): #1821.
    pub rss_bytes: u64,
    /// Activity Monitor's figure (MLX's Metal buffers); `None` off macOS or for a vanished process: #1821.
    pub footprint_bytes: Option<u64>,
}

impl WorkerProc {
    /// Why `max(rss, footprint)`, a heuristic: each counter misses one backend's weights: #1821.
    pub fn memory_bytes(&self) -> u64 {
        self.rss_bytes.max(self.footprint_bytes.unwrap_or(0))
    }
}


/// A running server darkmux started, with its measured memory: #3450.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInput {
    pub server: crate::engine::server::EngineServer,
    pub memory_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct LedgerInputs {
    pub residents: Vec<ResidentInput>,
    pub catalog: Vec<CatalogFact>,
    pub arch: BTreeMap<String, ArchFacts>,
    pub pool: Option<PoolSnapshot>,
    /// The #1243 budget; `None` until the config field is wired.
    pub budget_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
    pub compressor_bytes: Option<u64>,
    pub margin_percent: Option<u64>,
    /// `None` = enumeration failed; `Some(vec![])` = ran, found none.
    pub workers: Option<Vec<WorkerProc>>,
    /// The `lms ps` probe failed: residents unknown, not none: #3074.
    pub residents_unknown: bool,
    /// Servers darkmux started, each its own row, never in the worker attribution: #3450.
    pub servers: Vec<ServerInput>,
    /// The gather's probe failures; `compute_ledger` appends its own: #1821.
    pub messages: Vec<LedgerMessage>,
}


/// Arch facts first (a measurement, from `config.json` or the GGUF header), then the labeled
/// size-tiered estimate: #1819, #1820. The planner prices loads with it too: #3508.
pub struct ArchWithSizeFallback {
    arch: ArchEstimator,
    // No held fallback: its KV rate is chosen per model from catalog size: #1819.
}

/// (#3508) The ledger's pricing as the planner's estimator, so a load is
/// planned at the figure `darkmux machine resources` shows for it resident.
impl FootprintEstimator for ArchWithSizeFallback {
    fn estimate_bytes(&self, model_key: &str, min_ctx: u32, catalog: Option<&[CatalogFact]>) -> Option<u64> {
        self.estimate_with_source(model_key, min_ctx, catalog).map(|(bytes, _)| bytes)
    }
}

impl ArchWithSizeFallback {
    pub fn new(arch: BTreeMap<String, ArchFacts>) -> Self {
        ArchWithSizeFallback { arch: ArchEstimator::new(arch) }
    }

    /// Why the fallback adds the same transient margin as `ArchEstimator`: #1819.
    fn estimate_with_source(
        &self,
        model_key: &str,
        min_ctx: u32,
        catalog: Option<&[CatalogFact]>,
    ) -> Option<(u64, PotentialSource)> {
        if let Some(bytes) = self.arch.estimate_bytes(model_key, min_ctx, catalog) {
            return Some((bytes, PotentialSource::Arch));
        }
        let size = catalog?.iter().find(|c| c.model_key == model_key)?.size_bytes?;
        let tiered = V1Estimator { kv_bytes_per_ctx_token: fallback_kv_rate_for_size(size) };
        tiered
            .estimate_bytes(model_key, min_ctx, catalog)
            .map(|bytes| {
                (bytes + darkmux_gestalt::DEFAULT_TRANSIENT_MARGIN_BYTES, PotentialSource::Estimated)
            })
    }
}


pub fn compute_ledger(inputs: LedgerInputs, generated_at_ms: u64) -> ModelLedger {
    let LedgerInputs {
        residents,
        catalog,
        arch,
        pool,
        budget_bytes,
        swap_used_bytes,
        compressor_bytes,
        margin_percent,
        workers,
        residents_unknown,
        servers,
        mut messages,
    } = inputs;

    let estimator = ArchWithSizeFallback::new(arch.clone());

    let mut rows: Vec<ModelRow> = residents
        .iter()
        .map(|r| {
            let weights_bytes = catalog
                .iter()
                .find(|c| c.model_key == r.model_key)
                .and_then(|c| c.size_bytes);
            let kv_per_token_bytes = arch.get(&r.model_key).map(|a| a.kv_per_token());
            let kv_bytes_at_ctx = kv_per_token_bytes.map(|k| k * r.loaded_ctx);
            let ctx32 = u32::try_from(r.loaded_ctx).unwrap_or(u32::MAX);
            let (potential_bytes, potential_source) =
                match estimator.estimate_with_source(&r.model_key, ctx32, Some(&catalog)) {
                    Some((bytes, source)) => (Some(bytes), Some(source)),
                    None => (None, None),
                };
            ModelRow {
                identifier: r.identifier.clone(),
                owner: if crate::ownership::is_darkmux_owned(&r.identifier) {
                    Owner::Darkmux
                } else {
                    Owner::User
                },
                model_key: r.model_key.clone(),
                loaded_ctx: r.loaded_ctx,
                weights_bytes,
                kv_per_token_bytes,
                kv_bytes_at_ctx,
                potential_bytes,
                potential_source,
                current_bytes: None, // attribution below
                state: LedgerState::Unknown,
                over_price_bytes: None,
                shrink_hint: None,
                server: None,
            }
        })
        .collect();
    // LM Studio rows split the workers; the servers' rows carry their own memory: #3450.
    let lms_rows = rows.len();
    let server_bytes: u64 = servers.iter().filter_map(|s| s.memory_bytes).sum();
    rows.extend(servers.into_iter().map(server_row));

    let unpriced_models = unpriced_rows(&rows, &mut messages);

    // Size-estimated rows, counted apart from unpriced ones: #1819.
    let estimated: Vec<&str> = rows
        .iter()
        .filter(|r| r.potential_source == Some(PotentialSource::Estimated))
        .map(|r| r.model_key.as_str())
        .collect();
    if !estimated.is_empty() {
        // A disclosure, not a degradation, so `info`: #1821.
        messages.push(LedgerMessage::info(format!(
            "{} resident model(s) priced by ESTIMATE, not measurement (no readable config.json — commonly a GGUF download): {} — potential assumes dense attention at a size-tiered {} KB/token. Set at or above every modern GQA architecture in its size class; it OVERSTATES hybrid-attention models (safe), and UNDER-reserves pre-GQA multi-head models such as Llama-2-13B (~819 KB/token), whose real cost no size-derived rate can predict",
            estimated.len(),
            estimated.join(", "),
            // `{}`, not `{:.1}`: the rate is a String, where `.1` truncates: #1826.
            // The rates applied, re-derived per row from the size that selected them: #1819.
            {
                let mut rates: Vec<u64> = rows
                    .iter()
                    .filter(|r| r.potential_source == Some(PotentialSource::Estimated))
                    .map(effective_kv_rate)
                    .collect();
                rates.sort_unstable();
                rates.dedup();
                match (rates.first(), rates.last()) {
                    (Some(lo), Some(hi)) if lo != hi => {
                        format!("{:.1}–{:.1}", *lo as f64 / 1000.0, *hi as f64 / 1000.0)
                    }
                    (Some(one), _) => format!("{:.1}", *one as f64 / 1000.0),
                    _ => "—".to_string(),
                }
            },
        )));
    }
    let estimated_models = estimated.len() as u32;

    // The degradation ladder is stated in the output: #1286.
    let (attribution, attribution_note, lms_current) = if residents_unknown {
        unattributed_current(workers.as_deref())
    } else {
        attribute_current(&mut rows[..lms_rows], workers.as_deref())
    };
    let current_total = lms_current.map(|c| c + server_bytes);

    // Limit: #1243 budget > physical pool capacity > none.
    let (limit_bytes, limit_source) = match (budget_bytes, pool) {
        (Some(b), _) => (Some(b), LimitSource::Budget),
        (None, Some(p)) => (Some(p.capacity_bytes), LimitSource::PhysicalPool),
        (None, None) => (None, LimitSource::Unknown),
    };

    let pressure = PressureSnapshot {
        swap_used_bytes,
        compressor_bytes,
        margin_percent,
        red: pressure_red(margin_percent),
    };

    // Other tenants' use and the projected total, so the fit counts the whole machine: #1821.
    let other_used_bytes: Option<u64> = pool
        .and_then(|p| p.used_bytes)
        .map(|used| used.saturating_sub(lms_current.unwrap_or(0) + server_bytes));
    // Why `max(potential, current)` per row, and the flap floor: #1854.
    let over_floor = |potential: u64| (potential / 100).max(256 * 1024 * 1024);
    let effective_potential: u64 = rows
        .iter()
        .map(|r| match (r.current_bytes, r.potential_bytes) {
            (Some(c), Some(p)) => c.max(p),
            (_, Some(p)) => p,
            _ => 0,
        })
        .sum();
    // The overage is stamped on the row so every surface reads one figure: #1852.
    for r in rows.iter_mut() {
        r.over_price_bytes = match (r.current_bytes, r.potential_bytes) {
            (Some(c), Some(p)) if c > p && c - p > over_floor(p) => Some(c - p),
            _ => None,
        };
    }
    let over_price_models = rows.iter().filter(|r| r.over_price_bytes.is_some()).count() as u32;
    for r in rows.iter() {
        let (Some(over), Some(priced), Some(measured)) = (r.over_price_bytes, r.potential_bytes, r.current_bytes)
        else {
            continue;
        };
        // Both numbers stay in the message: they are the estimator work's corpus: #1854.
        messages.push(LedgerMessage::warn(format!(
            "`{}` holds {} more than darkmux priced it (potential {}, measured {}); \
             the fit projection counts the measured size",
            r.identifier,
            fmt_bytes(over),
            fmt_bytes(priced),
            fmt_bytes(measured)
        )));
    }
    let projected_total_bytes: Option<u64> = other_used_bytes.map(|o| o + effective_potential);

    // Machine color per #1286; arms 3 and 4 key on `projected_total`: #1821.
    let mut machine_shrink: Option<String> = None;
    let machine_state = match forced_machine_state(&pressure, current_total, limit_bytes, residents_unknown) {
        Some(forced) => forced,
        None => match limit_bytes {
        Some(limit) if projected_total_bytes.is_some_and(|p| p <= limit) && unpriced_models == 0 => {
            LedgerState::Green
        }
        Some(limit) if projected_total_bytes.is_some_and(|p| p > limit) => {
            // Measured against `projected_total`, the verdict's own total: #1821.
            machine_shrink = Some(shrink_hint(
                &rows,
                projected_total_bytes.unwrap_or(effective_potential),
                limit,
                unpriced_models,
            ));
            LedgerState::Amber
        }
        // No fit guarantee: unpriceable residents, or an unreadable `pool.used_bytes`: #1821.
        Some(_) => LedgerState::Unknown,
        None => LedgerState::Unknown,
        },
    };

    // Machine state dominates (one shared pool); amber rows go green once materialized: #1286.
    for row in &mut rows {
        row.state = match (machine_state, row.potential_bytes) {
            (_, None) => LedgerState::Unknown,
            (LedgerState::Green, _) => LedgerState::Green,
            (LedgerState::Red, _) => LedgerState::Red,
            (LedgerState::Amber, Some(pot)) => match row.current_bytes {
                Some(cur) if cur >= pot => LedgerState::Green,
                _ => LedgerState::Amber,
            },
            (LedgerState::Unknown, _) => LedgerState::Unknown,
        };
    }
    if let (Some(hint), LedgerState::Amber) = (&machine_shrink, machine_state) {
        if let Some(key) = hint_target_key(
            &rows,
            projected_total_bytes.unwrap_or(effective_potential),
            limit_bytes.unwrap_or(0),
        ) {
            if let Some(row) = rows.iter_mut().find(|r| r.model_key == key) {
                row.shrink_hint = Some(hint.clone());
            }
        }
    }

    ModelLedger {
        schema_version: LEDGER_SCHEMA_VERSION.to_string(),
        generated_at_ms,
        gather_ms: 0, // stamped by gather_with_bin()
        limit_bytes,
        limit_source,
        pool,
        pressure,
        machine: MachineTotals {
            potential_bytes: effective_potential,
            unpriced_models,
            estimated_models,
            over_price_models,
            current_bytes: current_total,
            other_used_bytes,
            projected_total_bytes,
            state: machine_state,
            shrink_hint: machine_shrink,
        },
        models: rows,
        attribution,
        attribution_note,
        messages,
        residents_read: if residents_unknown { ResidentsRead::Unknown } else { ResidentsRead::Listed },
    }
}

/// Unpriced rows, each kind warned, since both undercount the potential: #3450.
fn unpriced_rows(rows: &[ModelRow], messages: &mut Vec<LedgerMessage>) -> u32 {
    let unpriced: Vec<&str> = rows
        .iter()
        .filter(|r| r.potential_bytes.is_none() && r.server.is_none())
        .map(|r| r.model_key.as_str())
        .collect();
    let unmeasured: Vec<&str> = rows
        .iter()
        .filter(|r| r.potential_bytes.is_none() && r.server.is_some())
        .map(|r| r.model_key.as_str())
        .collect();
    if !unmeasured.is_empty() {
        messages.push(LedgerMessage::warn(format!(
            "{} server(s) darkmux started could not be measured (the process listing did not show them): {} — machine potential UNDERCOUNTS by their memory",
            unmeasured.len(),
            unmeasured.join(", ")
        )));
    }
    if !unpriced.is_empty() {
        // A real degradation, so `warn`: #1821.
        messages.push(LedgerMessage::warn(format!(
            "{} resident model(s) unpriceable (no readable arch facts or catalog size): {} — machine potential UNDERCOUNTS by their commitment",
            unpriced.len(),
            unpriced.join(", ")
        )));
    }
    (unpriced.len() + unmeasured.len()) as u32
}

/// A server darkmux started, priced at its measured memory: #3450.
fn server_row(s: ServerInput) -> ModelRow {
    ModelRow {
        identifier: s.server.served_name.clone(),
        model_key: s.server.model.clone(),
        owner: Owner::Darkmux,
        loaded_ctx: u64::from(s.server.n_ctx),
        weights_bytes: None,
        kv_per_token_bytes: None,
        kv_bytes_at_ctx: None,
        potential_bytes: s.memory_bytes,
        potential_source: s.memory_bytes.map(|_| PotentialSource::Measured),
        current_bytes: s.memory_bytes,
        state: LedgerState::Unknown,
        over_price_bytes: None,
        shrink_hint: None,
        server: Some(s.server),
    }
}

/// Only the kernel's memorystatus level describes pressure now: #1286. Swap is a row: #3907.
fn pressure_red(margin_percent: Option<u64>) -> bool {
    margin_percent.is_some_and(|p| p < MARGIN_PERCENT_RED)
}

/// Verdicts no projection overrules; a failed `lms ps` is one: #3074.
fn forced_machine_state(
    pressure: &PressureSnapshot,
    current_total: Option<u64>,
    limit_bytes: Option<u64>,
    residents_unknown: bool,
) -> Option<LedgerState> {
    let over_limit = limit_bytes.zip(current_total).is_some_and(|(limit, c)| c > limit);
    if pressure.red || over_limit {
        Some(LedgerState::Red)
    } else if residents_unknown {
        Some(LedgerState::Unknown)
    } else {
        None
    }
}

/// `lms ps` failed: the workers' bytes stay in the total, unattributed: #3074.
fn unattributed_current(workers: Option<&[WorkerProc]>) -> (Attribution, String, Option<u64>) {
    let total = workers.map(|w| w.iter().map(WorkerProc::memory_bytes).sum());
    (
        Attribution::Unavailable,
        "resident model list unavailable (`lms ps` failed); worker footprint not attributed".to_string(),
        total,
    )
}

/// Worker footprints onto rows: rank-matched when the counts agree, else split by potential: #1286.
fn attribute_current(
    rows: &mut [ModelRow],
    workers: Option<&[WorkerProc]>,
) -> (Attribution, String, Option<u64>) {
    let Some(workers) = workers else {
        return (
            Attribution::Unavailable,
            "inference-worker enumeration failed — current footprint unknown".to_string(),
            None,
        );
    };
    let total: u64 = workers.iter().map(WorkerProc::memory_bytes).sum();
    if rows.is_empty() {
        return (
            Attribution::PerProcess,
            format!(
                "no resident models; {} inference worker(s) totaling {} bytes",
                workers.len(),
                total
            ),
            Some(total),
        );
    }
    if workers.is_empty() {
        return (
            Attribution::Unavailable,
            "no LMStudio inference workers (llmworker processes) visible — current footprint unknown"
                .to_string(),
            None,
        );
    }
    if workers.len() == rows.len() {
        let mut rss: Vec<u64> = workers.iter().map(WorkerProc::memory_bytes).collect();
        rss.sort_unstable_by(|a, b| b.cmp(a));
        let mut order: Vec<usize> = (0..rows.len()).collect();
        // Ranked by weights, not potential: a small model at a huge ctx mis-pairs: #1821.
        order.sort_by_key(|&i| {
            std::cmp::Reverse(rows[i].weights_bytes.or(rows[i].potential_bytes).unwrap_or(0))
        });
        for (rank, &i) in order.iter().enumerate() {
            rows[i].current_bytes = Some(rss[rank]);
        }
        return (
            Attribution::PerProcess,
            format!(
                "{} worker(s) for {} resident(s) — per-model footprint (max of rss and phys_footprint), workers rank-matched to models by weights (largest worker ↔ largest weights)",
                workers.len(),
                rows.len()
            ),
            Some(total),
        );
    }
    let weights: Vec<u64> = rows
        .iter()
        .map(|r| r.potential_bytes.or(r.weights_bytes).unwrap_or(0))
        .collect();
    let denom: u64 = weights.iter().sum();
    let mut assigned: u64 = 0;
    let n = rows.len();
    for (i, row) in rows.iter_mut().enumerate() {
        let share = if denom > 0 {
            ((total as u128 * weights[i] as u128) / denom as u128) as u64
        } else {
            total / n as u64
        };
        let share = if i == n - 1 { total - assigned } else { share };
        assigned += share;
        row.current_bytes = Some(share);
    }
    (
        Attribution::Estimated,
        format!(
            "{} worker(s) for {} resident(s) — per-model numbers are the worker TOTAL split proportional to potential, not per-process measurements",
            workers.len(),
            n
        ),
        Some(total),
    )
}

/// An estimated row charges the rate it was priced at, so it can be a shrink target: #1819.
fn effective_kv_rate(row: &ModelRow) -> u64 {
    row.kv_per_token_bytes.unwrap_or_else(|| {
        if row.potential_source == Some(PotentialSource::Estimated) {
            row.weights_bytes.map(fallback_kv_rate_for_size).unwrap_or(0)
        } else {
            0
        }
    })
}


/// Capped at potential minus current: a reload cannot shrink below the footprint: #1835, #1854.
fn achievable_ctx_saving(row: &ModelRow) -> u64 {
    let kv = effective_kv_rate(row);
    let by_ctx = kv.saturating_mul(row.loaded_ctx.saturating_sub(SHRINK_CTX_FLOOR));
    match (row.potential_bytes, row.current_bytes) {
        (Some(pot), Some(cur)) => by_ctx.min(pot.saturating_sub(cur)),
        _ => by_ctx,
    }
}

/// The resident whose ctx cut saves the most per token, preferring one that covers the
/// overshoot alone; `total_bytes` is `projected_total`: #1821.
fn hint_target_key(rows: &[ModelRow], total_bytes: u64, limit: u64) -> Option<String> {
    let overshoot = total_bytes.saturating_sub(limit);
    let candidates: Vec<&ModelRow> = rows
        .iter()
        .filter(|r| effective_kv_rate(r) > 0 && r.loaded_ctx > SHRINK_CTX_FLOOR)
        .collect();
    let covering = candidates
        .iter()
        .filter(|r| achievable_ctx_saving(r) >= overshoot)
        .max_by_key(|r| effective_kv_rate(r));
    covering
        // Only a positive saving: a zero one is a no-op dressed as advice: #1854.
        .or_else(|| {
            candidates
                .iter()
                .filter(|r| achievable_ctx_saving(r) > 0)
                .max_by_key(|r| achievable_ctx_saving(r))
        })
        .map(|r| r.model_key.clone())
}

/// The amber shrink hint; it promises Unknown, not green, while residents are unpriced: #1286.
fn shrink_hint(rows: &[ModelRow], total_bytes: u64, limit: u64, unpriced_models: u32) -> String {
    let overshoot = total_bytes.saturating_sub(limit);
    let base = match hint_target_key(rows, total_bytes, limit) {
        None => format!(
            "over the limit by {} with no shrinkable context — unload a resident or load a smaller quant to reach green at load time",
            fmt_bytes(overshoot)
        ),
        Some(key) => {
            let row = rows.iter().find(|r| r.model_key == key).expect("target from rows");
            let kv = effective_kv_rate(row).max(1);
            let max_saving = achievable_ctx_saving(row);
            let target_is_estimated = row.potential_source == Some(PotentialSource::Estimated);
            let saving_note = if target_is_estimated {
                // Say the saving is an estimate where the number is: #1819.
                " (estimated — computed from the same conservative KV assumption as the row's own potential)"
            } else {
                ""
            };
            if max_saving >= overshoot {
                let cut_tokens = overshoot.div_ceil(kv);
                let new_ctx = ((row.loaded_ctx - cut_tokens) / SHRINK_CTX_FLOOR * SHRINK_CTX_FLOOR)
                    .max(SHRINK_CTX_FLOOR);
                // The saving that materializes, floored at the footprint: #1854.
                let priced_off = kv * (row.loaded_ctx - new_ctx);
                let saved = match (row.potential_bytes, row.current_bytes) {
                    (Some(pot), Some(cur)) => priced_off.min(pot.saturating_sub(cur)),
                    _ => priced_off,
                };
                format!(
                    "reload {} at ctx {} (now {}) — cuts {} of KV commitment{saving_note}; Σ potential then fits the limit at load time",
                    row.model_key,
                    new_ctx,
                    row.loaded_ctx,
                    fmt_bytes(saved)
                )
            } else {
                // The ctx that reaches the largest saving, not the floor: #1854.
                let at_ctx = ((row.loaded_ctx.saturating_sub(max_saving.div_ceil(kv))) / SHRINK_CTX_FLOOR
                    * SHRINK_CTX_FLOOR)
                    .max(SHRINK_CTX_FLOOR);
                format!(
                    "no single ctx reduction reaches green — largest single saving is {} at ctx {} ({}){saving_note}; shrink several contexts, unload a resident, or load a smaller quant",
                    row.model_key,
                    at_ctx,
                    fmt_bytes(max_saving)
                )
            }
        }
    };
    if unpriced_models > 0 {
        format!(
            "{base} — note: {unpriced_models} unpriceable resident(s) are uncounted, so even this shrink leaves the machine total UNKNOWN, not green (no fit guarantee)"
        )
    } else {
        base
    }
}


/// Why 10 minutes: a resident it does not name forces a fresh read anyway: #3428.
const CATALOG_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// A clock that went backwards reads stale; a resident without a key forces no read: #3428.
fn catalog_is_fresh(
    at: std::time::SystemTime,
    now: std::time::SystemTime,
    rows: &[serde_json::Value],
    resident_keys: &[&str],
) -> bool {
    let young = now.duration_since(at).is_ok_and(|age| age < CATALOG_TTL);
    young
        && resident_keys
            .iter()
            .filter(|k| !k.is_empty())
            .all(|k| rows.iter().any(|r| r.get("modelKey").and_then(|s| s.as_str()) == Some(*k)))
}

/// Cached per binary; a failed read never is: #3428.
fn catalog_rows(lms_bin: &str, resident_keys: &[&str], messages: &mut Vec<LedgerMessage>) -> Vec<serde_json::Value> {
    type Cache = std::collections::HashMap<String, (std::time::SystemTime, Vec<serde_json::Value>)>;
    static CACHE: std::sync::Mutex<Option<Cache>> = std::sync::Mutex::new(None);
    let now = std::time::SystemTime::now();
    let cached = CACHE.lock().ok().and_then(|guard| {
        let (at, rows) = guard.as_ref()?.get(lms_bin)?;
        catalog_is_fresh(*at, now, rows, resident_keys).then(|| rows.clone())
    });
    if let Some(rows) = cached {
        return rows;
    }
    let Some(rows) = bounded_json_rows(lms_bin, &["ls", "--json"], "ls", messages) else {
        return Vec::new();
    };
    if let Ok(mut guard) = CACHE.lock() {
        guard.get_or_insert_with(Cache::new).insert(lms_bin.to_string(), (now, rows.clone()));
    }
    rows
}

/// The live ledger, every probe bounded (#1276) and its own cost stamped (#1286). Never errors.
/// Production reaches it through `engine::local().ledger()`: #316.
pub fn gather_with_bin(lms_bin: &str) -> ModelLedger {
    let started = std::time::Instant::now();
    let mut messages = Vec::new();

    let ps_rows = bounded_json_rows(lms_bin, &["ps", "--json"], "ps", &mut messages);
    let residents: Vec<ResidentInput> =
        ps_rows.iter().flatten().map(resident_from_ps_json).collect();
    let resident_keys: Vec<&str> = residents.iter().map(|r| r.model_key.as_str()).collect();
    let ls_rows = catalog_rows(lms_bin, &resident_keys, &mut messages);

    let catalog: Vec<CatalogFact> = ls_rows
        .iter()
        .filter_map(|v| {
            let model_key = v.get("modelKey").and_then(|s| s.as_str())?.to_string();
            Some(CatalogFact {
                model_key,
                size_bytes: v.get("sizeBytes").and_then(|n| n.as_u64()),
            })
        })
        .collect();

    // Arch facts: `config.json`, then the GGUF header, then the size estimate: #1820, #1819.
    let arch_reader = ArchFactsReader::from_ls_entries(&ls_rows);
    let gguf_reader = GgufFactsReader::from_ls_entries(&ls_rows);
    let arch = resolve_arch_facts(&residents, &arch_reader, &gguf_reader);

    let machine = gather_machine(&mut messages);
    let mut ledger = compute_ledger(
        LedgerInputs {
            residents,
            catalog,
            arch,
            pool: machine.pool,
            // No budget field yet: #1243.
            budget_bytes: None,
            swap_used_bytes: machine.swap_used_bytes,
            compressor_bytes: machine.compressor_bytes,
            margin_percent: machine.margin_percent,
            workers: machine.workers,
            residents_unknown: ps_rows.is_none(),
            servers: machine.servers,
            messages,
        },
        now_ms(),
    );
    ledger.gather_ms = started.elapsed().as_millis() as u64;
    ledger
}

/// Residents unknown, not none, for an engine that cannot say what it holds: #316, #3074.
pub fn gather_residents_unknown(why: &str) -> ModelLedger {
    gather_residents_unknown_as(LedgerMessage::warn(why), why)
}

/// Residents unknown, said as information: the engine has no such question: #316.
pub fn gather_residents_not_reported(why: &str) -> ModelLedger {
    let mut ledger = gather_residents_unknown_as(LedgerMessage::info(why), why);
    ledger.residents_read = ResidentsRead::NotReported(why.to_string());
    ledger
}

fn gather_residents_unknown_as(message: LedgerMessage, why: &str) -> ModelLedger {
    let started = std::time::Instant::now();
    let mut messages = vec![message];
    let machine = gather_machine(&mut messages);
    let mut ledger = compute_ledger(
        LedgerInputs {
            residents: Vec::new(),
            catalog: Vec::new(),
            arch: BTreeMap::new(),
            pool: machine.pool,
            budget_bytes: None,
            swap_used_bytes: machine.swap_used_bytes,
            compressor_bytes: machine.compressor_bytes,
            margin_percent: machine.margin_percent,
            workers: machine.workers,
            residents_unknown: true,
            servers: machine.servers,
            messages,
        },
        now_ms(),
    );
    ledger.attribution_note = format!("{why}; worker footprint not attributed");
    ledger.gather_ms = started.elapsed().as_millis() as u64;
    ledger
}

struct MemoryRows {
    pool: Option<PoolSnapshot>,
    swap_used_bytes: Option<u64>,
    compressor_bytes: Option<u64>,
    margin_percent: Option<u64>,
}

/// Used = capacity - available, margin = available / capacity; no compressor: #3275.
fn memory_rows_from_snapshot(s: &darkmux_platform::MemorySnapshot) -> MemoryRows {
    let used_bytes = s.available_bytes.map(|a| s.capacity_bytes.saturating_sub(a));
    let margin_percent = s
        .available_bytes
        .filter(|_| s.capacity_bytes > 0)
        .map(|a| (a * 100 + s.capacity_bytes / 2) / s.capacity_bytes);
    MemoryRows {
        pool: Some(PoolSnapshot {
            capacity_bytes: s.capacity_bytes,
            used_bytes,
            available_bytes: s.available_bytes,
            free_bytes: s.free_bytes,
        }),
        swap_used_bytes: s.swap_used_bytes,
        compressor_bytes: None,
        margin_percent,
    }
}

fn macos_memory_rows(messages: &mut Vec<LedgerMessage>) -> MemoryRows {
    // One `vm_stat` read feeds the pool, the compressor row and the pressure tile: #1821.
    let vm_stat = bounded_stdout("vm_stat", &[], "vm_stat", SYS_PROBE_BOUND, messages);
    let memsize = bounded_stdout("sysctl", &["-n", "hw.memsize"], "hw.memsize", SYS_PROBE_BOUND, messages);
    let swapusage = bounded_stdout("sysctl", &["-n", "vm.swapusage"], "vm.swapusage", SYS_PROBE_BOUND, messages);
    let memorystatus =
        bounded_stdout("sysctl", &["-n", "kern.memorystatus_level"], "memorystatus", SYS_PROBE_BOUND, messages);
    memory_rows_from_kernel(vm_stat.as_deref(), memsize.as_deref(), swapusage.as_deref(), memorystatus.as_deref())
}

/// A failed read is `None` and leaves its rows unknown; no pool without a capacity: #3275.
fn memory_rows_from_kernel(
    vm_stat: Option<&str>,
    memsize: Option<&str>,
    swapusage: Option<&str>,
    memorystatus: Option<&str>,
) -> MemoryRows {
    let (used_bytes, available_bytes, free_bytes, compressor_bytes) = match vm_stat {
        Some(out) => parse_pool_from_vm_stat(out),
        None => (None, None, None, None),
    };
    let capacity_bytes = memsize.and_then(|s| s.trim().parse::<u64>().ok());
    let pool = capacity_bytes
        .map(|capacity_bytes| PoolSnapshot { capacity_bytes, used_bytes, available_bytes, free_bytes });
    let swap_used_bytes = swapusage.and_then(parse_swapusage_used_bytes);
    let margin_percent = memorystatus.and_then(|s| s.trim().parse::<u64>().ok());
    MemoryRows { pool, swap_used_bytes, compressor_bytes, margin_percent }
}

struct MachineProbes {
    pool: Option<PoolSnapshot>,
    swap_used_bytes: Option<u64>,
    compressor_bytes: Option<u64>,
    margin_percent: Option<u64>,
    workers: Option<Vec<WorkerProc>>,
    servers: Vec<ServerInput>,
}

fn gather_machine(messages: &mut Vec<LedgerMessage>) -> MachineProbes {
    // Linux fills the rows from the platform; a Mac keeps the kernel counters: #3275.
    let MemoryRows { pool, swap_used_bytes, compressor_bytes, margin_percent } =
        match darkmux_platform::current().memory_snapshot() {
            Some(snapshot) => memory_rows_from_snapshot(&snapshot),
            None => macos_memory_rows(messages),
        };

    let workers = bounded_stdout(
        "ps",
        &["-axo", "pid=,rss=,command="],
        "ps-workers",
        SYS_PROBE_BOUND,
        messages,
    )
    .map(|out| {
        enrich_with_footprint(parse_worker_rss(&out), |pid| {
            u32::try_from(pid).ok().and_then(|p| darkmux_platform::current().process_footprint(p))
        })
    });

    let servers = gather_servers(messages);
    MachineProbes { pool, swap_used_bytes, compressor_bytes, margin_percent, workers, servers }
}

/// `config.json` first, then the GGUF header; a model neither answers is absent: #1820, #1819.
fn resolve_arch_facts(
    residents: &[ResidentInput],
    arch_reader: &ArchFactsReader,
    gguf_reader: &GgufFactsReader,
) -> BTreeMap<String, ArchFacts> {
    resolve_arch_facts_of(residents.iter().map(|r| r.model_key.as_str()), arch_reader, gguf_reader).facts
}

fn resolve_arch_facts_of<'k>(
    model_keys: impl Iterator<Item = &'k str>,
    arch_reader: &ArchFactsReader,
    gguf_reader: &GgufFactsReader,
) -> ModelArch {
    let mut arch = ModelArch::default();
    for key in model_keys {
        if arch.facts.contains_key(key) {
            continue;
        }
        if let Some(raw) = arch_reader.read(key) {
            arch.facts.insert(key.to_string(), arch_facts_v1(&raw));
        } else if let Some(raw) = gguf_reader.read(key) {
            arch.facts.insert(key.to_string(), arch_facts_v1(&raw));
            arch.kv_at_load.insert(key.to_string());
        }
    }
    arch
}

/// A load is priced as the ledger prices a resident: #3508.
pub fn arch_facts_for(ls_rows: &[serde_json::Value], model_keys: &[&str]) -> ModelArch {
    let arch_reader = ArchFactsReader::from_ls_entries(ls_rows);
    let gguf_reader = GgufFactsReader::from_ls_entries(ls_rows);
    resolve_arch_facts_of(model_keys.iter().copied(), &arch_reader, &gguf_reader)
}

/// What a load costs, two ways: #3514.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadFigures {
    /// At load: GGUF takes weights, the whole KV cache and the margin; MLX weights and the margin.
    /// `None` when the architecture is unread: a size estimate is a guess, never a refusal: #3514.
    pub commitment: Option<u64>,
    pub potential: u64,
}

/// The commitment a refusal may rest on, and the potential eviction and packing aim for: #3514.
pub struct LoadPricer {
    estimator: ArchWithSizeFallback,
    kv_at_load: std::collections::BTreeSet<String>,
}

impl LoadPricer {
    pub fn new(arch: ModelArch) -> Self {
        LoadPricer { estimator: ArchWithSizeFallback::new(arch.facts), kv_at_load: arch.kv_at_load }
    }

    pub fn figures(&self, model_key: &str, min_ctx: u32, catalog: Option<&[CatalogFact]>) -> Option<LoadFigures> {
        let (potential, source) = self.estimator.estimate_with_source(model_key, min_ctx, catalog)?;
        let weights = || catalog?.iter().find(|c| c.model_key == model_key)?.size_bytes;
        let commitment = commitment_of(source, potential, self.kv_at_load.contains(model_key), weights);
        Some(LoadFigures { commitment, potential })
    }
}

/// The whole potential for GGUF or a measured server (#3450), weights and the margin for MLX,
/// none for a guess: #3514.
fn commitment_of(source: PotentialSource, potential: u64, kv_at_load: bool, weights: impl FnOnce() -> Option<u64>) -> Option<u64> {
    match source {
        PotentialSource::Arch if kv_at_load => Some(potential),
        PotentialSource::Arch => weights().map(|w| w + darkmux_gestalt::DEFAULT_TRANSIENT_MARGIN_BYTES),
        PotentialSource::Measured => Some(potential),
        PotentialSource::Estimated | PotentialSource::Unknown => None,
    }
}

/// Why the KV width is fixed at fp16, not read from the weight quant: #1286, #1257.
fn arch_facts_v1(raw: &crate::gestalt_host::ArchFactsRaw) -> ArchFacts {
    let clamp = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    ArchFacts {
        total_layers: clamp(raw.num_hidden_layers),
        full_attention_layers: clamp(raw.full_attention_layers),
        kv_heads: clamp(raw.num_key_value_heads),
        head_dim: clamp(raw.head_dim),
        kv_bytes_per_element: KV_BYTES_PER_ELEMENT_V1,
    }
}

fn resident_from_ps_json(v: &serde_json::Value) -> ResidentInput {
    let identifier = v
        .get("identifier")
        .or_else(|| v.get("id"))
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let model_key = v
        .get("modelKey")
        .or_else(|| v.get("model"))
        .or_else(|| v.get("id"))
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let loaded_ctx = v
        .get("contextLength")
        .or_else(|| v.get("context"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    ResidentInput { identifier, model_key, loaded_ctx }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Any failure becomes a message: the ledger degrades loud, never errors: #1286.
fn bounded_stdout(
    bin: &str,
    args: &[&str],
    phase: &'static str,
    bound: Duration,
    messages: &mut Vec<LedgerMessage>,
) -> Option<String> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    // Messages leave the machine, so they name the binary's basename, never its path: #1286.
    let label = bin_label(bin);
    match run_bounded(cmd, phase, Deadline(bound), StdoutMode::Capture) {
        Ok(run) if run.status.success() => Some(run.stdout),
        Ok(run) => {
            let detail = run.exit_detail().replace(bin, label);
            // A probe failure makes this reading untrustworthy, so `error`: #1821.
            messages.push(LedgerMessage::error(format!("`{label} {}` {detail}", args.join(" "))));
            None
        }
        Err(e) => {
            let detail = e.to_string().replace(bin, label);
            messages.push(LedgerMessage::error(format!("`{label} {}` failed: {detail}", args.join(" "))));
            None
        }
    }
}

fn bin_label(bin: &str) -> &str {
    bin.rsplit(['/', '\\']).next().unwrap_or(bin)
}

/// `None` tells "the probe failed" from "found nothing": #3074.
fn bounded_json_rows(
    bin: &str,
    args: &[&str],
    phase: &'static str,
    messages: &mut Vec<LedgerMessage>,
) -> Option<Vec<serde_json::Value>> {
    let out = bounded_stdout(bin, args, phase, LMS_PROBE_BOUND, messages)?;
    match serde_json::from_str::<serde_json::Value>(&out) {
        Ok(serde_json::Value::Array(rows)) => Some(rows),
        _ => {
            messages.push(LedgerMessage::error(format!(
                "`{bin} {}` output is not a JSON array",
                args.join(" ")
            )));
            None
        }
    }
}


fn parse_vm_stat_page_size(vm_stat: &str) -> u64 {
    vm_stat
        .lines()
        .next()
        .and_then(|l| l.split("page size of").nth(1))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(16384)
}

fn parse_vm_stat_pages(vm_stat: &str, label: &str) -> Option<u64> {
    vm_stat
        .lines()
        .find(|l| l.trim_start().starts_with(label))
        .and_then(|l| l.rsplit(':').next())
        .and_then(|v| v.trim().trim_end_matches('.').parse::<u64>().ok())
}

/// Used, available, free and compressor off one `vm_stat` read, each degrading on its own: #1821.
fn parse_pool_from_vm_stat(vm_stat: &str) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let page = parse_vm_stat_page_size(vm_stat);
    let pages = |label: &str| parse_vm_stat_pages(vm_stat, label);
    let free = pages("Pages free");
    let active = pages("Pages active");
    let inactive = pages("Pages inactive");
    let speculative = pages("Pages speculative");
    let purgeable = pages("Pages purgeable");
    let wired = pages("Pages wired down");
    let compressor = pages("Pages occupied by compressor");

    let used_bytes = match (wired, compressor, active, inactive, purgeable) {
        (Some(w), Some(c), Some(a), Some(i), Some(p)) => {
            Some((w + c + (a + i).saturating_sub(p)) * page)
        }
        _ => None,
    };
    let available_bytes = match (free, inactive, speculative) {
        (Some(f), Some(i), Some(s)) => Some((f + i + s) * page),
        _ => None,
    };
    let free_bytes = free.map(|f| f * page);
    let compressor_bytes = compressor.map(|c| c * page);

    (used_bytes, available_bytes, free_bytes, compressor_bytes)
}

fn parse_swapusage_used_bytes(s: &str) -> Option<u64> {
    let after = s.split("used =").nth(1)?;
    let tok = after.split_whitespace().next()?;
    let (num, mult) = match tok.chars().last()? {
        'K' | 'k' => (&tok[..tok.len() - 1], 1u64 << 10),
        'M' | 'm' => (&tok[..tok.len() - 1], 1u64 << 20),
        'G' | 'g' => (&tok[..tok.len() - 1], 1u64 << 30),
        _ => (tok, 1u64),
    };
    let val: f64 = num.parse().ok()?;
    Some((val * mult as f64) as u64)
}

/// Only `llmworker.js` under a JS runtime counts, never a line that only names it: #1286.
fn parse_worker_rss(ps_out: &str) -> Vec<WorkerProc> {
    ps_out
        .lines()
        .filter(|l| is_lmstudio_worker_cmd(l))
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid: i64 = it.next()?.parse().ok()?;
            let rss_kib: u64 = it.next()?.parse().ok()?;
            Some(WorkerProc { pid, rss_bytes: rss_kib * 1024, footprint_bytes: None })
        })
        .collect()
}

/// Footprint, never RSS (a server's RSS can read 0.1 GiB against 24 GB): #3514.
pub fn lmstudio_workers_footprint() -> Option<u64> {
    let out = bounded_stdout("ps", &["-axo", "pid=,rss=,command="], "ps-workers", SYS_PROBE_BOUND, &mut Vec::new())?;
    workers_footprint(&enrich_with_footprint(parse_worker_rss(&out), |pid| {
        u32::try_from(pid).ok().and_then(|p| darkmux_platform::current().process_footprint(p))
    }))
}

fn workers_footprint(workers: &[WorkerProc]) -> Option<u64> {
    workers.iter().map(|w| w.footprint_bytes).sum()
}

/// The probe is injected so the wiring is tested: #1821.
fn enrich_with_footprint(mut workers: Vec<WorkerProc>, probe: impl Fn(i64) -> Option<u64>) -> Vec<WorkerProc> {
    for w in &mut workers {
        w.footprint_bytes = probe(w.pid);
    }
    workers
}

/// One `ps` read for all of darkmux's servers, none when it runs none: #3450.
fn gather_servers(messages: &mut Vec<LedgerMessage>) -> Vec<ServerInput> {
    let listed = crate::engine::server::listed(&crate::engine::server::Dirs::under_home());
    if listed.is_empty() {
        return Vec::new();
    }
    let ps = bounded_stdout("ps", &["-axo", "pid=,pgid="], "ps-servers", SYS_PROBE_BOUND, messages);
    let host = darkmux_platform::current();
    listed
        .into_iter()
        .map(|server| {
            let memory_bytes = crate::engine::server::memory_in(server.pid, ps.as_deref(), &|p| host.process_footprint(p));
            ServerInput { server, memory_bytes }
        })
        .collect()
}

/// The runtime prefix rejects an editor, pager or grep line that names the script: #1286.
fn is_lmstudio_worker_cmd(line: &str) -> bool {
    let Some(idx) = line.find("llmworker.js") else {
        return false;
    };
    let prefix = &line[..idx];
    prefix.contains("node")
        || prefix.contains("LM Studio.app")
        || prefix.to_ascii_lowercase().contains("electron")
}


pub fn fmt_bytes(b: u64) -> String {
    if b >= 1_000_000_000 {
        format!("{:.2} GB", b as f64 / 1_000_000_000.0)
    } else if b >= 1_000_000 {
        format!("{:.0} MB", b as f64 / 1_000_000.0)
    } else if b >= 1_000 {
        format!("{:.0} KB", b as f64 / 1_000.0)
    } else {
        format!("{b} B")
    }
}

fn fmt_opt(b: Option<u64>) -> String {
    b.map(fmt_bytes).unwrap_or_else(|| "—".to_string())
}

/// By characters: identifiers can be CJK, and a byte slice panics mid-codepoint: #1286.
fn truncate_ident(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn owner_word(owner: Owner) -> &'static str {
    match owner {
        Owner::Darkmux => "darkmux",
        Owner::User => "user",
        Owner::Unknown => "unknown",
    }
}

fn severity_word(severity: Severity) -> &'static str {
    match severity {
        Severity::Info => "info",
        Severity::Warn => "warning",
        Severity::Error => "error",
        Severity::Unknown => "note",
    }
}

fn push_model_row(out: &mut String, m: &ModelRow, now_ms: u64) {
    let ident = truncate_ident(&m.identifier, 46);
    // The estimate's `~` and disclosure travel with the figure: #1819.
    let is_estimated = m.potential_source == Some(PotentialSource::Estimated);
    let state_word =
        if is_estimated { format!("{} (estimated)", m.state.as_str()) } else { m.state.as_str().to_string() };
    let potential_word =
        if is_estimated { format!("~{}", fmt_opt(m.potential_bytes)) } else { fmt_opt(m.potential_bytes) };
    out.push_str(&format!(
        "{:<46} {:<8} {:>8} {:>10} {:>10} {:>10} {:>10}  {}\n",
        ident,
        owner_word(m.owner),
        m.loaded_ctx,
        fmt_opt(m.weights_bytes),
        fmt_opt(m.kv_bytes_at_ctx),
        potential_word,
        fmt_opt(m.current_bytes),
        state_word,
    ));
    // Footnoted on the row where current exceeds potential: #1854.
    if let (Some(over), Some(cur)) = (m.over_price_bytes, m.current_bytes) {
        out.push_str(&format!(
            "  ↳ holds {} more than priced — the fit projection counts the measured {}\n",
            fmt_bytes(over),
            fmt_bytes(cur)
        ));
    }
    if let Some(h) = &m.shrink_hint {
        out.push_str(&format!("  ↳ {h}\n"));
    }
    if let Some(s) = &m.server {
        let measured = if m.current_bytes.is_some() { "measured" } else { "not measured" };
        let state = if s.answering { measured.to_string() } else { format!("{}, {measured}", s.silent_word(now_ms)) };
        out.push_str(&format!(
            "  ↳ {} server for `{}` on endpoint `{}` (port {}, pid {}), {state}\n",
            s.engine, s.model, s.endpoint, s.port, s.pid
        ));
    }
}

fn limit_desc(source: &LimitSource) -> &'static str {
    match source {
        LimitSource::Budget => "the #1243 AI-RAM budget",
        LimitSource::PhysicalPool => "physical pool — no #1243 budget configured",
        LimitSource::Unknown => "no budget and no readable pool",
    }
}

pub fn render_human(ledger: &ModelLedger) -> String {
    let mut out = String::new();
    out.push_str("machine resources — potential vs current (#1286)\n\n");
    out.push_str(&format!(
        "{:<46} {:<8} {:>8} {:>10} {:>10} {:>10} {:>10}  {}\n",
        "MODEL", "OWNER", "CTX", "WEIGHTS", "KV@CTX", "POTENTIAL", "CURRENT", "STATE"
    ));
    if ledger.models.is_empty() {
        out.push_str("  (no models loaded)\n");
    }
    for m in &ledger.models {
        push_model_row(&mut out, m, ledger.generated_at_ms);
    }
    let limit_desc = limit_desc(&ledger.limit_source);
    // Each gap is its own clause (#1819); the over-price count has none, only its row footnote: #1854.
    let mut count_clauses: Vec<String> = Vec::new();
    if ledger.machine.unpriced_models > 0 {
        count_clauses.push(format!("+{} unpriced", ledger.machine.unpriced_models));
    }
    if ledger.machine.estimated_models > 0 {
        count_clauses.push(format!("{} estimated", ledger.machine.estimated_models));
    }
    let counts_paren =
        if count_clauses.is_empty() { String::new() } else { format!(" ({})", count_clauses.join(", ")) };
    out.push_str(&format!(
        "\nmachine: potential {}{} · current {} · limit {} ({}) → {}\n",
        fmt_bytes(ledger.machine.potential_bytes),
        counts_paren,
        fmt_opt(ledger.machine.current_bytes),
        fmt_opt(ledger.limit_bytes),
        limit_desc,
        ledger.machine.state.as_str(),
    ));
    // The verdict's arithmetic, checkable from this line: #1821.
    out.push_str(&format!(
        "  other tenants {} · projected total {}\n",
        fmt_opt(ledger.machine.other_used_bytes),
        fmt_opt(ledger.machine.projected_total_bytes),
    ));
    if let Some(h) = &ledger.machine.shrink_hint {
        out.push_str(&format!("  ↳ {h}\n"));
    }
    out.push_str(&format!(
        "pressure: swap used {} · compressor {} · margin {}{}\n",
        fmt_opt(ledger.pressure.swap_used_bytes),
        fmt_opt(ledger.pressure.compressor_bytes),
        ledger
            .pressure
            .margin_percent
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "—".to_string()),
        if ledger.pressure.red { "  [PRESSURE RED]" } else { "" },
    ));
    out.push_str(&format!("attribution: {}\n", ledger.attribution_note));
    out.push_str(&format!(
        "gather: {} ms (kernel counters + lms metadata only — zero model dispatches, #1286)\n",
        ledger.gather_ms
    ));
    for m in &ledger.messages {
        out.push_str(&format!("{}: {}\n", severity_word(m.severity), m.text));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3275.
    #[test]
    fn a_platform_memory_snapshot_fills_the_ledgers_memory_rows() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let snap = darkmux_platform::MemorySnapshot {
            capacity_bytes: 8 * GIB,
            free_bytes: Some(2 * GIB),
            available_bytes: Some(5 * GIB),
            swap_used_bytes: Some(GIB),
        };
        let m = memory_rows_from_snapshot(&snap);
        assert_eq!(
            m.pool,
            Some(PoolSnapshot { capacity_bytes: 8 * GIB, used_bytes: Some(3 * GIB), available_bytes: Some(5 * GIB), free_bytes: Some(2 * GIB) })
        );
        assert_eq!(m.swap_used_bytes, Some(GIB));
        assert_eq!(m.margin_percent, Some(63), "5 of 8 GiB available, rounded");
        assert_eq!(m.compressor_bytes, None);
        let bare = darkmux_platform::MemorySnapshot { capacity_bytes: 8 * GIB, free_bytes: None, available_bytes: None, swap_used_bytes: None };
        let m = memory_rows_from_snapshot(&bare);
        assert_eq!(m.pool.unwrap().used_bytes, None, "no available figure, no used figure");
        assert_eq!(m.margin_percent, None);
    }

    /// The probed hybrid 35B judge arch, 20 KB/token: #1286.
    fn judge_arch() -> ArchFacts {
        ArchFacts {
            total_layers: 40,
            full_attention_layers: 10,
            kv_heads: 2,
            head_dim: 256,
            kv_bytes_per_element: 2,
        }
    }

    fn dense_arch() -> ArchFacts {
        ArchFacts {
            total_layers: 40,
            full_attention_layers: 40,
            kv_heads: 8,
            head_dim: 128,
            kv_bytes_per_element: 2,
        }
    }

    fn resident(id: &str, key: &str, ctx: u64) -> ResidentInput {
        ResidentInput { identifier: id.into(), model_key: key.into(), loaded_ctx: ctx }
    }

    fn base_inputs() -> LedgerInputs {
        LedgerInputs {
            residents: vec![
                resident("darkmux:judge", "judge", 65_536),
                resident("devstral", "devstral", 32_768),
            ],
            catalog: vec![
                CatalogFact { model_key: "judge".into(), size_bytes: Some(17_180_000_000) },
                CatalogFact { model_key: "devstral".into(), size_bytes: Some(13_000_000_000) },
            ],
            arch: BTreeMap::from([
                ("judge".to_string(), judge_arch()),
                ("devstral".to_string(), dense_arch()),
            ]),
            pool: Some(PoolSnapshot {
                capacity_bytes: 137_438_953_472,
                // 7 GB of other tenants: negligible against the 137.4 GB limit (#1821).
                used_bytes: Some(40_000_000_000),
                available_bytes: Some(90_000_000_000),
                free_bytes: Some(3_738_599_424),
            }),
            budget_bytes: None,
            swap_used_bytes: Some(0),
            compressor_bytes: Some(2_000_000_000),
            margin_percent: Some(43),
            workers: Some(vec![
                WorkerProc { pid: 1, rss_bytes: 18_000_000_000, footprint_bytes: None },
                WorkerProc { pid: 2, rss_bytes: 15_000_000_000, footprint_bytes: None },
            ]),
            residents_unknown: false,
            servers: Vec::new(),
            messages: Vec::new(),
        }
    }

    fn tf_server(memory: Option<u64>) -> ServerInput {
        ServerInput {
            server: crate::engine::server::EngineServer {
                endpoint: "tf".into(),
                engine: "tensorfold".into(),
                model: "TensorFold/q38".into(),
                served_name: "darkmux:TensorFold/q38".into(),
                n_ctx: 262_144,
                port: 8091,
                pid: 4242,
                started_at_ms: 1_000,
                answering: true,
            },
            memory_bytes: memory,
        }
    }

    /// Why: #3450.
    #[test]
    fn a_server_darkmux_started_is_its_own_row_and_not_another_tenant() {
        let server = 20_000_000_000;
        let mut inputs = base_inputs();
        inputs.pool.as_mut().unwrap().used_bytes = Some(60_000_000_000);
        inputs.servers = vec![tf_server(Some(server))];
        let l = compute_ledger(inputs, 0);
        assert_eq!(l.schema_version, "2.2");
        let row = l.models.iter().find(|m| m.server.is_some()).expect("a row for the server");
        assert_eq!(row.identifier, "darkmux:TensorFold/q38");
        assert_eq!(row.model_key, "TensorFold/q38");
        assert_eq!(row.owner, Owner::Darkmux);
        assert_eq!(row.loaded_ctx, 262_144);
        assert_eq!((row.current_bytes, row.potential_bytes), (Some(server), Some(server)), "measured, never the file size");
        assert_eq!(row.potential_source, Some(PotentialSource::Measured));
        assert_eq!(row.weights_bytes, None);
        assert_eq!(row.server.as_ref().map(|s| s.endpoint.as_str()), Some("tf"));
        assert_eq!(l.machine.current_bytes, Some(33_000_000_000 + server));
        assert_eq!(l.machine.other_used_bytes, Some(60_000_000_000 - 33_000_000_000 - server), "the server is not another tenant");
        assert_eq!(l.machine.unpriced_models, 0);
    }

    /// Why: #3450.
    #[test]
    fn a_measured_server_row_takes_the_machine_state_like_any_priced_row() {
        let mut inputs = base_inputs();
        inputs.servers = vec![tf_server(Some(5_000_000_000))];
        let l = compute_ledger(inputs, 0);
        assert_eq!(l.machine.state, LedgerState::Green, "fixture: a healthy machine");
        let row = l.models.iter().find(|m| m.server.is_some()).unwrap();
        assert_eq!(row.state, LedgerState::Green);
        let lms = l.models.iter().find(|m| m.server.is_none()).unwrap();
        assert_eq!(row.state, lms.state, "a server row and an LM Studio row read alike");
    }

    /// Why: #3450.
    #[test]
    fn a_server_row_takes_no_lm_studio_worker() {
        let mut inputs = base_inputs();
        inputs.servers = vec![tf_server(Some(5_000_000_000))];
        let l = compute_ledger(inputs, 0);
        assert_eq!(l.attribution, Attribution::PerProcess, "{}", l.attribution_note);
        let lms: u64 = l.models.iter().filter(|m| m.server.is_none()).filter_map(|m| m.current_bytes).sum();
        assert_eq!(lms, 33_000_000_000);
    }

    /// Why: #3450.
    #[test]
    fn an_unmeasured_server_is_unpriced_never_guessed() {
        let mut inputs = base_inputs();
        inputs.servers = vec![tf_server(None)];
        let l = compute_ledger(inputs, 0);
        let row = l.models.iter().find(|m| m.server.is_some()).unwrap();
        assert_eq!((row.current_bytes, row.potential_bytes, row.potential_source), (None, None, None));
        assert_eq!(l.machine.unpriced_models, 1);
        assert_ne!(l.machine.state, LedgerState::Green);
        let texts: Vec<&str> = l.messages.iter().map(|m| m.text.as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("could not be measured") && t.contains("TensorFold/q38")), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("arch facts")), "a server is never blamed on arch facts: {texts:?}");
    }

    /// Why: #3450.
    #[test]
    fn a_failed_lms_listing_still_counts_darkmuxs_servers() {
        let mut inputs = base_inputs();
        inputs.residents = Vec::new();
        inputs.residents_unknown = true;
        inputs.servers = vec![tf_server(Some(5_000_000_000))];
        let l = compute_ledger(inputs, 0);
        assert_eq!(l.models.len(), 1);
        assert_eq!(l.machine.other_used_bytes, Some(40_000_000_000 - 33_000_000_000 - 5_000_000_000));
    }

    /// Why: #3450.
    #[test]
    #[serial_test::serial]
    fn the_ledger_measures_a_server_with_the_shared_figure() {
        let home = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("DARKMUX_HOME");
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 30 & sleep 30"]);
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let pid = child.id();
        let stamp = darkmux_platform::current().process_start_stamp(pid).expect("a start stamp");
        let rec = darkmux_types::engine_record::EngineRecord {
            schema: darkmux_types::engine_record::ENGINE_RECORD_SCHEMA,
            endpoint: "tf".into(),
            engine: "tensorfold".into(),
            model: "m".into(),
            n_ctx: 8192,
            port: 1,
            pid,
            start_stamp: stamp,
            owner_pid: std::process::id(),
            argv: vec!["tf".into(), "--name".into(), "darkmux:m".into()],
            log: home.path().join("tf.log"),
            started_at_ms: 0,
            engine_version: "fake".into(),
        };
        darkmux_types::engine_record::write_in(&darkmux_types::engine_record::dir(), &rec).unwrap();
        let gathered = gather_servers(&mut Vec::new());
        let shared = crate::engine::server::memory(pid);
        let leader = darkmux_platform::current().process_footprint(pid);
        let _ = darkmux_types::child_registry::kill_group(pid, darkmux_types::child_registry::SIGKILL);
        let _ = child.wait();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(gathered.len(), 1);
        assert_eq!(gathered[0].memory_bytes, shared);
        if let Some(leader) = leader {
            assert!(gathered[0].memory_bytes.is_some_and(|m| m > leader), "the group, not the leader alone");
        }
    }

    /// Why: #3450.
    #[test]
    fn a_measured_figure_is_its_own_commitment() {
        let no_weights = || -> Option<u64> { None };
        assert_eq!(commitment_of(PotentialSource::Measured, 24_000_000_000, false, no_weights), Some(24_000_000_000));
        assert_eq!(commitment_of(PotentialSource::Estimated, 24_000_000_000, false, no_weights), None);
        assert_eq!(commitment_of(PotentialSource::Arch, 9, true, no_weights), Some(9));
    }

    /// Why: #3450.
    #[test]
    fn the_table_names_a_servers_engine_and_endpoint() {
        let mut inputs = base_inputs();
        inputs.servers = vec![tf_server(Some(5_000_000_000))];
        let text = render_human(&compute_ledger(inputs, 0));
        let at = text.lines().position(|l| l.starts_with("darkmux:TensorFold/q38")).expect(&text);
        let note = text.lines().nth(at + 1).unwrap_or_default();
        assert_eq!(note, "  ↳ tensorfold server for `TensorFold/q38` on endpoint `tf` (port 8091, pid 4242), measured", "{text}");
    }

    /// Why: #3450.
    #[test]
    fn the_table_says_not_answering_past_the_start_bound_and_not_measured() {
        let note_for = |memory: Option<u64>, answering: bool, generated_at_ms: u64| {
            let mut inputs = base_inputs();
            let mut s = tf_server(memory);
            s.server.answering = answering;
            inputs.servers = vec![s];
            let text = render_human(&compute_ledger(inputs, generated_at_ms));
            let at = text.lines().position(|l| l.starts_with("darkmux:TensorFold/q38")).expect(&text);
            text.lines().nth(at + 1).unwrap_or_default().to_string()
        };
        let bound = crate::engine::server::START_BOUND.as_millis() as u64;
        assert!(note_for(Some(5), false, 1_000 + 60_000).ends_with("starting the model, measured"));
        assert!(note_for(Some(5), false, 1_000 + bound + 1).ends_with("not answering, measured"));
        assert!(note_for(None, true, 1_000).ends_with(", not measured"));
    }

    // judge@65536 = weights + 1,342,177,280 + margin; devstral@32768 = weights + 5,368,709,120 + margin.
    const JUDGE_POTENTIAL: u64 = 17_180_000_000 + 1_342_177_280 + 750_000_000;
    const DEVSTRAL_POTENTIAL: u64 = 13_000_000_000 + 5_368_709_120 + 750_000_000;

    #[test]
    fn potential_math_matches_arch_estimator_rows() {
        let ledger = compute_ledger(base_inputs(), 1);
        let judge = &ledger.models[0];
        assert_eq!(judge.weights_bytes, Some(17_180_000_000));
        assert_eq!(judge.kv_per_token_bytes, Some(20_480));
        assert_eq!(judge.kv_bytes_at_ctx, Some(1_342_177_280));
        assert_eq!(judge.potential_bytes, Some(JUDGE_POTENTIAL));
        let dev = &ledger.models[1];
        assert_eq!(dev.potential_bytes, Some(DEVSTRAL_POTENTIAL));
        assert_eq!(
            ledger.machine.potential_bytes,
            JUDGE_POTENTIAL + DEVSTRAL_POTENTIAL
        );
    }

    #[test]
    fn ownership_partitions_on_the_darkmux_namespace() {
        let ledger = compute_ledger(base_inputs(), 1);
        assert_eq!(ledger.models[0].owner, Owner::Darkmux);
        assert_eq!(ledger.models[1].owner, Owner::User);
    }

    /// Why clamp to `max(potential, current)` and say so: #1854.
    #[test]
    fn a_resident_holding_more_than_its_potential_raises_the_projection_and_is_disclosed() {
        let mut inputs = base_inputs();
        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: 60_000_000_000, footprint_bytes: None },
            WorkerProc { pid: 2, rss_bytes: 5_000_000_000, footprint_bytes: None },
        ]);
        inputs.pool = Some(PoolSnapshot {
            capacity_bytes: 137_438_953_472,
            used_bytes: Some(70_000_000_000),
            available_bytes: Some(60_000_000_000),
            free_bytes: Some(3_000_000_000),
        });

        let ledger = compute_ledger(inputs, 1);
        let over: Vec<&ModelRow> = ledger
            .models
            .iter()
            .filter(|r| matches!((r.current_bytes, r.potential_bytes), (Some(c), Some(p)) if c > p))
            .collect();
        assert!(!over.is_empty(), "fixture must produce an over-potential row: {:?}", ledger.models);

        let effective: u64 = ledger
            .models
            .iter()
            .map(|r| match (r.current_bytes, r.potential_bytes) {
                (Some(c), Some(p)) => c.max(p),
                (_, Some(p)) => p,
                _ => 0,
            })
            .sum();
        let other = ledger.machine.other_used_bytes.expect("other_used");
        assert_eq!(
            ledger.machine.projected_total_bytes,
            Some(other + effective),
            "projection must use max(potential, current), not potential alone"
        );

        // The machine's sum is the same clamped sum, so `projected = other + potential` holds: #1854.
        assert_eq!(
            ledger.machine.potential_bytes, effective,
            "machine Σ potential must be the clamped sum too"
        );
        assert_eq!(
            ledger.machine.projected_total_bytes,
            Some(other + ledger.machine.potential_bytes),
            "projected = other_used + Σ potential must reconcile exactly"
        );

        let flagged: Vec<&ModelRow> = ledger.models.iter().filter(|r| r.over_price_bytes.is_some()).collect();
        assert_eq!(flagged.len(), 1, "exactly the over-potential row carries the overage");
        let r = flagged[0];
        assert_eq!(r.over_price_bytes, Some(r.current_bytes.unwrap() - r.potential_bytes.unwrap()));
        assert_eq!(ledger.machine.over_price_models, 1);

        // The overage disproves the estimate, not the fit, so the state does not move: #1854.
        assert_ne!(r.state, LedgerState::Amber, "an over-price row is not thereby unhealthy");

        assert!(
            ledger
                .messages
                .iter()
                .any(|m| m.severity == Severity::Warn && m.text.contains("more than darkmux priced it")),
            "an over-potential resident must be disclosed: {:?}",
            ledger.messages
        );
    }

    /// Why a floor of `max(1% of potential, 256 MiB)` gates only the disclosure: #1854.
    #[test]
    fn a_trivial_overage_clamps_the_projection_but_stays_silent() {
        let mut inputs = base_inputs();
        let over_by = 10 * 1024 * 1024; // 10 MiB
        let priced = compute_ledger(base_inputs(), 1).models[0].potential_bytes.expect("priced");
        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: priced + over_by, footprint_bytes: None },
            WorkerProc { pid: 2, rss_bytes: 1_000_000_000, footprint_bytes: None },
        ]);
        let ledger = compute_ledger(inputs, 1);
        assert!(
            !ledger.messages.iter().any(|m| m.text.contains("more than darkmux priced it")),
            "a sub-floor overage must not be announced: {:?}",
            ledger.messages
        );
        assert!(ledger.models.iter().all(|r| r.over_price_bytes.is_none()));
        assert_eq!(ledger.machine.over_price_models, 0);
        assert_eq!(
            ledger.machine.potential_bytes,
            ledger
                .models
                .iter()
                .map(|r| match (r.current_bytes, r.potential_bytes) {
                    (Some(c), Some(p)) => c.max(p),
                    (_, Some(p)) => p,
                    _ => 0,
                })
                .sum::<u64>(),
            "the clamp applies below the floor even though nothing is said"
        );
        assert!(
            ledger.machine.potential_bytes > priced + 1_000_000_000,
            "sanity: the clamped sum reflects the nudged worker"
        );
    }

    #[test]
    fn a_resident_within_its_potential_is_untouched_and_unremarked() {
        let ledger = compute_ledger(base_inputs(), 1);
        for r in &ledger.models {
            if let (Some(c), Some(p)) = (r.current_bytes, r.potential_bytes) {
                assert!(c <= p, "fixture should be well-priced: {} cur={c} pot={p}", r.identifier);
            }
        }
        assert!(
            !ledger.messages.iter().any(|m| m.text.contains("more than darkmux priced it")),
            "no over-potential message on a well-priced machine: {:?}",
            ledger.messages
        );
        assert!(ledger.models.iter().all(|r| r.over_price_bytes.is_none()));
        assert_eq!(ledger.machine.over_price_models, 0);
        assert_eq!(
            ledger.machine.potential_bytes,
            ledger.models.iter().filter_map(|r| r.potential_bytes).sum::<u64>(),
            "with nothing over price, the clamped sum IS the priced sum"
        );
    }

    /// Why: #1835, #1854.
    #[test]
    fn a_ctx_shrink_cannot_reclaim_below_what_the_resident_is_already_holding() {
        let row = ModelRow {
            identifier: "m".into(),
            model_key: "m".into(),
            owner: Owner::Darkmux,
            loaded_ctx: 32_768,
            weights_bytes: Some(13_000_000_000),
            kv_per_token_bytes: Some(163_840),
            kv_bytes_at_ctx: Some(163_840 * 32_768),
            potential_bytes: Some(19_118_709_120),
            potential_source: Some(PotentialSource::Arch),
            current_bytes: Some(15_000_000_000),
            state: LedgerState::Green,
            over_price_bytes: None,
            shrink_hint: None,
            server: None,
        };
        let naive = 163_840u64 * (32_768 - 4_096);
        assert_eq!(naive, 4_697_620_480);
        assert_eq!(achievable_ctx_saving(&row), 19_118_709_120 - 15_000_000_000);
        assert!(achievable_ctx_saving(&row) < naive, "the cap must bind here");

        let lazy = ModelRow { current_bytes: Some(1_000_000_000), ..row.clone() };
        assert_eq!(achievable_ctx_saving(&lazy), naive);

        let unattributed = ModelRow { current_bytes: None, ..row };
        assert_eq!(achievable_ctx_saving(&unattributed), naive);
    }


    #[test]
    fn sum_potential_equal_to_limit_is_green_inclusive() {
        // `used_bytes` pinned to the sum of current, so `other_used` is 0 (#1821) and only equality is tested.
        let mut inputs = base_inputs();
        inputs.pool = inputs.pool.map(|p| PoolSnapshot { used_bytes: Some(33_000_000_000), ..p });
        inputs.budget_bytes = Some(JUDGE_POTENTIAL + DEVSTRAL_POTENTIAL);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Green);
        assert!(ledger.machine.shrink_hint.is_none());
    }

    /// Why on the row and in the warning, never the machine line: #1854.
    #[test]
    fn render_human_footnotes_the_over_price_row_but_keeps_it_off_the_machine_line() {
        let mut inputs = base_inputs();
        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: 60_000_000_000, footprint_bytes: None },
            WorkerProc { pid: 2, rss_bytes: 5_000_000_000, footprint_bytes: None },
        ]);
        inputs.pool = Some(PoolSnapshot {
            capacity_bytes: 137_438_953_472,
            used_bytes: Some(70_000_000_000),
            available_bytes: Some(60_000_000_000),
            free_bytes: Some(3_000_000_000),
        });
        let text = render_human(&compute_ledger(inputs, 1));
        assert!(text.contains("more than priced"), "the row carries its own footnote: {text}");
        assert!(!text.contains("at measured"), "no glance-layer jargon: {text}");
    }

    #[test]
    fn render_human_leaves_an_ordinary_machine_line_unparenthesized() {
        let text = render_human(&compute_ledger(base_inputs(), 1));
        assert!(!text.contains("at measured"), "nothing over price ⇒ no clause: {text}");
        assert!(!text.contains("more than priced"), "and no row footnote: {text}");
        let machine_line = text.lines().find(|l| l.starts_with("machine: ")).expect("machine line");
        let potential_clause = machine_line.split(" · ").next().expect("potential clause");
        assert!(!potential_clause.contains('('), "no counts parenthetical at all: {machine_line}");
    }

    /// Why: #3287.
    #[test]
    fn render_human_names_the_limit_source_and_prints_the_shrink_hint_twice() {
        let mut inputs = base_inputs();
        inputs.pool = inputs.pool.map(|p| PoolSnapshot { used_bytes: Some(33_000_000_000), ..p });
        inputs.budget_bytes = Some(35_000_000_000);
        let ledger = compute_ledger(inputs, 1);
        let hint = ledger.machine.shrink_hint.clone().expect("amber names the shrink");
        let text = render_human(&ledger);
        assert!(text.contains("(the #1243 AI-RAM budget)"), "{text}");
        assert_eq!(text.matches(&format!("  ↳ {hint}\n")).count(), 2, "row and machine line: {text}");
        let row = text.lines().position(|l| l.starts_with("devstral")).expect("devstral row");
        assert_eq!(text.lines().nth(row + 1), Some(format!("  ↳ {hint}").as_str()), "under its row: {text}");

        let text = render_human(&compute_ledger(base_inputs(), 1));
        assert!(text.contains("(physical pool — no #1243 budget configured)"), "{text}");
        assert!(!text.contains("  ↳ "), "a green machine prints no hint: {text}");

        let mut inputs = base_inputs();
        inputs.pool = None;
        assert!(render_human(&compute_ledger(inputs, 1)).contains("(no budget and no readable pool)"));
    }

    /// Why: contract 5, #1854; a fleet peer a release behind sends a 2.0 payload.
    #[test]
    fn the_over_price_fields_default_to_absent_on_a_pre_1854_payload() {
        let mut v = serde_json::to_value(compute_ledger(base_inputs(), 1)).expect("serialize");
        v["machine"].as_object_mut().unwrap().remove("over_price_models");
        for m in v["models"].as_array_mut().unwrap() {
            m.as_object_mut().unwrap().remove("over_price_bytes");
        }
        let back: ModelLedger = serde_json::from_value(v).expect("a 2.0 payload must still parse");
        assert_eq!(back.machine.over_price_models, 0);
        assert!(back.models.iter().all(|r| r.over_price_bytes.is_none()));
    }

    #[test]
    fn green_when_sum_potential_fits_the_limit() {
        // The limit falls back to the physical pool, the fallback named: #1243.
        let ledger = compute_ledger(base_inputs(), 1);
        assert_eq!(ledger.machine.state, LedgerState::Green);
        assert_eq!(ledger.limit_source, LimitSource::PhysicalPool);
        assert_eq!(ledger.limit_bytes, Some(137_438_953_472));
        assert!(ledger.models.iter().all(|m| m.state == LedgerState::Green));
        assert!(ledger.machine.shrink_hint.is_none());
    }

    /// Why the verdict keys on `projected_total` (#1821), and the printed saving is capped (#1854).
    #[test]
    fn the_shrink_hint_prints_the_saving_that_can_materialize_not_the_kv_formula() {
        let mut inputs = base_inputs();
        inputs.pool = inputs.pool.map(|p| PoolSnapshot { used_bytes: Some(33_000_000_000), ..p });
        // Overshoot chosen so devstral covers it under its 4.12 GB ceiling, while ctx 4096 prices 4.70 GB.
        let projected = JUDGE_POTENTIAL + DEVSTRAL_POTENTIAL;
        let overshoot = 4_100_000_000u64;
        inputs.budget_bytes = Some(projected - overshoot);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Amber);
        let hint = ledger.machine.shrink_hint.clone().expect("amber names a shrink");
        assert!(hint.contains("reload devstral at ctx 4096"), "hint: {hint}");
        assert!(hint.contains("cuts 4.12 GB"), "hint: {hint}");
        assert!(!hint.contains("4.70 GB"), "the KV formula's figure must not print: {hint}");
    }

    /// Why: #1854. Amber here comes from other tenants (#1821), where no ctx cut helps.
    #[test]
    fn a_hint_with_no_positive_saving_anywhere_falls_to_the_no_shrinkable_context_arm() {
        let mut inputs = base_inputs();
        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: 20_000_000_000, footprint_bytes: None },
            WorkerProc { pid: 2, rss_bytes: 20_000_000_000, footprint_bytes: None },
        ]);
        inputs.pool = inputs.pool.map(|p| PoolSnapshot { used_bytes: Some(47_000_000_000), ..p });
        inputs.budget_bytes = Some(44_000_000_000);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.over_price_models, 2, "{:?}", ledger.models);
        assert_eq!(ledger.machine.state, LedgerState::Amber, "{:?}", ledger.machine);
        let hint = ledger.machine.shrink_hint.clone().expect("amber names a hint");
        assert!(hint.contains("no shrinkable context"), "hint: {hint}");
        assert!(!hint.contains("0 B"), "hint: {hint}");
    }

    /// Why the ctx that reaches the capped saving, not the floor: #1854.
    #[test]
    fn the_fallback_hint_names_the_ctx_that_reaches_the_capped_saving_not_the_floor() {
        // judge (rank-paired by weights) can give back 322,177,280 B, reached at ctx 49152; devstral 0.22 GB.
        // The 0.39 GB overshoot exceeds both, so the fallback names judge.
        let mut inputs = base_inputs();
        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: 18_950_000_000, footprint_bytes: None },
            WorkerProc { pid: 2, rss_bytes: 18_900_000_000, footprint_bytes: None },
        ]);
        inputs.pool = inputs.pool.map(|p| PoolSnapshot { used_bytes: Some(37_850_000_000), ..p });
        inputs.budget_bytes = Some(38_000_000_000);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Amber, "{:?}", ledger.machine);
        let hint = ledger.machine.shrink_hint.clone().expect("amber names a hint");
        assert!(hint.contains("no single ctx reduction reaches green"), "hint: {hint}");
        assert!(hint.contains("largest single saving is judge at ctx 49152 (322 MB)"), "hint: {hint}");
    }

    /// Why: #1854.
    #[test]
    fn the_over_price_floor_is_exclusive_at_the_boundary() {
        // devstral's floor is 256 MiB; judge's larger RSS sends the boundary figure to devstral.
        let floor = 256u64 * 1024 * 1024;
        let at_floor = DEVSTRAL_POTENTIAL + floor;
        for (rss, expect_disclosed) in [(at_floor, false), (at_floor + 1, true)] {
            let mut inputs = base_inputs();
            inputs.workers = Some(vec![
                WorkerProc { pid: 1, rss_bytes: 30_000_000_000, footprint_bytes: None },
                WorkerProc { pid: 2, rss_bytes: rss, footprint_bytes: None },
            ]);
            let ledger = compute_ledger(inputs, 1);
            let dev = ledger.models.iter().find(|r| r.model_key == "devstral").unwrap();
            assert_eq!(dev.current_bytes, Some(rss), "fixture pairing");
            assert_eq!(dev.over_price_bytes.is_some(), expect_disclosed, "rss={rss} {dev:?}");
            assert_eq!(ledger.machine.potential_bytes, 30_000_000_000 + rss);
        }
    }

    /// Why: #1854.
    #[test]
    fn render_human_machine_line_counts_join_unpriced_then_estimated() {
        let mut inputs = base_inputs();
        inputs.catalog.push(CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) });
        inputs.residents.push(resident("microsoft/phi-4", "phi-4-gguf", 8_192));
        inputs.residents.push(resident("mystery", "mystery", 8_192));
        let ledger = compute_ledger(inputs.clone(), 1);
        assert_eq!((ledger.machine.unpriced_models, ledger.machine.estimated_models), (1, 1));
        let text = render_human(&ledger);
        assert!(text.contains(" (+1 unpriced, 1 estimated) · current"), "{text}");

        inputs.residents.retain(|r| r.model_key != "phi-4-gguf");
        let text = render_human(&compute_ledger(inputs, 1));
        assert!(text.contains(" (+1 unpriced) · current"), "{text}");
    }

    #[test]
    fn amber_verdict_and_shrink_hint_key_on_projected_total_not_darkmux_alone() {
        let mut inputs = base_inputs();
        // `other_used` = 135 - 33 = 102 GB, most of the 137.44 GB limit before darkmux's own share.
        inputs.pool = inputs.pool.map(|p| PoolSnapshot { used_bytes: Some(135_000_000_000), ..p });
        let ledger = compute_ledger(inputs, 1);

        let sum_potential = JUDGE_POTENTIAL + DEVSTRAL_POTENTIAL;
        assert!(
            sum_potential <= 137_438_953_472,
            "the darkmux-alone sum must still fit — that's the whole point of this test"
        );
        assert_eq!(
            ledger.machine.other_used_bytes,
            Some(102_000_000_000),
            "other_used = pool.used_bytes - darkmux current, emitted so the arithmetic is checkable"
        );
        assert_eq!(
            ledger.machine.projected_total_bytes,
            Some(102_000_000_000 + sum_potential),
            "projected_total = other_used + Σ potential"
        );
        assert_eq!(
            ledger.machine.state,
            LedgerState::Amber,
            "other tenants push the PROJECTED total over the limit even though darkmux's own sum fits — \
             a cascade that ignores other_used would report Green here"
        );
        assert!(ledger.machine.shrink_hint.is_some());
    }

    #[test]
    fn budget_wins_over_physical_pool_as_the_limit() {
        let mut inputs = base_inputs();
        inputs.budget_bytes = Some(64_000_000_000);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.limit_source, LimitSource::Budget);
        assert_eq!(ledger.limit_bytes, Some(64_000_000_000));
    }

    #[test]
    fn amber_made_it_by_luck_names_a_shrink_hint() {
        // `used_bytes` pinned to the sum of current, so `other_used` is 0: #1821.
        let mut inputs = base_inputs();
        inputs.pool = inputs.pool.map(|p| PoolSnapshot { used_bytes: Some(33_000_000_000), ..p });
        inputs.budget_bytes = Some(35_000_000_000);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Amber);
        let hint = ledger.machine.shrink_hint.as_deref().expect("amber names the shrink");
        assert!(hint.contains("devstral"), "hint targets the KV hog: {hint}");
        assert!(hint.contains("reload"), "covering hint suggests a reload ctx: {hint}");
        let dev = ledger.models.iter().find(|m| m.model_key == "devstral").unwrap();
        assert_eq!(dev.shrink_hint.as_deref(), Some(hint));
    }

    #[test]
    fn amber_row_tint_distinguishes_materialized_from_lucky() {
        // Machine amber; judge is fully materialized (green row), devstral still lazy (amber row).
        let mut inputs = base_inputs();
        inputs.budget_bytes = Some(35_000_000_000);
        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: JUDGE_POTENTIAL + 1_000_000, footprint_bytes: None },
            WorkerProc { pid: 2, rss_bytes: 10_000_000_000, footprint_bytes: None },
        ]);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Amber);
        let judge = ledger.models.iter().find(|m| m.model_key == "judge").unwrap();
        let dev = ledger.models.iter().find(|m| m.model_key == "devstral").unwrap();
        assert_eq!(judge.state, LedgerState::Green, "materialized commitment is paid");
        assert_eq!(dev.state, LedgerState::Amber, "unmaterialized commitment is the luck");
    }

    #[test]
    fn red_when_current_exceeds_the_limit() {
        let mut inputs = base_inputs();
        inputs.budget_bytes = Some(30_000_000_000); // Σ current 33 GB > 30 GB
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Red);
        assert!(ledger.models.iter().all(|m| m.state == LedgerState::Red));
    }

    #[test]
    fn swap_alone_is_a_row_not_a_red_trigger() {
        // Swap in use reports, never alarms: #3907.
        let mut inputs = base_inputs();
        inputs.swap_used_bytes = Some(64 << 30); // 64 GiB — absurd, still not a trigger
        let ledger = compute_ledger(inputs, 1);
        assert!(!ledger.pressure.red);
        assert_eq!(ledger.machine.state, LedgerState::Green);
        assert_eq!(ledger.pressure.swap_used_bytes, Some(64 << 30));
    }

    #[test]
    fn red_on_memory_pressure_free_percent_signal() {
        let mut inputs = base_inputs();
        inputs.margin_percent = Some(MARGIN_PERCENT_RED - 1);
        let ledger = compute_ledger(inputs, 1);
        assert!(ledger.pressure.red);
        assert_eq!(ledger.machine.state, LedgerState::Red);
    }

    #[test]
    fn compressor_alone_is_a_row_not_a_red_trigger_v1() {
        // Growth detection needs history one snapshot lacks: #1286.
        let mut inputs = base_inputs();
        inputs.compressor_bytes = Some(60_000_000_000);
        let ledger = compute_ledger(inputs, 1);
        assert!(!ledger.pressure.red);
        assert_eq!(ledger.machine.state, LedgerState::Green);
    }

    #[test]
    fn per_process_attribution_rank_matches_and_documents_itself() {
        let ledger = compute_ledger(base_inputs(), 1);
        assert_eq!(ledger.attribution, Attribution::PerProcess);
        assert!(ledger.attribution_note.contains("rank-matched"));
        let judge = ledger.models.iter().find(|m| m.model_key == "judge").unwrap();
        assert_eq!(judge.current_bytes, Some(18_000_000_000));
        let dev = ledger.models.iter().find(|m| m.model_key == "devstral").unwrap();
        assert_eq!(dev.current_bytes, Some(15_000_000_000));
        assert_eq!(ledger.machine.current_bytes, Some(33_000_000_000));
    }

    #[test]
    fn shared_worker_degrades_to_estimated_split_documented_in_output() {
        // One worker for two residents: split by potential, "estimated": #1286.
        let mut inputs = base_inputs();
        inputs.workers = Some(vec![WorkerProc { pid: 1, rss_bytes: 30_000_000_000, footprint_bytes: None }]);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.attribution, Attribution::Estimated);
        assert!(ledger.attribution_note.contains("split proportional to potential"));
        let judge = ledger.models.iter().find(|m| m.model_key == "judge").unwrap();
        let dev = ledger.models.iter().find(|m| m.model_key == "devstral").unwrap();
        assert_eq!(
            judge.current_bytes.unwrap() + dev.current_bytes.unwrap(),
            30_000_000_000
        );
        assert!(judge.current_bytes.unwrap() > dev.current_bytes.unwrap());
        assert_eq!(ledger.machine.current_bytes, Some(30_000_000_000));
    }

    #[test]
    fn no_workers_with_residents_is_unavailable_not_zero() {
        let mut inputs = base_inputs();
        inputs.workers = Some(Vec::new());
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.attribution, Attribution::Unavailable);
        assert!(ledger.machine.current_bytes.is_none());
        assert!(ledger.models.iter().all(|m| m.current_bytes.is_none()));
    }

    /// Why: #3616.
    #[test]
    fn a_failed_resident_probe_is_marked_unknown_in_process_only() {
        let mut inputs = base_inputs();
        inputs.residents_unknown = true;
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.residents_read, ResidentsRead::Unknown);
        let wire = serde_json::to_value(&ledger).unwrap();
        assert!(wire.get("residents_read").is_none(), "no wire change: {wire}");
        assert_eq!(compute_ledger(base_inputs(), 1).residents_read, ResidentsRead::Listed);
    }

    /// Why: #3616.
    #[test]
    fn a_not_reported_ledger_says_so_with_the_engines_reason() {
        let ledger = gather_residents_not_reported("`local-8080` does not report which models it has loaded");
        assert_eq!(
            ledger.residents_read,
            ResidentsRead::NotReported("`local-8080` does not report which models it has loaded".into())
        );
        assert_eq!(gather_residents_unknown("`lms ps` timed out").residents_read, ResidentsRead::Unknown);
    }

    #[test]
    fn failed_worker_enumeration_is_unavailable() {
        let mut inputs = base_inputs();
        inputs.workers = None;
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.attribution, Attribution::Unavailable);
        assert!(ledger.attribution_note.contains("enumeration failed"));
    }

    #[test]
    fn unpriceable_resident_undercount_is_warned_and_blocks_green() {
        // No arch facts and no catalog entry: unpriced, warned, and green is not claimed.
        let mut inputs = base_inputs();
        inputs.residents.push(resident("mystery", "mystery-model", 8_192));
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.unpriced_models, 1);
        assert!(ledger.messages.iter().any(|m| m.severity == Severity::Warn && m.text.contains("mystery-model")));
        assert_eq!(ledger.machine.state, LedgerState::Unknown);
        let mystery = ledger.models.iter().find(|m| m.model_key == "mystery-model").unwrap();
        assert_eq!(mystery.state, LedgerState::Unknown);
        assert!(mystery.potential_bytes.is_none());
    }

    #[test]
    fn no_pool_and_no_budget_is_unknown_limit() {
        let mut inputs = base_inputs();
        inputs.pool = None;
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.limit_source, LimitSource::Unknown);
        assert!(ledger.limit_bytes.is_none());
        assert_eq!(ledger.machine.state, LedgerState::Unknown);
    }

    #[test]
    fn pressure_red_wins_even_without_a_limit() {
        let mut inputs = base_inputs();
        inputs.pool = None;
        inputs.margin_percent = Some(MARGIN_PERCENT_RED - 1);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Red);
    }

    #[test]
    fn empty_machine_is_green_under_a_limit() {
        let inputs = LedgerInputs {
            pool: base_inputs().pool,
            workers: Some(Vec::new()),
            ..Default::default()
        };
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Green);
        assert_eq!(ledger.machine.potential_bytes, 0);
        assert_eq!(ledger.machine.current_bytes, Some(0));
    }


    const VM_STAT: &str = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
        Pages free:                              228186.\n\
        Pages active:                           2733923.\n\
        Pages inactive:                         2115594.\n\
        Pages occupied by compressor:            131072.\n\
        Pages wired down:                        450334.\n";

    #[test]
    fn vm_stat_parsers_read_free_and_compressor_pages() {
        assert_eq!(parse_vm_stat_page_size(VM_STAT), 16_384);
        assert_eq!(parse_vm_stat_pages(VM_STAT, "Pages free"), Some(228_186));
        assert_eq!(
            parse_vm_stat_pages(VM_STAT, "Pages occupied by compressor"),
            Some(131_072)
        );
        assert_eq!(parse_vm_stat_pages(VM_STAT, "Pages purgeable"), None);
    }

    // Round page counts so the byte math is checkable; separate from `VM_STAT`, whose test
    // needs `Pages purgeable` absent.
    const VM_STAT_FULL: &str = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
        Pages free:                              1000.\n\
        Pages active:                            2000.\n\
        Pages inactive:                          1500.\n\
        Pages speculative:                        300.\n\
        Pages purgeable:                          200.\n\
        Pages wired down:                         900.\n\
        Pages occupied by compressor:             700.\n";

    /// Why Activity-Monitor-style, not `capacity - free`: #1821. (900 + 700 + 3300) x 16384 = 80,281,600.
    #[test]
    fn pool_used_bytes_is_activity_monitor_style() {
        let (used, _available, _free, _compressor) = parse_pool_from_vm_stat(VM_STAT_FULL);
        assert_eq!(used, Some(80_281_600));
    }

    /// Why the colloquial figure: #1821. (1000 + 1500 + 300) x 16384 = 45,875,200.
    #[test]
    fn pool_available_bytes_is_the_colloquial_figure_not_truly_free() {
        let (_used, available, free, _compressor) = parse_pool_from_vm_stat(VM_STAT_FULL);
        assert_eq!(available, Some(45_875_200));
        assert_eq!(free, Some(16_384_000));
        assert_ne!(available, free, "available and free must be DIFFERENT figures, not the same one twice");
    }

    #[test]
    fn pool_compressor_bytes_is_unchanged_by_the_fold_into_one_helper() {
        let (_used, _available, _free, compressor) = parse_pool_from_vm_stat(VM_STAT_FULL);
        assert_eq!(compressor, Some(11_468_800));
    }

    /// Why: #1286, #1821.
    #[test]
    fn pool_decomposition_degrades_each_figure_independently_on_a_missing_label() {
        let (used, available, free, compressor) = parse_pool_from_vm_stat(VM_STAT);
        assert_eq!(used, None, "used needs purgeable, which VM_STAT lacks");
        assert_eq!(available, None, "available needs speculative, which VM_STAT also lacks");
        assert_eq!(free, Some(228_186 * 16_384));
        assert_eq!(compressor, Some(131_072 * 16_384));
    }

    #[test]
    fn swapusage_used_bytes_parses_the_kernel_shape() {
        let s = "total = 2048.00M  used = 1058.25M  free = 989.75M  (encrypted)";
        assert_eq!(
            parse_swapusage_used_bytes(s),
            Some((1058.25f64 * (1u64 << 20) as f64) as u64)
        );
        let zero = "total = 0.00M  used = 0.00M  free = 0.00M  (encrypted)";
        assert_eq!(parse_swapusage_used_bytes(zero), Some(0));
        let gig = "total = 4.00G  used = 1.50G  free = 2.50G  (encrypted)";
        assert_eq!(parse_swapusage_used_bytes(gig), Some((1.5f64 * (1u64 << 30) as f64) as u64));
        assert_eq!(parse_swapusage_used_bytes("nonsense"), None);
    }

    /// Why: #3287.
    #[test]
    fn memory_rows_compose_the_four_kernel_reads_and_degrade_per_read() {
        let swap = "total = 2048.00M  used = 1.00M  free = 2047.00M  (encrypted)";
        let rows = memory_rows_from_kernel(Some(VM_STAT_FULL), Some(" 137438953472\n"), Some(swap), Some("43\n"));
        let pool = rows.pool.expect("a capacity makes a pool");
        assert_eq!(pool.capacity_bytes, 137_438_953_472);
        assert_eq!(
            (pool.used_bytes, pool.available_bytes, pool.free_bytes),
            (Some(80_281_600), Some(45_875_200), Some(16_384_000))
        );
        assert_eq!(rows.compressor_bytes, Some(11_468_800));
        assert_eq!(rows.swap_used_bytes, Some(1 << 20));
        assert_eq!(rows.margin_percent, Some(43));

        let rows = memory_rows_from_kernel(None, Some("137438953472"), None, Some("not a number"));
        let pool = rows.pool.expect("capacity alone still makes a pool");
        assert_eq!((pool.used_bytes, pool.available_bytes, pool.free_bytes), (None, None, None));
        assert_eq!((rows.compressor_bytes, rows.swap_used_bytes, rows.margin_percent), (None, None, None));

        let rows = memory_rows_from_kernel(Some(VM_STAT_FULL), Some("garbage"), None, None);
        assert!(rows.pool.is_none(), "no pool without a readable capacity");
        assert_eq!(rows.compressor_bytes, Some(11_468_800), "the compressor row does not need the capacity");
    }

    /// Why: #1821.
    #[test]
    fn workers_pair_by_weights_so_a_huge_ctx_does_not_outrank_real_weights() {
        let g = |x: f64| (x * (1u64 << 30) as f64) as u64;
        let mut inputs = base_inputs();
        inputs.residents.clear();
        inputs.catalog.clear();

        inputs.catalog.push(CatalogFact { model_key: "small-huge-ctx".into(), size_bytes: Some(g(2.01)) });
        inputs.residents.push(resident("darkmux:small", "small-huge-ctx", 120_000));
        inputs.catalog.push(CatalogFact { model_key: "big-small-ctx".into(), size_bytes: Some(g(8.43)) });
        inputs.residents.push(resident("user/big", "big-small-ctx", 16_384));

        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: g(11.74), footprint_bytes: Some(g(3.25)) },
            WorkerProc { pid: 2, rss_bytes: g(0.25), footprint_bytes: Some(g(2.77)) },
        ]);

        let ledger = compute_ledger(inputs, 1);
        let small = ledger.models.iter().find(|m| m.model_key == "small-huge-ctx").unwrap();
        let big = ledger.models.iter().find(|m| m.model_key == "big-small-ctx").unwrap();

        assert_eq!(big.current_bytes, Some(g(11.74)));
        assert_eq!(small.current_bytes, Some(g(2.77)));
        assert!(small.potential_bytes.unwrap() > big.potential_bytes.unwrap(), "the trap this guards");
    }

    /// Why: #1821 (inlined, a mutation that stopped filling the footprint passed every test).
    #[test]
    fn enrichment_fills_every_worker_from_the_probe() {
        let ws = vec![
            WorkerProc { pid: 7, rss_bytes: 100, footprint_bytes: None },
            WorkerProc { pid: 9, rss_bytes: 200, footprint_bytes: None },
        ];
        let out = enrich_with_footprint(ws, |pid| Some((pid as u64) * 1_000));
        assert_eq!(out[0].footprint_bytes, Some(7_000));
        assert_eq!(out[1].footprint_bytes, Some(9_000));
        assert_eq!(out[0].memory_bytes(), 7_000);
    }

    #[test]
    fn enrichment_leaves_none_when_the_probe_declines() {
        let ws = vec![WorkerProc { pid: 7, rss_bytes: 4_242, footprint_bytes: None }];
        let out = enrich_with_footprint(ws, |_| None);
        assert_eq!(out[0].footprint_bytes, None);
        assert_eq!(out[0].memory_bytes(), 4_242);
    }

    /// The two backend shapes measured live: #1821.
    #[test]
    fn worker_memory_takes_whichever_counter_the_backend_actually_populates() {
        let g = |x: f64| (x * (1u64 << 30) as f64) as u64;

        let mlx_35b = WorkerProc { pid: 1, rss_bytes: g(0.14), footprint_bytes: Some(g(22.27)) };
        assert_eq!(mlx_35b.memory_bytes(), g(22.27));

        let gguf_phi4 = WorkerProc { pid: 2, rss_bytes: g(11.74), footprint_bytes: Some(g(3.25)) };
        assert_eq!(gguf_phi4.memory_bytes(), g(11.74));

        assert!(gguf_phi4.footprint_bytes.unwrap() < gguf_phi4.rss_bytes);
    }

    #[test]
    fn worker_memory_falls_back_to_rss_when_footprint_is_unavailable() {
        let w = WorkerProc { pid: 3, rss_bytes: 5_000_000_000, footprint_bytes: None };
        assert_eq!(w.memory_bytes(), 5_000_000_000);
    }

    #[test]
    fn worker_memory_never_sums_the_two_counters() {
        let w = WorkerProc { pid: 4, rss_bytes: 3_000_000_000, footprint_bytes: Some(2_000_000_000) };
        assert_eq!(w.memory_bytes(), 3_000_000_000);
        assert_ne!(w.memory_bytes(), 5_000_000_000);
    }

    /// Why: #1821.
    #[test]
    fn machine_current_totals_the_larger_counter_not_rss() {
        let g = |x: f64| (x * (1u64 << 30) as f64) as u64;
        let mut inputs = base_inputs();
        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: g(0.14), footprint_bytes: Some(g(22.27)) },
            WorkerProc { pid: 2, rss_bytes: g(0.25), footprint_bytes: Some(g(2.77)) },
        ]);
        let ledger = compute_ledger(inputs, 1);
        let total = ledger.machine.current_bytes.expect("attributed");
        assert_eq!(total, g(22.27) + g(2.77));
        assert!(total > g(20.0));
    }

    #[test]
    fn worker_rss_filters_llmworker_rows_and_scales_kib() {
        let ps = "  735  18432000 /Applications/LM Studio.app/Contents/Resources/app/.webpack/main/llmworker.js --stdio\n\
             812      2048 /usr/libexec/somethingelse\n\
             990    512000 node /opt/lmstudio/llmworker.js\n";
        let workers = parse_worker_rss(ps);
        assert_eq!(workers.len(), 2);
        assert_eq!(workers[0], WorkerProc { pid: 735, rss_bytes: 18_432_000 * 1024, footprint_bytes: None });
        assert_eq!(workers[1], WorkerProc { pid: 990, rss_bytes: 512_000 * 1024, footprint_bytes: None });
    }

    #[test]
    fn worker_rss_rejects_phantom_llmworker_lines() {
        // Only the runtime-prefixed rows (735, 990) survive: #1286.
        let ps = "  735  18432000 /Applications/LM Studio.app/Contents/Resources/app/.webpack/main/llmworker.js --stdio\n\
             990    512000 node /opt/lmstudio/llmworker.js\n\
             111      4096 vim llmworker.js\n\
             222      8192 grep -r llmworker src/\n\
             333      2048 tail -f /opt/lmstudio/logs/llmworker.js\n";
        let workers = parse_worker_rss(ps);
        assert_eq!(workers.len(), 2, "only the two real workers match, not vim/grep/tail");
        assert_eq!(workers[0].pid, 735);
        assert_eq!(workers[1].pid, 990);
        assert!(is_lmstudio_worker_cmd(
            "  990 512000 node /opt/lmstudio/llmworker.js"
        ));
        assert!(!is_lmstudio_worker_cmd("  111 4096 vim llmworker.js"));
        assert!(!is_lmstudio_worker_cmd("  222 8192 grep -r llmworker src/"));
    }

    #[test]
    fn fmt_bytes_matches_the_lms_decimal_convention() {
        assert_eq!(fmt_bytes(17_180_000_000), "17.18 GB");
        assert_eq!(fmt_bytes(512_000_000), "512 MB");
        assert_eq!(fmt_bytes(20_480), "20 KB");
        assert_eq!(fmt_bytes(0), "0 B");
    }

    #[test]
    fn render_human_carries_the_observer_cost_and_attribution() {
        let mut ledger = compute_ledger(base_inputs(), 1);
        ledger.gather_ms = 42;
        let text = render_human(&ledger);
        assert!(text.contains("gather: 42 ms"), "observer-cost stamp rendered");
        assert!(text.contains("zero model dispatches"));
        assert!(text.contains("rank-matched"), "attribution note rendered verbatim");
        assert!(text.contains("physical pool — no #1243 budget configured"));
        assert!(text.contains("darkmux:judge"));
    }

    #[test]
    fn json_payload_round_trips_and_names_the_fields_the_viewer_reads() {
        let ledger = compute_ledger(base_inputs(), 123);
        let v = serde_json::to_value(&ledger).expect("serializes");
        assert_eq!(v["schema_version"], LEDGER_SCHEMA_VERSION);
        assert_eq!(v["machine"]["state"], "green");
        assert_eq!(v["attribution"], "per_process");
        assert_eq!(v["limit_source"], "physical_pool");
        assert_eq!(v["models"][0]["owner"], "darkmux");
        let back: ModelLedger = serde_json::from_value(v).expect("round-trips");
        assert_eq!(back, ledger);
    }

    /// Why: #3428.
    #[cfg(unix)]
    #[test]
    fn the_catalog_is_reused_until_a_resident_is_missing_from_it() {
        let tmp = tempfile::tempdir().unwrap();
        let resident = tmp.path().join("resident");
        let ls_calls = tmp.path().join("ls-calls");
        std::fs::write(&resident, "m").unwrap();
        let bin = tmp.path().join("lms");
        std::fs::write(
            &bin,
            format!(
                r#"#!/bin/sh
key=$(cat '{resident}')
case "$1" in
  ps) echo "[{{\"identifier\":\"darkmux:$key\",\"modelKey\":\"$key\",\"status\":\"idle\",\"sizeBytes\":1000000000,\"contextLength\":4096}}]" ;;
  ls) echo x >> '{ls_calls}'; echo "[{{\"modelKey\":\"$key\",\"sizeBytes\":1000000000,\"type\":\"llm\"}}]" ;;
  *) exit 1 ;;
esac
"#,
                resident = resident.display(),
                ls_calls = ls_calls.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = bin.to_string_lossy().into_owned();
        let ls_count = || std::fs::read_to_string(&ls_calls).map(|s| s.lines().count()).unwrap_or(0);

        let first = gather_with_bin(&bin);
        let mut second = gather_with_bin(&bin);
        assert_eq!(ls_count(), 1, "the second gather reuses the catalog");
        assert_eq!(second.models.len(), 1);
        // Only what the catalog prices is compared; the rest moves with the host, so it is fixed here.
        let row = &mut second.models[0];
        row.state = LedgerState::Red;
        row.current_bytes = Some(1);
        row.over_price_bytes = None;
        row.shrink_hint = Some("moved".into());
        let priced = |rows: &[ModelRow]| -> Vec<_> {
            rows.iter()
                .map(|r| {
                    let catalog = (r.weights_bytes, r.kv_per_token_bytes, r.kv_bytes_at_ctx, r.potential_bytes);
                    (r.identifier.clone(), r.model_key.clone(), r.owner, r.loaded_ctx, catalog, r.potential_source)
                })
                .collect()
        };
        assert_eq!(priced(&first.models), priced(&second.models), "the reused catalog prices the resident the same");

        std::fs::write(&resident, "n").unwrap();
        let third = gather_with_bin(&bin);
        assert_eq!(ls_count(), 2, "a resident missing from the catalog reads `ls` again");
        assert_eq!(third.models[0].model_key, "n");
    }

    /// Why: #3428.
    #[test]
    fn a_catalog_is_fresh_only_within_its_ttl() {
        let at = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let rows = vec![serde_json::json!({"modelKey": "m"})];
        let fresh = |now, keys: &[&str]| catalog_is_fresh(at, now, &rows, keys);
        assert!(fresh(at + CATALOG_TTL - std::time::Duration::from_secs(1), &["m"]));
        assert!(!fresh(at + CATALOG_TTL, &["m"]), "stale at the TTL");
        assert!(!fresh(at - std::time::Duration::from_secs(1), &["m"]), "a clock that went back is stale");
        assert!(!fresh(at, &["m", "other"]), "a resident it doesn't name");
        assert!(fresh(at, &[]), "no residents: any fresh catalog will do");
        assert!(fresh(at, &["m", ""]), "a resident with no model key can't be priced from any catalog, so it forces no read");
    }

    /// A missing `lms` degrades every probe to an `error` (#1821); kernel probes run for real.
    #[test]
    fn gather_with_missing_lms_degrades_loud_and_stamps_cost() {
        let ledger = gather_with_bin("/nonexistent/darkmux-test-lms-bin");
        assert!(ledger.models.is_empty());
        assert!(
            ledger.messages.iter().any(|m| m.severity == Severity::Error && m.text.contains("ps")),
            "lms ps failure surfaces as an error-severity message: {:?}",
            ledger.messages
        );
        // A failed `lms ps` is residents unknown (#3076); a real Red on the host outranks Unknown.
        assert_eq!(ledger.attribution, Attribution::Unavailable);
        assert!(ledger.attribution_note.contains("lms ps"), "{}", ledger.attribution_note);
        if ledger.machine.state != LedgerState::Red {
            assert_eq!(ledger.machine.state, LedgerState::Unknown);
        }
        assert_eq!(ledger.schema_version, LEDGER_SCHEMA_VERSION);
        assert!(ledger.generated_at_ms > 1_700_000_000_000);
        // `gather_ms` may be 0 on a fast box.
        assert!(render_human(&ledger).contains("gather:"));
    }

    // `resolve_arch_facts`'s wiring (#1820), on temp-dir fixtures, never the operator's `~/.lmstudio`.

    fn tiny_gguf_bytes(block_count: u32, head_count: u32, head_count_kv: u32, embedding_length: u32) -> Vec<u8> {
        fn write_string(buf: &mut Vec<u8>, s: &str) {
            buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        fn write_u32_kv(buf: &mut Vec<u8>, key: &str, v: u32) {
            write_string(buf, key);
            buf.extend_from_slice(&4u32.to_le_bytes()); // GGUF T_UINT32
            buf.extend_from_slice(&v.to_le_bytes());
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes()); // tensor_count
        buf.extend_from_slice(&5u64.to_le_bytes()); // kv_count
        write_string(&mut buf, "general.architecture");
        buf.extend_from_slice(&8u32.to_le_bytes()); // GGUF T_STRING
        write_string(&mut buf, "testarch");
        write_u32_kv(&mut buf, "testarch.block_count", block_count);
        write_u32_kv(&mut buf, "testarch.attention.head_count", head_count);
        write_u32_kv(&mut buf, "testarch.attention.head_count_kv", head_count_kv);
        write_u32_kv(&mut buf, "testarch.embedding_length", embedding_length);
        buf
    }

    fn write_fixture_config_json(dir: &std::path::Path, layers: u64, kv_heads: u64, head_dim: u64) {
        std::fs::create_dir_all(dir).unwrap();
        let body = serde_json::json!({
            "num_hidden_layers": layers,
            "num_key_value_heads": kv_heads,
            "head_dim": head_dim,
            "quantization": { "bits": 4 }
        });
        std::fs::write(dir.join("config.json"), serde_json::to_vec(&body).unwrap()).unwrap();
    }

    struct TempTestRoot(std::path::PathBuf);
    impl TempTestRoot {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("darkmux-ledger-arch-resolve-test-{}-{label}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempTestRoot(dir)
        }
    }
    impl Drop for TempTestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Why: #3508.
    #[test]
    #[serial_test::serial]
    fn a_load_is_priced_from_the_architecture_lms_ls_locates() {
        let home = tempfile::tempdir().unwrap();
        write_fixture_config_json(&home.path().join(".lmstudio/models/org/m-4bit"), 32, 8, 128);
        let prev = std::env::var_os("HOME");
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var("HOME", home.path()) };
        let rows = [serde_json::json!({"modelKey": "m", "path": "org/m-4bit", "sizeBytes": 4_000_000_000u64})];
        let arch = arch_facts_for(&rows, &["m", "absent"]).facts;
        unsafe {
            match prev {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
        assert_eq!(arch.keys().collect::<Vec<_>>(), ["m"], "only the model on disk is read");
        assert_eq!((arch["m"].total_layers, arch["m"].kv_heads, arch["m"].head_dim), (32, 8, 128));
        let catalog = [CatalogFact { model_key: "m".into(), size_bytes: Some(4_000_000_000) }];
        let est = ArchWithSizeFallback::new(arch);
        let short = est.estimate_bytes("m", 4_096, Some(&catalog)).unwrap();
        let long = est.estimate_bytes("m", 65_536, Some(&catalog)).unwrap();
        assert!(short > 4_000_000_000, "weights plus KV and margin: {short}");
        assert_eq!(long - short, 32 * 8 * 128 * 2 * 2 * (65_536 - 4_096), "the KV term grows with the context, per the architecture");
    }

    /// Why: #3514.
    #[test]
    fn lm_studio_workers_footprint_sums_phys_footprint_never_rss() {
        let w = |rss, fp| WorkerProc { pid: 1, rss_bytes: rss, footprint_bytes: fp };
        assert_eq!(workers_footprint(&[w(100, Some(24_000)), w(5, Some(1_000))]), Some(25_000));
        assert_eq!(workers_footprint(&[w(100, Some(24_000)), w(5, None)]), None, "one unreadable worker is no figure");
        assert_eq!(workers_footprint(&[]), Some(0), "no worker holds nothing");
    }

    /// Why: #3514.
    #[test]
    fn a_load_commits_its_cache_only_when_its_weights_are_gguf() {
        let root = TempTestRoot::new("commitment");
        write_fixture_config_json(&root.0.join("mlx-model"), 32, 8, 128);
        let gguf = root.0.join("gguf-model");
        std::fs::create_dir_all(&gguf).unwrap();
        std::fs::write(gguf.join("weights.gguf"), tiny_gguf_bytes(32, 32, 8, 4096)).unwrap();
        let arch = resolve_arch_facts_of(
            ["mlx-model", "gguf-model", "neither"].into_iter(),
            &ArchFactsReader::with_root(&root.0),
            &GgufFactsReader::with_root(&root.0),
        );
        assert_eq!(arch.kv_at_load.iter().collect::<Vec<_>>(), ["gguf-model"]);
        let catalog: Vec<CatalogFact> = ["mlx-model", "gguf-model", "neither"]
            .iter()
            .map(|k| CatalogFact { model_key: k.to_string(), size_bytes: Some(4_000_000_000) })
            .collect();
        let pricer = LoadPricer::new(arch);
        let at = |k: &str| pricer.figures(k, 100_000, Some(&catalog)).unwrap();
        let margin = darkmux_gestalt::DEFAULT_TRANSIENT_MARGIN_BYTES;
        assert_eq!(at("mlx-model").commitment, Some(4_000_000_000 + margin), "MLX: weights and the margin");
        assert!(at("mlx-model").potential > 4_000_000_000 + margin, "its potential carries the cache");
        assert_eq!(at("gguf-model").commitment, Some(at("gguf-model").potential), "GGUF: the cache at load");
        assert_eq!(at("neither").commitment, None, "a guess commits nothing");
    }

    #[test]
    fn resolve_arch_facts_prefers_config_json_over_gguf_when_both_present() {
        let root = TempTestRoot::new("precedence");
        let dir = root.0.join("dual-format-model");
        write_fixture_config_json(&dir, 8, 8, 64); // config.json: 8/8/64
        std::fs::write(dir.join("weights.gguf"), tiny_gguf_bytes(40, 40, 10, 5120)).unwrap(); // gguf: 40/10/128

        let residents =
            vec![ResidentInput { identifier: "darkmux:dual".into(), model_key: "dual-format-model".into(), loaded_ctx: 4096 }];
        let arch_reader = ArchFactsReader::with_root(&root.0);
        let gguf_reader = GgufFactsReader::with_root(&root.0);
        let arch = resolve_arch_facts(&residents, &arch_reader, &gguf_reader);
        let facts = arch.get("dual-format-model").expect("resolved");
        assert_eq!(facts.total_layers, 8, "config.json must win — GGUF never overrides an existing config.json");
        assert_eq!(facts.kv_heads, 8);
        assert_eq!(facts.head_dim, 64);
    }

    #[test]
    fn resolve_arch_facts_falls_to_gguf_header_when_no_config_json() {
        let root = TempTestRoot::new("gguf-fallback");
        let dir = root.0.join("gguf-only-model");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("weights.gguf"), tiny_gguf_bytes(40, 40, 10, 5120)).unwrap();

        let residents = vec![ResidentInput {
            identifier: "darkmux:gguf-only".into(),
            model_key: "gguf-only-model".into(),
            loaded_ctx: 4096,
        }];
        let arch_reader = ArchFactsReader::with_root(&root.0);
        let gguf_reader = GgufFactsReader::with_root(&root.0);
        let arch = resolve_arch_facts(&residents, &arch_reader, &gguf_reader);
        let facts = arch.get("gguf-only-model").expect("resolved via GGUF header");
        assert_eq!(facts.total_layers, 40);
        assert_eq!(facts.kv_heads, 10);
        assert_eq!(facts.head_dim, 128);
        assert_eq!(facts.full_attention_layers, 40, "dense default — no layer_types-equivalent in GGUF");
        assert_eq!(facts.kv_bytes_per_element, KV_BYTES_PER_ELEMENT_V1);
    }

    #[test]
    fn resolve_arch_facts_leaves_model_absent_when_neither_readable() {
        let root = TempTestRoot::new("neither");
        let residents = vec![ResidentInput {
            identifier: "darkmux:nowhere".into(),
            model_key: "no-such-model".into(),
            loaded_ctx: 4096,
        }];
        let arch_reader = ArchFactsReader::with_root(&root.0);
        let gguf_reader = GgufFactsReader::with_root(&root.0);
        let arch = resolve_arch_facts(&residents, &arch_reader, &gguf_reader);
        assert!(
            !arch.contains_key("no-such-model"),
            "neither reader has anything for this model — must stay absent, never guessed"
        );
    }

    /// Why: #1820.
    #[test]
    fn gguf_only_resident_prices_as_arch_not_estimated_through_compute_ledger() {
        let root = TempTestRoot::new("e2e");
        let dir = root.0.join("gguf-e2e-model");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("weights.gguf"), tiny_gguf_bytes(40, 40, 10, 5120)).unwrap();

        let residents = vec![ResidentInput {
            identifier: "darkmux:gguf-e2e".into(),
            model_key: "gguf-e2e-model".into(),
            loaded_ctx: 4096,
        }];
        let arch_reader = ArchFactsReader::with_root(&root.0);
        let gguf_reader = GgufFactsReader::with_root(&root.0);
        let arch = resolve_arch_facts(&residents, &arch_reader, &gguf_reader);

        let mut inputs = base_inputs();
        inputs.residents = residents;
        inputs.arch = arch;
        inputs.catalog =
            vec![CatalogFact { model_key: "gguf-e2e-model".into(), size_bytes: Some(9_000_000_000) }];
        let ledger = compute_ledger(inputs, 1);
        let row = ledger.models.iter().find(|m| m.model_key == "gguf-e2e-model").expect("row present");
        assert_eq!(
            row.potential_source,
            Some(PotentialSource::Arch),
            "GGUF-derived facts must price as a MEASUREMENT, not an estimate: {row:?}"
        );
        assert!(row.potential_bytes.is_some());
    }

    #[test]
    fn render_human_truncates_multibyte_identifiers_without_panic() {
        // Byte 46 falls mid-codepoint for both ids: #1286.
        let accented = format!("{}é", "a".repeat(45)); // 46 chars, 47 bytes
        let cjk = "模型".repeat(30); // 60 CJK chars, 180 bytes
        let inputs = LedgerInputs {
            residents: vec![resident(&accented, "m1", 4096), resident(&cjk, "m2", 4096)],
            pool: base_inputs().pool,
            workers: Some(Vec::new()),
            ..Default::default()
        };
        let ledger = compute_ledger(inputs, 1);
        let text = render_human(&ledger); // must not panic
        assert!(text.contains(&accented), "46-char id renders whole: {text}");
        assert!(text.contains('…'), "over-long CJK id is ellipsis-truncated");
        assert_eq!(truncate_ident(&accented, 46).chars().count(), 46);
        assert_eq!(truncate_ident(&cjk, 46).chars().count(), 46);
        assert!(truncate_ident("short", 46).chars().count() <= 46);
    }

    #[test]
    fn probe_messages_use_basename_not_home_path() {
        // Why: #1286.
        let mut messages = Vec::new();
        let got = bounded_stdout(
            "/Users/someone/private/bin/lms-does-not-exist",
            &["ps", "--json"],
            "ps",
            SYS_PROBE_BOUND,
            &mut messages,
        );
        assert!(got.is_none());
        assert_eq!(messages.len(), 1);
        let m = &messages[0];
        assert_eq!(m.severity, Severity::Error, "a probe failure is error severity (#1821)");
        assert!(!m.text.contains("/Users/"), "no home path in the served message: {}", m.text);
        assert!(m.text.contains("lms-does-not-exist"), "basename still names the binary: {}", m.text);
        assert_eq!(bin_label("/Users/x/lms"), "lms");
        assert_eq!(bin_label("vm_stat"), "vm_stat");
    }


    #[test]
    fn memory_free_exactly_at_threshold_is_not_red() {
        let mut inputs = base_inputs();
        inputs.margin_percent = Some(MARGIN_PERCENT_RED);
        let ledger = compute_ledger(inputs, 1);
        assert!(!ledger.pressure.red);
        assert_eq!(ledger.machine.state, LedgerState::Green);
    }

    #[test]
    fn per_model_current_equal_to_potential_is_materialized_green() {
        let mut inputs = base_inputs();
        inputs.budget_bytes = Some(35_000_000_000); // machine amber
        inputs.workers = Some(vec![
            WorkerProc { pid: 1, rss_bytes: JUDGE_POTENTIAL, footprint_bytes: None }, // cur == pot
            WorkerProc { pid: 2, rss_bytes: 10_000_000_000, footprint_bytes: None },
        ]);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Amber);
        let judge = ledger.models.iter().find(|m| m.model_key == "judge").unwrap();
        assert_eq!(judge.current_bytes, Some(JUDGE_POTENTIAL));
        assert_eq!(judge.state, LedgerState::Green, "materialized commitment is paid");
    }

    #[test]
    fn rank_match_tie_preserves_lms_ps_order() {
        // Equal potentials: the stable sort keeps `lms ps` order.
        let inputs = LedgerInputs {
            residents: vec![
                resident("darkmux:a", "twin", 32_768),
                resident("darkmux:b", "twin", 32_768),
            ],
            catalog: vec![CatalogFact {
                model_key: "twin".into(),
                size_bytes: Some(10_000_000_000),
            }],
            arch: BTreeMap::from([("twin".to_string(), judge_arch())]),
            pool: base_inputs().pool,
            workers: Some(vec![
                WorkerProc { pid: 1, rss_bytes: 12_000_000_000, footprint_bytes: None },
                WorkerProc { pid: 2, rss_bytes: 8_000_000_000, footprint_bytes: None },
            ]),
            ..Default::default()
        };
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.attribution, Attribution::PerProcess);
        assert_eq!(ledger.models[0].identifier, "darkmux:a");
        assert_eq!(ledger.models[0].current_bytes, Some(12_000_000_000));
        assert_eq!(ledger.models[1].current_bytes, Some(8_000_000_000));
    }

    fn parse_hint_ctx(hint: &str) -> Option<u64> {
        hint.split("at ctx ").nth(1)?.split_whitespace().next()?.parse().ok()
    }

    #[test]
    fn shrink_hint_ctx_actually_reaches_green_when_applied() {
        // Pins the hint's floor-rounding direction: a ceil would land just shy of green.
        let mut inputs = base_inputs();
        inputs.pool = inputs.pool.map(|p| PoolSnapshot { used_bytes: Some(33_000_000_000), ..p });
        inputs.budget_bytes = Some(35_000_000_000);
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Amber);
        let hint = ledger.machine.shrink_hint.as_deref().expect("amber names a shrink");
        let new_ctx = parse_hint_ctx(hint).expect("covering hint names a ctx");

        let mut applied = base_inputs();
        applied.pool = applied.pool.map(|p| PoolSnapshot { used_bytes: Some(33_000_000_000), ..p });
        applied.budget_bytes = Some(35_000_000_000);
        for r in &mut applied.residents {
            if r.model_key == "devstral" {
                r.loaded_ctx = new_ctx;
            }
        }
        let regreen = compute_ledger(applied, 1);
        assert_eq!(
            regreen.machine.state,
            LedgerState::Green,
            "the hint's ctx must reach green, not land just shy of it"
        );
    }

    #[test]
    fn amber_hint_flags_undercount_when_unpriceable_residents_exist() {
        // Why: #1286.
        let mut inputs = base_inputs();
        inputs.budget_bytes = Some(35_000_000_000); // < Σ priceable potential ⇒ amber
        inputs.residents.push(resident("mystery", "mystery-model", 8_192));
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Amber);
        assert_eq!(ledger.machine.unpriced_models, 1);
        let hint = ledger.machine.shrink_hint.as_deref().unwrap();
        let lower = hint.to_lowercase();
        assert!(
            lower.contains("unpriceable") && lower.contains("unknown"),
            "hint carries the undercount caveat: {hint}"
        );
    }


    /// phi-4's published config (40 layers, 10 kv_heads, head_dim 128, dense): #1819.
    #[test]
    fn fallback_kv_constant_matches_phi_4s_own_published_architecture() {
        let phi4_arch = ArchFacts {
            total_layers: 40,
            full_attention_layers: 40, // dense: every layer is full-attention
            kv_heads: 10,
            head_dim: 128,
            kv_bytes_per_element: 2, // fp16, the v1 default
        };
        assert_eq!(V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN, phi4_arch.kv_per_token());
        assert_eq!(V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN, 204_800);
    }

    /// Why: #1819.
    #[test]
    fn every_tier_covers_the_real_architectures_that_land_in_it() {
        let published: [(&str, u64, u32, u32, u32); 4] = [
            ("microsoft/phi-4", 9_053_136_497, 40, 10, 128),
            ("Qwen3-32B", 20 * 1024 * 1024 * 1024, 64, 8, 128),
            ("Llama-3.3-70B", 40 * 1024 * 1024 * 1024, 80, 8, 128),
            ("Mistral-Large-2-123B", 70 * 1024 * 1024 * 1024, 88, 8, 128),
        ];
        for (name, size, layers, kv_heads, head_dim) in published {
            let truth = ArchFacts {
                total_layers: layers,
                full_attention_layers: layers,
                kv_heads,
                head_dim,
                kv_bytes_per_element: 2,
            }
            .kv_per_token();
            let assumed = fallback_kv_rate_for_size(size);
            assert!(
                assumed >= truth,
                "{name}: fallback assumes {assumed} B/token but the real architecture needs {truth} — \
                 under-reserving is the one direction this estimate must never take",
            );
        }
    }

    /// Why: #1819.
    #[test]
    fn a_large_dense_gguf_is_not_priced_at_a_small_models_kv_rate() {
        let seventy_b = 40 * 1024 * 1024 * 1024;
        assert_eq!(fallback_kv_rate_for_size(seventy_b), 327_680);
        assert!(fallback_kv_rate_for_size(seventy_b) > V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN);
    }

    #[test]
    fn the_tier_table_is_total_and_monotonic() {
        let gib = 1024 * 1024 * 1024;
        assert_eq!(fallback_kv_rate_for_size(0), 204_800);
        assert_eq!(fallback_kv_rate_for_size(15 * gib), 204_800); // inclusive
        assert_eq!(fallback_kv_rate_for_size(15 * gib + 1), 327_680);
        assert_eq!(fallback_kv_rate_for_size(45 * gib), 327_680); // inclusive
        assert_eq!(fallback_kv_rate_for_size(45 * gib + 1), 409_600);
        assert_eq!(fallback_kv_rate_for_size(u64::MAX), 409_600);

        let mut prev = 0;
        for step in 0..200u64 {
            let rate = fallback_kv_rate_for_size(step * gib);
            assert!(rate >= prev, "rate fell from {prev} to {rate} at {step} GiB");
            prev = rate;
        }
    }

    /// Why: #1819.
    #[test]
    fn gguf_style_resident_falls_back_to_the_size_based_estimate() {
        let mut inputs = base_inputs();
        inputs
            .catalog
            .push(CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) });
        inputs.residents.push(resident("microsoft/phi-4", "phi-4-gguf", 8_192));

        let ledger = compute_ledger(inputs, 1);
        let phi4 = ledger.models.iter().find(|m| m.model_key == "phi-4-gguf").unwrap();
        let expected = 9_053_136_497
            + V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN * 8_192
            + darkmux_gestalt::DEFAULT_TRANSIENT_MARGIN_BYTES;
        assert_eq!(phi4.potential_bytes, Some(expected));
        assert_eq!(phi4.potential_source, Some(PotentialSource::Estimated));
        assert!(phi4.kv_per_token_bytes.is_none());
        assert!(phi4.kv_bytes_at_ctx.is_none());
    }

    /// Why: #1819 (reverting to the flat constant passed every tier test until this existed).
    #[test]
    fn a_large_estimated_resident_is_priced_at_its_tier_rate_end_to_end() {
        let seventy_b: u64 = 40 * 1024 * 1024 * 1024; // lands in the ≤45 GiB tier
        let ctx: u64 = 32_768;
        let mut inputs = base_inputs();
        inputs
            .catalog
            .push(CatalogFact { model_key: "llama-70b-gguf".into(), size_bytes: Some(seventy_b) });
        inputs.residents.push(resident("meta/llama-70b", "llama-70b-gguf", ctx));

        let ledger = compute_ledger(inputs, 1);
        let row = ledger.models.iter().find(|m| m.model_key == "llama-70b-gguf").unwrap();
        let expected = seventy_b + 327_680 * ctx + darkmux_gestalt::DEFAULT_TRANSIENT_MARGIN_BYTES;
        assert_eq!(row.potential_bytes, Some(expected));
        let flat = seventy_b + V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN * ctx + darkmux_gestalt::DEFAULT_TRANSIENT_MARGIN_BYTES;
        assert!(row.potential_bytes.unwrap() > flat);
        assert_eq!(row.potential_bytes.unwrap() - flat, (327_680 - 204_800) * ctx);
    }

    /// Why: #1819 (reverting `effective_kv_rate` to the flat constant passed until this existed).
    #[test]
    fn the_shrink_path_charges_a_large_estimated_row_its_own_tier_rate() {
        let seventy_b: u64 = 40 * 1024 * 1024 * 1024;
        let row = ModelRow {
            identifier: "meta/llama-70b".into(),
            model_key: "llama-70b-gguf".into(),
            owner: Owner::User,
            loaded_ctx: 32_768,
            weights_bytes: Some(seventy_b),
            kv_per_token_bytes: None, // estimated rows carry no per-token fact
            kv_bytes_at_ctx: None,
            potential_bytes: Some(1),
            current_bytes: None,
            state: LedgerState::Unknown,
            potential_source: Some(PotentialSource::Estimated),
            over_price_bytes: None,
            shrink_hint: None,
            server: None,
        };
        assert_eq!(effective_kv_rate(&row), 327_680);
        assert_ne!(effective_kv_rate(&row), V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN);
    }

    /// Why: #1819.
    #[test]
    fn an_estimated_row_and_an_arch_priced_row_price_the_same_weights_and_ctx_identically_up_to_the_kv_rate(
    ) {
        let ctx = 8_192u64;
        let size = 9_053_136_497u64;
        let matching_arch = ArchFacts {
            total_layers: 1,
            full_attention_layers: 1,
            kv_heads: 1,
            head_dim: (V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN / (2 * 2)) as u32, // 2×heads×dim×elem = rate
            kv_bytes_per_element: 2,
        };
        assert_eq!(matching_arch.kv_per_token(), V1_FALLBACK_KV_BYTES_PER_CTX_TOKEN, "fixture sanity");

        let mut arch_inputs = base_inputs();
        arch_inputs.residents = vec![resident("a", "same-key", ctx)];
        arch_inputs.catalog = vec![CatalogFact { model_key: "same-key".into(), size_bytes: Some(size) }];
        arch_inputs.arch = BTreeMap::from([("same-key".to_string(), matching_arch)]);
        let arch_ledger = compute_ledger(arch_inputs, 1);
        let arch_row = &arch_ledger.models[0];
        assert_eq!(arch_row.potential_source, Some(PotentialSource::Arch));

        let mut estimated_inputs = base_inputs();
        estimated_inputs.residents = vec![resident("b", "same-key", ctx)];
        estimated_inputs.catalog = vec![CatalogFact { model_key: "same-key".into(), size_bytes: Some(size) }];
        let estimated_ledger = compute_ledger(estimated_inputs, 1);
        let estimated_row = &estimated_ledger.models[0];
        assert_eq!(estimated_row.potential_source, Some(PotentialSource::Estimated));

        assert_eq!(
            arch_row.potential_bytes, estimated_row.potential_bytes,
            "same weights/ctx/kv-rate must price identically regardless of which estimator answered"
        );
    }

    #[test]
    fn arch_priced_rows_report_the_arch_source() {
        let ledger = compute_ledger(base_inputs(), 1);
        for m in &ledger.models {
            assert_eq!(
                m.potential_source,
                Some(PotentialSource::Arch),
                "{} should be arch-priced, not estimated",
                m.model_key
            );
        }
        // The wire string too: the UI's union names `"arch"`.
        let v = serde_json::to_value(&ledger).expect("serializes");
        assert_eq!(v["models"][0]["potential_source"], "arch");
    }

    /// Why: #1826.
    #[test]
    fn the_estimate_message_states_the_whole_rate_not_a_truncated_one() {
        let mut inputs = base_inputs();
        inputs
            .catalog
            .push(CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) });
        inputs.residents.push(resident("microsoft/phi-4", "phi-4-gguf", 8_192));

        let ledger = compute_ledger(inputs, 1);
        let msg = ledger
            .messages
            .iter()
            .find(|m| m.text.contains("priced by ESTIMATE"))
            .expect("estimate message");

        assert!(msg.text.contains("204.8 KB/token"), "rate was mangled: {}", msg.text);
        assert!(!msg.text.contains("a size-tiered 2 KB/token"), "truncated to one character: {}", msg.text);
    }

    /// Why: #1819, #1821.
    #[test]
    fn estimated_models_counted_separately_from_unpriced_with_its_own_message() {
        let mut inputs = base_inputs();
        inputs
            .catalog
            .push(CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) });
        inputs.residents.push(resident("microsoft/phi-4", "phi-4-gguf", 8_192));

        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.estimated_models, 1);
        assert_eq!(ledger.machine.unpriced_models, 0);
        assert!(
            ledger
                .messages
                .iter()
                .any(|m| m.severity == Severity::Info && m.text.contains("ESTIMATE") && m.text.contains("phi-4-gguf")),
            "a dedicated info-severity estimate message names the resident: {:?}",
            ledger.messages
        );
        assert!(
            !ledger.messages.iter().any(|m| m.text.contains("undercount") && m.text.contains("phi-4-gguf")),
            "an estimated resident is not an undercounted one: {:?}",
            ledger.messages
        );
    }

    /// Why: #1819.
    #[test]
    fn green_is_reachable_with_an_estimated_resident_present() {
        let mut inputs = base_inputs();
        inputs
            .catalog
            .push(CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) });
        inputs.residents.push(resident("microsoft/phi-4", "phi-4-gguf", 8_192));

        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Green);
        assert_eq!(ledger.machine.estimated_models, 1);
        assert_eq!(ledger.machine.unpriced_models, 0);
        let phi4 = ledger.models.iter().find(|m| m.model_key == "phi-4-gguf").unwrap();
        assert_eq!(phi4.state, LedgerState::Green, "an estimated row follows the machine verdict like any priced row");
    }

    /// Why: #1819.
    #[test]
    fn amber_shrink_hint_can_target_an_estimated_row_not_just_arch_priced_ones() {
        let inputs = LedgerInputs {
            residents: vec![resident("microsoft/phi-4", "phi-4-gguf", 131_072)],
            catalog: vec![CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) }],
            // `used_bytes: Some(0)` keeps the machine Amber, not Unknown.
            pool: Some(PoolSnapshot {
                capacity_bytes: 137_438_953_472,
                used_bytes: Some(0),
                available_bytes: Some(1),
                free_bytes: Some(1),
            }),
            budget_bytes: Some(34_646_682_097), // potential − 2 GB ⇒ amber
            workers: Some(Vec::new()),
            ..Default::default()
        };
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.state, LedgerState::Amber);
        assert_eq!(ledger.machine.estimated_models, 1);
        let hint = ledger.machine.shrink_hint.as_deref().expect("amber names a shrink");
        assert!(
            !hint.to_lowercase().contains("no shrinkable context"),
            "an estimated row's ctx IS shrinkable — the false claim the review caught: {hint}"
        );
        assert!(hint.contains("phi-4-gguf") && hint.contains("reload"), "names the estimated row as the target: {hint}");
        assert!(
            hint.to_lowercase().contains("estimated"),
            "the shrink hint discloses that ITS OWN saving figure rests on the same estimate: {hint}"
        );
    }

    #[test]
    fn unpriceable_resident_still_blocks_green_even_alongside_an_estimated_one() {
        let mut inputs = base_inputs();
        inputs
            .catalog
            .push(CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) });
        inputs.residents.push(resident("microsoft/phi-4", "phi-4-gguf", 8_192));
        inputs.residents.push(resident("mystery", "mystery-model", 8_192));

        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.machine.estimated_models, 1);
        assert_eq!(ledger.machine.unpriced_models, 1);
        assert_eq!(
            ledger.machine.state,
            LedgerState::Unknown,
            "a genuinely unpriceable resident blocks Green regardless of any estimated one"
        );
        let mystery = ledger.models.iter().find(|m| m.model_key == "mystery-model").unwrap();
        assert_eq!(mystery.state, LedgerState::Unknown);
        assert!(mystery.potential_source.is_none());
    }

    /// Why: #1819.
    #[test]
    fn render_human_discloses_the_estimated_count_on_the_row_and_the_machine_line() {
        let mut inputs = base_inputs();
        inputs
            .catalog
            .push(CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) });
        inputs.residents.push(resident("microsoft/phi-4", "phi-4-gguf", 8_192));
        let ledger = compute_ledger(inputs, 1);
        let text = render_human(&ledger);
        assert!(text.contains("(estimated)"), "row STATE column discloses the estimate: {text}");
        assert!(
            text.contains("1 estimated"),
            "machine-total line names the estimated count: {text}"
        );
        // Why: #1819.
        let phi4 = ledger.models.iter().find(|m| m.model_key == "phi-4-gguf").unwrap();
        let expected_potential = fmt_bytes(phi4.potential_bytes.unwrap());
        assert!(
            text.contains(&format!("~{expected_potential}")),
            "the estimated row's POTENTIAL cell carries a `~` prefix: {text}"
        );
    }

    /// Why: #1819.
    #[test]
    fn json_potential_source_is_present_for_estimated_and_absent_for_unpriceable() {
        let mut inputs = base_inputs();
        inputs
            .catalog
            .push(CatalogFact { model_key: "phi-4-gguf".into(), size_bytes: Some(9_053_136_497) });
        inputs.residents.push(resident("microsoft/phi-4", "phi-4-gguf", 8_192));
        inputs.residents.push(resident("mystery", "mystery-model", 8_192));
        let ledger = compute_ledger(inputs, 1);
        let v = serde_json::to_value(&ledger).expect("serializes");
        let models = v["models"].as_array().unwrap();
        let phi4 = models.iter().find(|m| m["model_key"] == "phi-4-gguf").unwrap();
        assert_eq!(phi4["potential_source"], "estimated");
        let mystery = models.iter().find(|m| m["model_key"] == "mystery-model").unwrap();
        assert!(
            mystery.get("potential_source").is_none(),
            "no potential at all ⇒ the field is OMITTED, not null: {mystery}"
        );
        // A literal, so a schema bump is a conscious edit.
        assert_eq!(v["schema_version"], "2.2");
        assert_eq!(v["machine"]["estimated_models"], 1);
    }

    /// Why: #1819 (a fleet peer a release behind).
    #[test]
    fn estimated_models_defaults_to_zero_on_a_pre_1819_payload_missing_the_field() {
        let pre_1819_machine = serde_json::json!({
            "potential_bytes": 24565385183u64,
            "unpriced_models": 0,
            "current_bytes": 19506757632u64,
            "state": "green"
        });
        let totals: MachineTotals =
            serde_json::from_value(pre_1819_machine).expect("a 1.0 payload missing estimated_models must still parse");
        assert_eq!(totals.estimated_models, 0, "absent field defaults to zero, never an error");
    }

    /// (#3035) A value a newer peer wrote in any ledger enum reads as
    /// `Unknown`, so the peer's whole ledger still parses.
    #[test]
    fn a_ledger_enum_value_from_a_newer_peer_reads_as_unknown() {
        fn read<T: serde::de::DeserializeOwned>() -> T {
            serde_json::from_str("\"from_the_future\"").unwrap()
        }
        assert_eq!(read::<Owner>(), Owner::Unknown);
        assert_eq!(read::<Attribution>(), Attribution::Unknown);
        assert_eq!(read::<Severity>(), Severity::Unknown);
        assert_eq!(read::<LimitSource>(), LimitSource::Unknown);
        assert_eq!(read::<PotentialSource>(), PotentialSource::Unknown);
        assert_eq!(read::<LedgerState>(), LedgerState::Unknown);
        assert_eq!(serde_json::from_str::<Owner>("\"darkmux\"").unwrap(), Owner::Darkmux, "known values still read");
    }

    #[test]
    fn failed_ps_probe_never_paints_green_nor_drops_worker_bytes_3074() {
        // Why: #3074.
        let mut inputs = base_inputs();
        inputs.residents = Vec::new();
        inputs.residents_unknown = true;
        inputs.workers =
            Some(vec![WorkerProc { pid: 1, rss_bytes: 60_000_000_000, footprint_bytes: None }]);
        inputs.pool = Some(PoolSnapshot {
            capacity_bytes: 128_000_000_000,
            used_bytes: Some(125_000_000_000),
            ..base_inputs().pool.expect("base pool")
        });
        inputs.messages = vec![LedgerMessage::error("lms ps failed".to_string())];
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.attribution, Attribution::Unavailable);
        assert_eq!(ledger.machine.current_bytes, Some(60_000_000_000));
        assert_eq!(ledger.machine.state, LedgerState::Unknown);
    }

    #[test]
    fn genuinely_empty_ps_with_workers_keeps_its_verdict_3074() {
        let mut inputs = base_inputs();
        inputs.residents = Vec::new();
        inputs.workers = Some(Vec::new());
        let ledger = compute_ledger(inputs, 1);
        assert_eq!(ledger.attribution, Attribution::PerProcess);
        assert_ne!(ledger.machine.state, LedgerState::Unknown);
    }

}
