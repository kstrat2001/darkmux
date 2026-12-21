//! The model-lifecycle planning core: facts in, [`Plan`] out. Only [`ports`] and [`mock`] may do I/O or read the
//! clock or the environment, which a test in [`room`] checks. Why: #1274.

pub mod desired;
pub mod estimator;
pub mod facts;
pub mod load_check;
pub mod mock;
pub mod ownership;
pub mod plan;
pub mod planner;
pub mod ports;
pub mod residency;
pub mod room;
pub mod waves;

pub use desired::{ingest, DesiredEntry, Placement, Quarantined, QuarantineReason};
pub use estimator::{
    ArchEstimator, ArchFacts, FixedEstimator, FootprintEstimator, V1Estimator,
    DEFAULT_TRANSIENT_MARGIN_BYTES,
};
pub use facts::{Budget, CallerIntent, CatalogFact, Facts, PoolFact, PoolId, Pools, ResidentFact};
pub use ownership::{
    bare_model_key, ctx_sufficient, is_darkmux_owned, is_own_instance, namespaced_identifier, DARKMUX_NAMESPACE,
};
pub use plan::{
    Action, EvictionOrder, ForeignTargetError, OwnedTarget, Plan, PlannedAction,
    Precondition, Reason, Warning,
};
pub use planner::{plan_acquire, plan_release, AcquireOpts, AcquireScope};
pub use load_check::{check_context_limit, load_verified, refuse_beyond_limit};
pub use ports::{Deadline, HostError, LoadReport, ModelArch, ModelHost, ProbeError, ResourceProbe};
pub use residency::{decide_residency, ResidencyDecision};
pub use room::{plan_room, PlanRoom};
pub use waves::{
    plan_waves, wave_schedule_to_exec_mode, ExecMode, ForceParallelRefused, WaveMode, WaveRefusal,
    WaveSchedule,
};
