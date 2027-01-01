//! What one dispatch ran with, as it ran, for a lab run's manifest. Why: #3395, #1257.

use darkmux_flow::payload::{DispatchStartPayload, KilledBy};
use darkmux_types::LoadedModel;

/// The bounds, the prompt's hash and the role are `dispatch.start`'s own, never resolved a second time.
#[derive(Debug, Clone, Default)]
pub struct DispatchRecord {
    pub start: DispatchStartPayload,
    pub request: CallRequest,
    pub models: Vec<ModelWindow>,
    /// As the runtime was told; `None` on a path with no compaction.
    pub compaction: Option<crate::dispatch::CompactionDispatchArgs>,
    /// The context size that starts a compaction: the earlier of the threshold and the ratio of the window.
    pub compaction_trigger: Option<u32>,
    /// The engine darkmux manages that served the model; `None` for an endpoint it only calls.
    pub engine: Option<darkmux_types::ManagedBackend>,
    /// The flags of the server darkmux started for the model; `None` when it started none.
    pub engine_args: Option<Vec<String>>,
    /// The model in the server darkmux started; `None` when it started none. Why: #1257.
    pub served: Option<darkmux_profiles::engine::model_folder::ServedModel>,
    pub killed_by: Option<KilledBy>,
    /// Of the policy the sandbox was started with; `None` for a call with no sandbox. Why: #3312.
    pub network: Option<NetworkReached>,
}

/// What the model's sandbox could reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkReached {
    /// This machine, and through it the model's endpoint.
    ModelEndpoint,
    Open,
}

impl NetworkReached {
    pub(crate) fn of(network: darkmux_sandbox::Network) -> Option<Self> {
        match network {
            darkmux_sandbox::Network::ThisHost => Some(Self::ModelEndpoint),
            darkmux_sandbox::Network::Default => Some(Self::Open),
            darkmux_sandbox::Network::None => None,
        }
    }

    /// As a run's manifest and a bundle write it.
    pub fn word(self) -> &'static str {
        match self {
            Self::ModelEndpoint => "model-endpoint",
            Self::Open => "open",
        }
    }
}

/// What a call's body asked for. A field is `None` when the body carried none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CallRequest {
    /// `false` when nothing said what was sent (a runtime from before trajectory 1.3).
    pub known: bool,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<String>,
    pub reasoning_checkpoint_interval: Option<u64>,
    pub generation_checkpoint_interval: Option<u64>,
    pub max_stall_recoveries: Option<u64>,
    /// `continues` or `restarts`. Why: #3833.
    pub assistant_prefill: Option<String>,
    /// The budget of one whole call; only a single-shot call has one.
    pub timeout_seconds: Option<u32>,
}

impl CallRequest {
    /// From the one body a single-shot call sent, whichever dialect it speaks.
    pub(crate) fn in_body(body: &serde_json::Value) -> Self {
        let cap = ["max_completion_tokens", "max_tokens"].iter().find_map(|k| body.get(*k)?.as_u64());
        CallRequest {
            known: true,
            max_tokens: cap,
            temperature: body.get("temperature").and_then(|t| t.as_f64()).map(|t| t as f32),
            reasoning_effort: body.get("reasoning_effort").and_then(|e| e.as_str()).map(str::to_string),
            ..Self::default()
        }
    }

