//! (#2914) darkmux's own jobs on the machine's one utility model, run lean: a usage record and no bookends
//! (contract 2). One instance, and the wait is accepted: do not add slots or a second instance (#2915).

use anyhow::{anyhow, bail, Context, Result};
use darkmux_types::execution_id::ExecutionId;

#[derive(Debug, Clone, Copy)]
pub struct UtilityJob<'a> {
    /// Names the system prompt, the usage record's `handle` and, through `call_purpose`, its `purpose`.
    pub role_id: &'a str,
    pub message: &'a str,
    pub timeout_seconds: u32,
    pub max_tokens: u32,
    pub config_path: Option<&'a str>,
    /// A non-LM Studio base (the mock harness): no residency preflight, and the bare binding id on the wire.
    pub base_url_override: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct UtilityReply {
    pub content: String,
}

/// (#2914) The window for a binding with no `n_ctx`, disclosed on stderr when it applies, never silent (#44).
pub const UNDECLARED_UTILITY_WINDOW: u32 = 16_384;

/// Pure, so the fallback and its wording are pinned by a test (#2914).
pub(crate) fn utility_load_window(binding_id: &str, declared_n_ctx: Option<u32>, role_id: &str) -> (u32, Option<String>) {
    match declared_n_ctx {
        Some(n) => (n, None),
        None => (
            UNDECLARED_UTILITY_WINDOW,
            Some(format!(
                "darkmux: utility model `{binding_id}` declares no `n_ctx` in `internal.utility`; \
                 loading it at {UNDECLARED_UTILITY_WINDOW} for `{role_id}` as a fallback. Declare it once: \
                 `\"internal\": {{ \"utility\": {{ \"id\": \"{binding_id}\", \"n_ctx\": N }} }}`. (#2914)"
            )),
        ),
    }
}

/// Setup errors record nothing; a failed model call comes after `utility.start`, so it records
/// `utility.error` and no usage record (#2915).
pub fn run_utility_single_shot(job: &UtilityJob<'_>) -> Result<UtilityReply> {
    let Some(target) = crate::dispatch_internal::resolve_utility_target_internal(job.config_path)
        .with_context(|| format!("resolving the utility model's endpoint for `{}`", job.role_id))?
    else {
        bail!(
            "darkmux: no machine utility model is registered, and `{}` is a utility job that runs \
             only on it. Register one as `internal.utility` in ~/.darkmux/profiles.json: \
             `\"internal\": {{ \"utility\": {{ \"id\": \"<model-id>\", \"n_ctx\": <window> }} }}` \
             (a small instruct model; a 4B is ideal). `darkmux doctor` shows the binding. (#2914)",
            job.role_id
        );
    };

    let system_prompt = utility_system_prompt(job, &target)?;

    let route = utility_route(&target, job.base_url_override);
    let wire_model = utility_wire_model(route, &target, job.role_id)?;
    let call = || utility_call(route, job, &wire_model, &system_prompt);
    // (#2915) Emitted after residency: a job that failed to load never started, and must not leave a start
    // with no end.
    let job_kind = crate::usage::utility_job(crate::usage::CallKind::SingleShot, Some(job.role_id));
    let job_id = job_kind.map(crate::usage::mint_utility_job_id).unwrap_or_default();
    let started_at_ms = crate::usage::unix_ms_now();
    // (#2928) A sub-second job's durable start and end would otherwise arrive together and never draw open.
    let mut live = job_kind.and_then(|_| darkmux_flow::live::LiveSender::for_local_daemon());
    if let Some(kind) = job_kind {
        record_utility_start(job, kind, &job_id, &wire_model, started_at_ms, live.as_mut());
    }
    let send_live_end = |live: &mut Option<darkmux_flow::live::LiveSender>, ended_at_ms: u64| {
        if let (Some(tx), Some(kind)) = (live.as_mut(), job_kind) {
            let fields = serde_json::json!({
                "job": kind,
                "job_id": job_id,
                "ended_at_ms": ended_at_ms,
                "duration_ms": ended_at_ms.saturating_sub(started_at_ms),
            });
            tx.send(&live_utility_edge(&fields, "end", job.role_id, &wire_model, ended_at_ms));
        }
    };
    let reply = match call() {
        Ok(r) => r,
        Err(e) => {
            send_live_end(&mut live, crate::usage::unix_ms_now());
            if let Some(kind) = job_kind {
                record_utility_error(job.role_id, kind, &wire_model, &job_id, started_at_ms);
            }
            return Err(reword_residency_lost(e, &wire_model));
        }
    };

    // (#3207) An unmanaged endpoint's route label and `endpoints` id, so its window budget counts the job.
    let (endpoint_label, endpoint_id) = route.endpoint_facts(&wire_model);
    let mut payload = reply.usage_payload(
        crate::usage::CallKind::SingleShot,
        Some(job.role_id),
        &wire_model,
        &endpoint_label,
        endpoint_id,
    );
    if job_kind.is_some() {
        let ended_at_ms = crate::usage::unix_ms_now();
        send_live_end(&mut live, ended_at_ms);
        crate::usage::stamp_utility_end(&mut payload, &job_id, started_at_ms, ended_at_ms);
    }
    let _ = darkmux_flow::record(crate::usage::utility_usage_record(job.role_id, &wire_model, &ExecutionId::mint(), payload));

    Ok(UtilityReply { content: reply.content })
}

