//! Step-kind registry: a `Step`'s `kind` id resolves here at scheduling time, through an owned registry value.
//! Tiering rules: `step_kinds/CLAUDE.md`. Why: #1230, #1352.

// `pub(crate)` so tests replay the real `dispatch_opts_for` reconstruction. Why: #2480.
pub(crate) mod builtins;
mod deliver_github_review;
mod mods_gate;
pub mod patterns;
mod records_gather;
mod registry;
mod types;

#[cfg(test)]
mod liveness_conformance;
#[cfg(test)]
mod usage_conformance;
#[cfg(test)]
mod endpoint_conformance;

pub use builtins::{
    parse_failed_verifiers, resolve_local_seat, DispatchInternalStepKind,
    DispatchMapStepKind, DispatchSingleShotStepKind, MapItemResult,
    ProceduralNoopStepKind, ProceduralShellStepKind, RawDispatchOutcome,
};
pub use deliver_github_review::{
    register_deliver_kind, render_github_review, DeliverGithubReviewStepKind, DeliverOutcome,
    DeliverScope, GatedMod, GithubReviewComment, GithubReviewPayload, DELIVER_GITHUB_REVIEW_KIND,
};
/// (#1748) The seam that lets `absence_backstop` reach `rule_id_of` without a second copy.
pub(crate) use deliver_github_review::rule_id_of;
pub use mods_gate::{register_mods_gate_kind, ModsGateStepKind, MODS_GATE_KIND};
pub use records_gather::{
    register_records_gather_kind, GatherOutput, RecordsGatherStepKind, RECORDS_GATHER_KIND,
    RECORDS_GATHER_OUTPUT_KIND, SCANNED_CRAWL_PLAN_KIND, SCANNED_DISPATCH_UNIT_KIND,
    SCANNED_PLAN_SITES_KIND, UNIT_RESULT_THERMAL_STOP,
};
pub use registry::StepKindRegistry;
pub use types::{
    ArtifactBus, CwdPolicy, EndpointSlot, MapDispatchOverride, OverrideDispatchCall, Port, PortKind, SeatClaim,
    StepKind, StepOutcome, StepRunCtx, WaveSignal,
};
/// Re-exported so callers outside this crate need no direct `darkmux-gestalt` dependency (#1230).
pub use darkmux_gestalt::{Facts, FixedEstimator, FootprintEstimator, Placement};
