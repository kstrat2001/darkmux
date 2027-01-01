//! What a run ran with, written to its manifest when it ran, so `lab submit` reads the run and never this machine
//! or today's profile. Why: #3395, #1257, #3320.

use darkmux_crew::dispatch_record::{CallRequest, DispatchRecord, ModelSeat, WindowFrom};
use darkmux_flow::payload::{lenient, DispatchRoleInputs, RuntimeBounds};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Every field is absent when the run had no such thing or nothing said what it was.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RanWith {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelRan>,
    /// The flow record's own block: each limit with the tier that set it. Absent on a single call, which has none.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub limits: Option<RuntimeBounds>,
    /// What every request body carried.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestSent>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionRan>,
    /// The engine darkmux manages that served the model; absent for an endpoint it only calls.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub engine: Option<darkmux_types::ManagedBackend>,
    /// The flags of the server darkmux started. They can hold a path, so they are judged before they are shared.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub engine_args: Option<Vec<String>>,
    /// The model in the server darkmux started. Its folder is a path, so no bundle carries it. Why: #1257.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub served: Option<darkmux_profiles::engine::model_folder::ServedModel>,
    /// Of the whole system prompt as sent.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub system_sha256: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub role: Option<DispatchRoleInputs>,
    /// Kept, so an older darkmux rewriting the manifest never drops a newer field.
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRan {
    pub seat: ModelSeat,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u64>,
    /// Present with `n_ctx`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx_from: Option<WindowFrom>,
}

/// An absent field was not in the request body.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RequestSent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_checkpoint_interval: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_checkpoint_interval: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_stall_recoveries: Option<u64>,
    /// How a cut-off turn was handed back: `continues` or `restarts`. Why: #3833.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_prefill: Option<String>,
    /// Of one whole call; only a single call has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CompactionRan {
    /// The context size that started a compaction: the earlier of the two settings below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_ratio: Option<f64>,
    /// `narrative` or `structured-slot`.
    pub strategy: String,
    /// The run stops after this many; absent is no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bail_after: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions_sha256: Option<String>,
}

impl RanWith {
    pub fn of(r: &DispatchRecord) -> Self {
        RanWith {
            models: r.models.iter().map(ModelRan::of).collect(),
            limits: r.start.bounds.clone(),
            request: RequestSent::of(&r.request),
            compaction: r.compaction.as_ref().map(|c| CompactionRan::of(c, r.compaction_trigger)),
            engine: r.engine,
            engine_args: r.engine_args.clone(),
            served: r.served.clone(),
            system_sha256: r.start.system_sha256.clone(),
            role: r.start.role.clone(),
            extras: Map::new(),
        }
    }

    pub fn n_ctx_of(&self, seat: ModelSeat) -> Option<u64> {
        self.models.iter().find(|m| m.seat == seat)?.n_ctx
    }
}

impl ModelRan {
    fn of(m: &darkmux_crew::dispatch_record::ModelWindow) -> Self {
        ModelRan { seat: m.seat, model: m.model.clone(), n_ctx: m.n_ctx, n_ctx_from: m.n_ctx.map(|_| m.from) }
    }
}

impl RequestSent {
    fn of(r: &CallRequest) -> Option<Self> {
        r.known.then(|| RequestSent {
            max_tokens: r.max_tokens,
            temperature: r.temperature.map(as_written),
            reasoning_effort: r.reasoning_effort.clone(),
            reasoning_checkpoint_interval: r.reasoning_checkpoint_interval,
            generation_checkpoint_interval: r.generation_checkpoint_interval,
            max_stall_recoveries: r.max_stall_recoveries,
            assistant_prefill: r.assistant_prefill.clone(),
            timeout_seconds: r.timeout_seconds,
        })
    }
}

impl CompactionRan {
    fn of(c: &darkmux_crew::dispatch::CompactionDispatchArgs, trigger_tokens: Option<u32>) -> Self {
        let strategy = c.strategy.unwrap_or(darkmux_types::CompactionStrategy::Narrative);
        CompactionRan {
            trigger_tokens,
            threshold_tokens: c.threshold_tokens,
            threshold_ratio: c.threshold_ratio.map(as_written),
            strategy: serde_json::to_value(strategy).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default(),
            bail_after: c.bail_after_compactions,
            custom_instructions_sha256: c.custom_instructions.as_ref().map(|t| darkmux_types::sha256::hex(t.as_bytes())),
        }
    }
}

/// 0.2, not 0.20000000298: the number as its setting is written.
fn as_written(n: f32) -> f64 {
    n.to_string().parse().unwrap_or(f64::from(n))
}

/// The machine a run ran on. An absent field was not read, never guessed.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RunHardware {
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub chip: Option<String>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub ram_gb: Option<u64>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub accelerator: Option<String>,
    /// Physical cores by the OS's own cluster name, fastest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_cores: Vec<CpuCores>,
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub gpu_cores: Option<u32>,
    /// As the machine reports it (`Mac16,5`).
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(flatten)]
    pub extras: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuCores {
    pub cluster: String,
    pub cores: u32,
}

impl RunHardware {
    pub fn of(platform: &dyn darkmux_platform::Platform) -> Self {
        let config = platform.machine_config();
        RunHardware {
            chip: platform.cpu_brand(),
            ram_gb: platform.ram_as_sold_gb(),
            accelerator: platform.gpu_api().map(str::to_string),
            cpu_cores: config.cpu_clusters.into_iter().map(|(cluster, cores)| CpuCores { cluster, cores }).collect(),
            gpu_cores: config.gpu_cores,
            model_id: config.model_id,
            extras: Map::new(),
        }
    }
}

#[cfg(test)]
#[path = "ran_with_tests.rs"]
pub(crate) mod tests;