    /// The runtime sends no `reasoning_effort`.
    pub(crate) fn of_runtime(start: Option<&darkmux_trajectory::DispatchStart>) -> Self {
        let Some(r) = start.and_then(|s| s.request.as_ref()) else { return Self::default() };
        CallRequest {
            known: true,
            max_tokens: Some(r.max_tokens_per_call),
            temperature: r.temperature,
            reasoning_effort: None,
            reasoning_checkpoint_interval: Some(r.reasoning_checkpoint_interval),
            generation_checkpoint_interval: Some(r.generation_checkpoint_interval),
            max_stall_recoveries: r.max_stall_recoveries,
            assistant_prefill: r.assistant_prefill.clone(),
            timeout_seconds: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSeat {
    Primary,
    Compactor,
    #[serde(other)]
    Unknown,
}

/// Who says the window is this size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowFrom {
    /// The engine reported it for the instance it served.
    Engine,
    /// The profile declared it, and darkmux planned the run by it.
    Profile,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelWindow {
    pub seat: ModelSeat,
    pub model: String,
    pub n_ctx: Option<u64>,
    pub from: WindowFrom,
}

impl ModelWindow {
    /// The engine's own figure for the instance named `model`, else what the profile declared. Why: #1257.
    pub(crate) fn of(seat: ModelSeat, model: &str, declared: Option<u32>, loaded: &[LoadedModel]) -> Self {
        let reported = loaded.iter().find(|m| m.identifier == model && m.context > 0).map(|m| m.context);
        ModelWindow {
            seat,
            model: model.to_string(),
            n_ctx: reported.or(declared.map(u64::from)),
            from: if reported.is_some() { WindowFrom::Engine } else { WindowFrom::Profile },
        }
    }
}

/// The dispatch's brain, then its compactor when it has one.
pub(crate) fn windows(model: &str, compaction: &crate::dispatch::CompactionDispatchArgs, loaded: &[LoadedModel]) -> Vec<ModelWindow> {
    let primary = ModelWindow::of(ModelSeat::Primary, model, compaction.context_window, loaded);
    let compactor = compaction
        .compactor_model
        .as_deref()
        .map(|id| ModelWindow::of(ModelSeat::Compactor, id, compaction.compactor_context_window, loaded));
    std::iter::once(primary).chain(compactor).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::CompactionDispatchArgs;

    fn loaded(identifier: &str, context: u64) -> LoadedModel {
        LoadedModel { identifier: identifier.into(), model: "m".into(), status: "idle".into(), size: "1 GB".into(), context, queued: None }
    }

    /// The engine may hold a larger instance than the profile asks for. Why: #1257.
    #[test]
    fn a_window_is_the_engines_figure_before_the_profiles() {
        let args = CompactionDispatchArgs {
            context_window: Some(8192),
            compactor_model: Some("darkmux:small".into()),
            compactor_context_window: Some(4096),
            ..Default::default()
        };
        let got = windows("darkmux:big", &args, &[loaded("big", 1), loaded("darkmux:big", 131072)]);
        assert_eq!(
            got,
            vec![
                ModelWindow { seat: ModelSeat::Primary, model: "darkmux:big".into(), n_ctx: Some(131072), from: WindowFrom::Engine },
                ModelWindow { seat: ModelSeat::Compactor, model: "darkmux:small".into(), n_ctx: Some(4096), from: WindowFrom::Profile },
            ]
        );
        let none = windows("m", &CompactionDispatchArgs::default(), &[loaded("m", 0)]);
        assert_eq!(none, vec![ModelWindow { seat: ModelSeat::Primary, model: "m".into(), n_ctx: None, from: WindowFrom::Profile }]);
    }

    #[test]
    fn a_calls_request_is_read_from_the_body_it_sent() {
        let hosted = CallRequest::in_body(&serde_json::json!({"max_completion_tokens": 16384, "reasoning_effort": "high", "messages": []}));
        assert_eq!((hosted.known, hosted.max_tokens, hosted.temperature), (true, Some(16384), None));
        assert_eq!(hosted.reasoning_effort.as_deref(), Some("high"));
        let local = CallRequest::in_body(&serde_json::json!({"max_tokens": 4096, "temperature": 0.2}));
        assert_eq!((local.max_tokens, local.temperature, local.reasoning_effort), (Some(4096), Some(0.2), None));
    }

    #[test]
    fn an_older_runtime_says_nothing_about_its_requests() {
        assert!(!CallRequest::of_runtime(None).known);
        assert!(!CallRequest::of_runtime(Some(&Default::default())).known);
        let request = darkmux_trajectory::RequestSettings {
            max_tokens_per_call: 32000,
            reasoning_checkpoint_interval: 1000,
            generation_checkpoint_interval: 4000,
            temperature: Some(0.2),
            max_stall_recoveries: Some(3),
            assistant_prefill: Some("restarts".into()),
        };
        let now = CallRequest::of_runtime(Some(&darkmux_trajectory::DispatchStart { request: Some(request), ..Default::default() }));
        assert_eq!((now.known, now.max_tokens, now.temperature, now.reasoning_checkpoint_interval), (true, Some(32000), Some(0.2), Some(1000)));
        assert_eq!((now.generation_checkpoint_interval, now.max_stall_recoveries, now.assistant_prefill.as_deref()), (Some(4000), Some(3), Some("restarts")));
    }
}