fn utility_system_prompt(job: &UtilityJob<'_>, target: &crate::target::UtilityTarget) -> Result<String> {
    let roles = crate::loader::load_roles().context("loading roles for a utility job")?;
    let role = roles
        .iter()
        .find(|r| r.id == job.role_id)
        .ok_or_else(|| anyhow!("role not found: {}", job.role_id))?;
    let role_prompt = crate::loader::load_role_prompt_for(role).ok_or_else(|| {
        anyhow!(
            "role '{}' has no readable .md system prompt (checked prompt_path={:?}, the conventional \
             roles dir, and the embedded table): a utility job requires one",
            job.role_id,
            role.prompt_path
        )
    })?;
    // Same assembly as the work single-shot primitive: a utility-family role gets no specialist preamble (#147).
    let system_prompt = if role.is_specialist() {
        format!("{}\n\n{}", crate::loader::load_autonomous_dispatch_preamble().trim_end(), role_prompt)
    } else {
        role_prompt
    };
    // (#316) The data boundary: the operator's identity only for a utility model that stays on this machine.
    let leaves = job.base_url_override.is_none()
        && darkmux_types::endpoint::brain_leaves_this_machine(
            target.kind,
            Some(&target.endpoint),
            &darkmux_types::config_access::default_engine(),
        );
    let system_prompt =
        if leaves { system_prompt } else { crate::dispatch::augment_prompt_with_identity(&system_prompt) };
    Ok(system_prompt)
}

fn record_utility_start(
    job: &UtilityJob<'_>,
    kind: crate::usage::UtilityJobKind,
    job_id: &str,
    wire_model: &str,
    started_at_ms: u64,
    live: Option<&mut darkmux_flow::live::LiveSender>,
) {
    let timeout_ms = u64::from(job.timeout_seconds).saturating_mul(1_000);
    let payload = crate::usage::utility_start_payload(kind, job_id, wire_model, None, timeout_ms, started_at_ms);
    if let Some(tx) = live {
        let fields = serde_json::to_value(&payload).unwrap_or_default();
        tx.send(&live_utility_edge(&fields, "start", job.role_id, wire_model, started_at_ms));
    }
    let _ = darkmux_flow::record(crate::usage::utility_marker_record(
        job.role_id,
        wire_model,
        darkmux_flow::Payload::UtilityStart(payload),
    ));
}

fn record_utility_error(
    role_id: &str,
    kind: crate::usage::UtilityJobKind,
    wire_model: &str,
    job_id: &str,
    started_at_ms: u64,
) {
    let ended_at_ms = crate::usage::unix_ms_now();
    let payload = crate::usage::utility_error_payload(kind, wire_model, job_id, started_at_ms, ended_at_ms);
    let _ = darkmux_flow::record(crate::usage::utility_marker_record(
        role_id,
        wire_model,
        darkmux_flow::Payload::UtilityError(payload),
    ));
}

fn reword_residency_lost(e: anyhow::Error, wire_model: &str) -> anyhow::Error {
    match crate::dispatch_internal::residency_lost_detail(wire_model, &format!("{e:#}")) {
        Some(msg) => e.context(msg),
        None => e,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum UtilityRoute<'a> {
    Base(&'a str),
    Managed,
    Unmanaged(&'a darkmux_types::ModelEndpoint),
}

impl UtilityRoute<'_> {
    fn endpoint_facts(&self, wire_model: &str) -> (String, Option<&str>) {
        match *self {
            UtilityRoute::Unmanaged(endpoint) => {
                (crate::target::endpoint_route_label(endpoint, wire_model), endpoint.named_id())
            }
            UtilityRoute::Base(base) => (crate::usage::lmstudio_endpoint(Some(base)), None),
            UtilityRoute::Managed => (crate::usage::lmstudio_endpoint(None), None),
        }
    }
}

/// Managed: loaded at its declared window under the `darkmux:` namespace, that id on the wire (#2240).
/// A non-LM Studio base or an unmanaged endpoint (#3207) puts the bare id on the wire.
fn utility_wire_model(route: UtilityRoute<'_>, target: &crate::target::UtilityTarget, role_id: &str) -> Result<String> {
    let binding_id = &target.id;
    if route != UtilityRoute::Managed {
        return Ok(binding_id.clone());
    }
    let (window, disclosure) = utility_load_window(binding_id, target.n_ctx, role_id);
    if let Some(line) = disclosure {
        eprintln!("{line}");
    }
    let source = if target.n_ctx.is_some() {
        crate::dispatch_internal::WindowSource::UtilityBinding
    } else {
        crate::dispatch_internal::WindowSource::UtilityFallback
    };
    // A utility job holds no lease of its own, and the standing binding is never unloaded to make room.
    let _hold = crate::dispatch_internal::ensure_model_loaded_at_ctx_from(
        &crate::dispatch_internal::utility_residency_pm(binding_id, window),
        source,
    )
    .with_context(|| format!("loading the utility model `{binding_id}` for `{role_id}`"))?;
    Ok(crate::dispatch_internal::compactor_wire_model_id(binding_id))
}

/// The same low-variance setting the work single-shot primitive uses.
const UTILITY_TEMPERATURE: f32 = 0.2;

/// Message assembly is the same on both routes (contract 6).
fn utility_call(
    route: UtilityRoute<'_>,
    job: &UtilityJob<'_>,
    wire_model: &str,
    system_prompt: &str,
) -> Result<crate::single_shot::SingleShotReply> {
    match route {
        UtilityRoute::Unmanaged(endpoint) => {
            crate::single_shot::single_shot_chat_hosted(&crate::single_shot::HostedSingleShotRequest {
                endpoint,
                model: wire_model,
                system: system_prompt,
                user: job.message,
                max_tokens: job.max_tokens,
                timeout_seconds: job.timeout_seconds,
                temperature: Some(UTILITY_TEMPERATURE),
            })
        }
        UtilityRoute::Base(_) | UtilityRoute::Managed => {
            crate::single_shot::single_shot_chat(&crate::single_shot::SingleShotRequest {
                base_url: job.base_url_override,
                model: wire_model,
                system: system_prompt,
                user: job.message,
                temperature: UTILITY_TEMPERATURE,
                max_tokens: job.max_tokens,
                timeout_seconds: job.timeout_seconds,
            })
        }
    }
}

/// An explicit base URL (the mock harness) wins; else the binding's endpoint decides.
fn utility_route<'a>(target: &'a crate::target::UtilityTarget, base_url_override: Option<&'a str>) -> UtilityRoute<'a> {
    match base_url_override {
        Some(base) => UtilityRoute::Base(base),
        None if target.is_managed() => UtilityRoute::Managed,
        None => UtilityRoute::Unmanaged(&target.endpoint),
    }
}

/// (#2928) No session: routing serves none.
fn live_utility_edge(
    fields: &serde_json::Value,
    event: &str,
    role_id: &str,
    model: &str,
    at_ms: u64,
) -> darkmux_flow::live::LiveSample {
    let mut s = darkmux_flow::live::LiveSample::new(
        darkmux_flow::live::LiveKind::Utility,
        at_ms,
        darkmux_types::config_access::live_sample_ms(),
    );
    s.role = Some(role_id.to_string());
    s.model = Some(model.to_string()).filter(|m| !m.is_empty());
    if let Some(map) = fields.as_object() {
        s.fields = map.clone();
    }
    s.fields.insert("event".into(), serde_json::json!(event));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_utility_edge_names_the_job_and_the_event() {
        let start = crate::usage::utility_start_payload(crate::usage::UtilityJobKind::RadioRouting, "j-9", "u4b", None, 30_000, 1_000);
        let s = live_utility_edge(&serde_json::to_value(&start).unwrap(), "start", "radio-router", "u4b", 1_000);
        assert_eq!(s.kind, darkmux_flow::live::LiveKind::Utility);
        assert_eq!((s.fields["event"].as_str(), s.fields["job"].as_str(), s.fields["job_id"].as_str()), (Some("start"), Some("radio_routing"), Some("j-9")));
        assert_eq!(s.session_id, None, "routing serves no execution");
        assert_eq!((s.role.as_deref(), s.model.as_deref(), s.at_ms), (Some("radio-router"), Some("u4b"), 1_000));
        let bytes = s.to_bytes().unwrap();
        assert!(darkmux_flow::live::LiveSample::from_datagram(&bytes).is_some(), "the daemon accepts it");
    }

    #[test]
    fn utility_load_window_declares_the_fallback() {
        assert_eq!(utility_load_window("util-4b", Some(120_000), "radio-router"), (120_000, None));
        let (window, disclosure) = utility_load_window("darkmux:util-4b", None, "radio-router");
        assert_eq!(window, UNDECLARED_UTILITY_WINDOW);
        let text = disclosure.expect("an undeclared window is disclosed");
        assert!(text.contains("darkmux:util-4b") && text.contains("16384") && text.contains("radio-router"), "{text}");
        assert!(text.contains("n_ctx") && text.contains("internal.utility"), "names the fix: {text}");
    }
}
