//! Tier 1 step kinds (#1352): generic and config-driven. Check here for new CONFIG before writing a new `StepKind`.
//! Each reads `Step.config` through one typed struct (`crate::step_config`), so a missing or mistyped key is an `Err`.

use super::types::{
    CwdPolicy, MapDispatchOverride, OverrideDispatchCall, Port, SeatClaim, StepKind, StepOutcome, StepRunCtx,
};
use crate::dispatch_budget::DispatchBudget;
use crate::step_output::labels;
use crate::step_config::{
    load, load_checked, ConfigKind, DispatchInternalConfig, MapConfig, ModelCallConfig, NoopConfig,
    MapSource, ShellConfig, SingleShotConfig,
};
use crate::types::{Step, Task};
use darkmux_flow::payload::{DispatchEndPayload, DispatchStartPayload, ResultClass, StepResultPayload};
use darkmux_trajectory::FailedExec;
use darkmux_types::execution_id::ExecutionId;
use darkmux_types::session_id::{SessionId, SessionScope};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::sync::Mutex;

/// (#3112) The placeholder a step's `message` names its dispatch's workspace with.
pub const WORKSPACE_ROOT_PLACEHOLDER: &str = "${WORKSPACE_ROOT}";

/// `message` with the placeholder replaced as a `kind` sandbox's model names `workdir` (#3654: never its host path).
/// With no workdir yet the placeholder is left for the dispatch (`dispatch_internal::prompt_file_text`).
pub(crate) fn expand_workspace_root(
    message: &str,
    kind: Option<darkmux_sandbox::BackendKind>,
    workdir: Option<&std::path::Path>,
) -> String {
    match workdir {
        Some(w) if message.contains(WORKSPACE_ROOT_PLACEHOLDER) => {
            message.replace(WORKSPACE_ROOT_PLACEHOLDER, crate::mission_config::workspace_paths::model_root(kind, w))
        }
        _ => message.to_string(),
    }
}

/// The exit code and stdout, without the envelope's file list: the flow stream carries counts, never paths. Why: #3236.
pub(crate) fn dispatch_exit_text(step_id: &str, exit_code: i32, stdout: &str) -> String {
    format!(
        "step `{step_id}` dispatch.internal: dispatch exited {exit_code} — {}",
        crate::workspace_changes::without_file_list(stdout.trim())
    )
}

/// (#3654) Every dependency output but the grow source's, a host artifact a model must never be sent.
/// (#3236) Envelopes reach the model without their workspace file list.
fn model_inputs(step: &Step, input: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let source = step.config.get(crate::mission_config::grow::GROWN_FROM_KEY).and_then(|g| g.get("task")).and_then(|t| t.as_str());
    input
        .iter()
        .filter(|(dep, _)| Some(dep.as_str()) != source)
        .map(|(k, v)| (k.clone(), crate::workspace_changes::without_file_list(v).into_owned()))
        .collect()
}

fn compose_message(base: &str, input: &BTreeMap<String, String>) -> String {
    if input.is_empty() {
        return base.to_string();
    }
    let mut composed = String::new();
    for (dep_id, output) in input {
        composed.push_str(&format!("--- output of step `{dep_id}` ---\n{output}\n\n"));
    }
    composed.push_str(base);
    composed
}

/// (#2570) The one derivation of a local step's wire identifier, shared by both kinds' `seat()` and `run`.
/// Hosted steps never call it: the bare `model` is the wire value. Collapse with `managed_wire_model`: #2537.
fn local_dispatch_wire_model_id(call: &ModelCallConfig) -> String {
    call.identifier.clone().unwrap_or_else(|| darkmux_gestalt::namespaced_identifier(&call.model, None))
}

fn step_wire_model(call: &ModelCallConfig, is_hosted: bool) -> String {
    if is_hosted {
        call.model.clone()
    } else {
        local_dispatch_wire_model_id(call)
    }
}

/// (#2570, #2240) A namespaced identifier with no instance fails instead of JIT-loading; this hint says why.
fn with_residency_lost_hint(wire_model: &str, e: anyhow::Error) -> anyhow::Error {
    let detail = format!("{e:#}");
    match crate::dispatch_internal::residency_lost_detail(wire_model, &detail) {
        Some(msg) => e.context(msg),
        None => e,
    }
}

/// (#2394) Best-effort seat classification, not the dispatch's strict preflight. `LocalModelUnresolved` is loud
/// because such a seat gets no #1487 residency lease (#1509).
pub fn resolve_local_seat(
    role_id: &str,
    profile_name: Option<&str>,
    config_path: Option<&str>,
    seat: &str,
) -> SeatClaim {
    match resolve_local_placement_inner(role_id, profile_name, config_path, seat) {
        Ok(placement) => SeatClaim::LocalModel(placement),
        Err(PlacementMiss::Unmanaged(slot)) => SeatClaim::UnmanagedEndpoint(slot),
        Err(PlacementMiss::ResolutionFailed(reason)) => SeatClaim::LocalModelUnresolved { reason },
    }
}

enum PlacementMiss {
    Unmanaged(crate::step_kinds::EndpointSlot),
    ResolutionFailed(String),
}

fn resolve_local_placement_inner(
    role_id: &str,
    profile_name: Option<&str>,
    config_path: Option<&str>,
    seat: &str,
) -> std::result::Result<darkmux_gestalt::Placement, PlacementMiss> {
    // (#2329) `role_profiles` before `default_profile`, read live like the dispatch does.
    let mapped = crate::target::role_profile_binding(Some(role_id), profile_name);
    resolve_local_placement_inner_with(role_id, profile_name, mapped, config_path, seat)
}

fn resolve_local_placement_inner_with(
    role_id: &str,
    profile_name: Option<&str>,
    mapped: Option<String>,
    config_path: Option<&str>,
    seat: &str,
) -> std::result::Result<darkmux_gestalt::Placement, PlacementMiss> {
    use PlacementMiss::ResolutionFailed;

    let loaded = darkmux_profiles::profiles::load_registry(config_path)
        .map_err(|e| ResolutionFailed(format!("profile registry: {e}")))?;
    let roles = crate::loader::load_roles().map_err(|e| ResolutionFailed(format!("loading roles: {e}")))?;
    let role = roles
        .iter()
        .find(|r| r.id == role_id)
        .ok_or_else(|| ResolutionFailed(format!("role `{role_id}` not found")))?;
    // (#2902) The one resolver the dispatch routes on: #2329's precedence and #2914's utility set-aside.
    let target = crate::target::resolve_in(&loaded.registry, role, profile_name, mapped, false)
        .and_then(|r| r.require(role_id, profile_name, &loaded.path))
        .map_err(|e| ResolutionFailed(format!("{e:#}")))?;
    // Exhaustive on the kind: a new kind is a compile error here. Why: #2902.
    match target.kind {
        // (#3448, #3453) The dispatch starts this server itself, so there is no LM Studio residency to plan.
        darkmux_types::EndpointKind::Managed(
            darkmux_types::ManagedBackend::Tensorfold | darkmux_types::ManagedBackend::Flint,
        ) => {
            return Err(PlacementMiss::Unmanaged(crate::step_kinds::EndpointSlot::of(&target.endpoint)))
        }
        darkmux_types::EndpointKind::Managed(_) => {}
        darkmux_types::EndpointKind::Unmanaged => {
            return Err(PlacementMiss::Unmanaged(crate::step_kinds::EndpointSlot::of(&target.endpoint)))
        }
    }
    let pm = &target.model;
    let min_ctx = pm.require_n_ctx().map_err(|e| ResolutionFailed(format!("{e:#}")))?;
    let identifier = darkmux_gestalt::namespaced_identifier(&pm.id, pm.identifier.as_deref());
    Ok(darkmux_gestalt::Placement {
        model_key: pm.id.clone(),
        identifier,
        min_ctx,
        seat: seat.to_string(),
    })
}

fn step_endpoint(call: &ModelCallConfig) -> Result<Option<darkmux_types::ModelEndpoint>> {
    crate::target::step_unmanaged_endpoint(call.endpoint.as_ref(), call.config_path.as_deref())
}

/// (#3035) A MANAGED `config.endpoint`: the local arm still carries its limits.
fn step_managed_endpoint(call: &ModelCallConfig) -> Result<Option<darkmux_types::ModelEndpoint>> {
    crate::target::step_managed_endpoint(call.endpoint.as_ref(), call.config_path.as_deref())
}

fn hosted_single_shot_reply(
    step: &Step,
    req: &crate::single_shot::HostedSingleShotRequest<'_>,
    endpoint_label: Option<&str>,
    session: &SessionId,
    budget_caller: &crate::budget::BudgetCaller<'_>,
    ctx: Option<&StepRunCtx>,
    flow_records: &mut Vec<darkmux_flow::FlowRecord>,
) -> Result<crate::single_shot::SingleShotReply> {
    // Both budgets before the network, never after; nothing is clamped. Why: #2902.
    crate::budget::admit_endpoint(req.endpoint, budget_caller)?;
    let dispatch_bucket =
        std::sync::Mutex::new(DispatchBudget::for_endpoint(req.endpoint).map_err(|e| anyhow::anyhow!(e))?);
    let budget = dispatch_bucket.lock().unwrap_or_else(|p| p.into_inner()).budget();

    let reply = match crate::single_shot::single_shot_chat_hosted(req) {
        Ok(reply) => reply,
        Err(e) => {
            charge_failed_hosted_step_call(
                &e,
                req,
                &dispatch_bucket,
                budget_caller,
                ctx,
                (&step.id, endpoint_label.unwrap_or_default()),
            );
            return Err(e).with_context(|| format!("step `{}` dispatch.single_shot (hosted)", step.id));
        }
    };
    crate::budget::settle_dispatch_live(
        &dispatch_bucket,
        crate::budget::conservative_hosted_spend(reply.counts.total_tokens(), req.max_tokens, &req.body()?),
        &step.id,
        budget_caller,
    );

    // (#1412) Hosted spend surfaced like `dispatch_unmanaged`'s totals.
    flow_records.push(darkmux_flow::FlowRecord {
        source: Some(darkmux_flow::FlowSource::Scheduler),
        model: Some(req.model.to_string()),
        ..darkmux_flow::FlowRecord::for_session_with(
            session,
            darkmux_flow::Level::Info,
            darkmux_flow::Category::Work,
            darkmux_flow::Stage::Dispatch,
            darkmux_flow::Payload::StepResult(hosted_single_shot_step_payload(
                &step.id,
                budget,
                req.max_tokens,
                req.max_tokens,
                &reply,
            )),
            step.id.clone(),
        )
    });
    Ok(reply)
}

/// (#3035) A local step on a MANAGED endpoint answers to its window gate, then the dispatch cap.
#[allow(clippy::too_many_arguments)]
fn local_single_shot_reply(
    step: &Step,
    managed_endpoint: Option<&darkmux_types::ModelEndpoint>,
    call: &ModelCallConfig,
    wire_model: &str,
    system: &str,
    user: &str,
    (max_tokens, timeout_seconds): (u32, u32),
    caller: &crate::budget::BudgetCaller<'_>,
) -> Result<crate::single_shot::SingleShotReply> {
    use crate::single_shot::{single_shot_chat, SingleShotRequest};
    let local_cap = match managed_endpoint {
        Some(ep) => {
            crate::budget::admit_endpoint(ep, caller)?;
            let bucket = Mutex::new(DispatchBudget::for_endpoint(ep).map_err(|e| anyhow::anyhow!(e))?);
            Some(bucket)
        }
        None => None,
    };
    let req = SingleShotRequest {
        base_url: None,
        model: wire_model,
        system,
        user,
        temperature: call.temperature(),
        max_tokens,
        timeout_seconds,
    };
    let reply = single_shot_chat(&req)
        .map_err(|e| with_residency_lost_hint(wire_model, e))
        .with_context(|| format!("step `{}` dispatch.single_shot (local)", step.id))?;
    if let Some(bucket) = &local_cap {
        crate::budget::settle_dispatch_live(
            bucket,
            crate::budget::conservative_spend(reply.counts.total_tokens(), max_tokens, &format!("{system}{user}")),
            &step.id,
            caller,
        );
    }
    Ok(reply)
}

struct LocalLimits<'a> {
    endpoint: &'a darkmux_types::ModelEndpoint,
    bucket: &'a Mutex<DispatchBudget>,
    label: &'a str,
    caller: &'a crate::budget::BudgetCaller<'a>,
}

impl<'a> LocalLimits<'a> {
    fn of(
        endpoint: Option<&'a darkmux_types::ModelEndpoint>,
        bucket: Option<&'a Mutex<DispatchBudget>>,
        label: &'a str,
        caller: &'a crate::budget::BudgetCaller<'a>,
    ) -> Option<Self> {
        endpoint.zip(bucket).map(|(endpoint, bucket)| Self { endpoint, bucket, label, caller })
    }
}

fn item_cap_bucket(endpoint: Option<&darkmux_types::ModelEndpoint>) -> Result<Option<Mutex<DispatchBudget>>> {
    endpoint
        .map(|ep| DispatchBudget::for_endpoint(ep).map(Mutex::new).map_err(|e| anyhow::anyhow!(e)))
        .transpose()
}

/// Best-effort: any parse miss is empty, so a soft signal never fires a false alarm.
pub fn parse_failed_verifiers(envelope_stdout: &str) -> Vec<FailedExec> {
    let as_json = |s: &str| serde_json::from_str::<serde_json::Value>(s.trim()).ok();
    let Some(v) = as_json(envelope_stdout).or_else(|| {
        envelope_stdout
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .and_then(as_json)
    }) else {
        return Vec::new();
    };
    v.get("failed_tool_invocations")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| serde_json::from_value::<FailedExec>(e.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// `dispatch.internal`: a full agentic dispatch. Assignment comes from the Task first, then `Step.config` (#1341).
/// A non-zero exit is an `Err`, unless `preserve_dispatch_result` (#1509) keeps it as data for the CLI.
pub struct DispatchInternalStepKind;

/// (#1509) The CLI's `DispatchResult` shape, the output when `preserve_dispatch_result` is set.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RawDispatchOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<ExecutionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<std::path::PathBuf>,
}

/// (#2480) A free function, so a unit test reaches every field of this hop without Docker or a model.
pub(crate) fn dispatch_opts_for(
    step: &Step,
    task: &Task,
    input: &BTreeMap<String, String>,
    ctx: &StepRunCtx,
) -> Result<crate::dispatch::DispatchOpts> {
    use crate::dispatch::{CompactionDispatchArgs, DispatchOpts};

    let cfg: DispatchInternalConfig = load(step, ConfigKind::DispatchInternal)?;
    let role_id = task.role_id.clone().or(cfg.role_id).ok_or_else(|| {
        anyhow!("step `{}`: `dispatch.internal` requires task.role_id or config.role_id", step.id)
    })?;
    let timeout_seconds = cfg.timeout_seconds.map_or(3600, |c| c.saturating_u32());
    let profile_name = task.profile_name.clone().or(cfg.profile_name);
    let image = task.image.clone().or(cfg.image);
    let config_path = cfg.config_path;
    let workdir = task.workdir.clone().or_else(|| cfg.workdir.map(std::path::PathBuf::from));
    // The one read of `runtime.sandbox` for this step: the message and the dispatch use the same backend.
    let sandbox = darkmux_sandbox::selection();
    let kind = sandbox.as_ref().ok().map(|s| s.kind);
    let base = expand_workspace_root(cfg.message.as_deref().unwrap_or_default(), kind, workdir.as_deref());
    let message = compose_message(&base, &model_inputs(step, input));
    // The step's own `phase_id` wins, else the Task's, so a config-launched dispatch keeps its mission. Why: #2323.
    let phase_id = cfg.phase_id.or_else(|| (!task.phase_id.is_empty()).then(|| task.phase_id.clone()));
    let session = match cfg.session_id {
        Some(session) => session,
        None => ctx.session(&DispatchInternalStepKind, step)?,
    };
    let skip_preflight = cfg.skip_preflight.is_some_and(|f| f.0);
    let json = cfg.json.is_none_or(|f| f.0);
    let max_completion_tokens = cfg.max_completion_tokens.and_then(|c| c.as_u32());
    let resume_from = cfg.resume_from.map(std::path::PathBuf::from);
    // (#2295) Brief refs resolve and append here, the one point every producer converges on, so a missing key
    // fails the step before the ack gate and any container work.
    let brief_refs = cfg.brief_refs.unwrap_or_default();
    let (message, brief_refs) = crate::brief_refs::append_to_brief(
        &message,
        &brief_refs,
        &crate::brief_refs::StoreDirs::resolved(),
        kind,
    )
    .with_context(|| format!("step `{}`: resolving the brief's records", step.id))?;

    let opts = DispatchOpts {
        declared_runtimes: Default::default(),
        model_endpoint_only: false,
        // (#3461) Unset keeps the default read-only `.git`.
        workdir_git_writable: cfg.workdir_git_writable.is_some_and(|f| f.0),
        finding_sites: None,
        // (#2914) Work never runs on the utility model.
        allow_utility_model: false,
        remote_origin: None,
        live_channel: true,
        brief_refs,
        // (#3074) Unset mounts read-write.
        workspace_read_only: cfg.workspace_read_only.is_some_and(|f| f.0),
        record_context: None,
        role_id,
        message,
        session,
        timeout_seconds,
        skip_preflight,
        json,
        workdir,
        phase_id,
        machine: None,
        wait: true,
        compaction: CompactionDispatchArgs::default(),
        profile_name,
        config_path,
        force_container: false,
        max_completion_tokens,
        image,
        sandbox: Some(sandbox),
        model_base_url_override: None,
        // (#1483) So the tailer's live records attribute to this seat when a producer named the session.
        step_id: Some(step.id.clone()),
        project_role_commit: cfg.project_role_commit,
        system_prompt_override: None,
        lab_inputs: None,
        resume_from,
        host_out: None,
        max_turns_override: None,
        // (#2480) Hardcoding `None` here made `--timeout` a no-op for `darkmux dispatch`.
        timeout_override_seconds: cfg.timeout_override_seconds.and_then(|c| c.as_u32()),
    };
    Ok(opts)
}

fn failed_verifier_records(stdout: &str, step: &Step, ctx: &StepRunCtx) -> Vec<darkmux_flow::FlowRecord> {
    let failed = parse_failed_verifiers(stdout);
    if failed.is_empty() {
        return Vec::new();
    }
    vec![darkmux_flow::FlowRecord {
        source: Some(darkmux_flow::FlowSource::Scheduler),
        ..darkmux_flow::FlowRecord::for_session_with(
            &SessionId::task(ctx.run_id().clone(), &step.task_id),
            darkmux_flow::Level::Warn,
            darkmux_flow::Category::Work,
            darkmux_flow::Stage::Dispatch,
            darkmux_flow::Payload::StepResult(StepResultPayload {
                count: Some(failed.len() as u64),
                failed_verifiers: Some(failed),
                ..StepResultPayload::new(&step.id, "dispatch.internal")
            }),
            step.id.clone(),
        )
    }]
}

/// (#3505) For a `preserve_dispatch_result` caller, a refusal's code is kept for the run to read back.
fn dispatch_step_error(e: anyhow::Error, step: &Step, session: &SessionId, preserve_dispatch_result: bool) -> anyhow::Error {
    if preserve_dispatch_result {
        crate::engine_dispatch::stash_refusal(session, &e);
    }
    crate::dispatch_internal::with_step_context(e, || format!("step `{}` dispatch.internal", step.id))
}

impl StepKind for DispatchInternalStepKind {
    /// (#2312) Untyped: satisfies only a consumer asking for [`labels::TEXT`].
    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 1] = [Port::data(labels::TEXT)];
        &PORTS
    }

    fn id(&self) -> &'static str {
        ConfigKind::DispatchInternal.id()
    }

    fn display_name(&self) -> &'static str {
        "Dispatch"
    }

    fn run(&self, step: &Step, task: &Task, input: &BTreeMap<String, String>, ctx: &StepRunCtx) -> Result<StepOutcome> {
        use crate::dispatch::dispatch;

        let cfg: DispatchInternalConfig = load(step, ConfigKind::DispatchInternal)?;
        let parse_verifiers = cfg.parse_verifiers.is_some_and(|f| f.0);
        let preserve_dispatch_result = cfg.preserve_dispatch_result.is_some_and(|f| f.0);
        let opts = dispatch_opts_for(step, task, input, ctx)?;
        let session = opts.session.clone();
        let result = dispatch(opts).map_err(|e| dispatch_step_error(e, step, &session, preserve_dispatch_result))?;

        // (#1509) A non-zero exit is data for the crew-of-one, not a step failure.
        if preserve_dispatch_result {
            let payload = RawDispatchOutcome {
                exit_code: result.exit_code,
                stdout: result.stdout,
                stderr: result.stderr,
                session_id: result.session_id,
                execution_id: result.execution,
                out_dir: result.out_dir,
            };
            let output = serde_json::to_string(&payload)
                .context("serializing RawDispatchOutcome for preserve_dispatch_result")?;
            return Ok(StepOutcome { output, flow_records: Vec::new(), degraded: None });
        }

        if result.exit_code != 0 {
            anyhow::bail!("{}", dispatch_exit_text(&step.id, result.exit_code, &result.stdout));
        }

        let flow_records = if parse_verifiers { failed_verifier_records(&result.stdout, step, ctx) } else { Vec::new() };
        Ok(StepOutcome {
            output: result.stdout,
            flow_records,
            degraded: None,
        })
    }

    /// (#2394) Without a `role_id` there is nothing to resolve: claim `LocalModelUnresolved` before `run` fails.
    fn seat(
        &self,
        step: &Step,
        task: &Task,
        _input: &std::collections::BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        let cfg: DispatchInternalConfig = match load(step, ConfigKind::DispatchInternal) {
            Ok(cfg) => cfg,
            Err(e) => return SeatClaim::LocalModelUnresolved { reason: format!("{e:#}") },
        };
        let Some(role_id) = task.role_id.clone().or(cfg.role_id) else {
            return SeatClaim::LocalModelUnresolved {
                reason: "no role_id on the task or in step config".to_string(),
            };
        };
        let profile_name = task.profile_name.clone().or(cfg.profile_name);
        let config_path = cfg.config_path;
        // A gestalt seat label, not a flow session id: exempt from the #1436 hyphen convention.
        resolve_local_seat(&role_id, profile_name.as_deref(), config_path.as_deref(), &format!("step:{}", step.id))
    }

    /// (#2614) The scheduler-hoisted half of the resume gate: the bare-hosted refusal runs FIRST, then the
    /// workdir-independent content check. The mount-mode half stays in `dispatch_internal::dispatch`.
    fn resume_precheck(
        &self,
        step: &Step,
        task: &Task,
        input: &std::collections::BTreeMap<String, String>,
        ctx: &StepRunCtx,
    ) -> Result<()> {
        let cfg: DispatchInternalConfig = load(step, ConfigKind::DispatchInternal)?;
        if cfg.resume_from.is_none() {
            return Ok(());
        }
        let opts = dispatch_opts_for(step, task, input, ctx)
            .with_context(|| format!("step `{}` dispatch.internal", step.id))?;
        let Some(resume_from) = opts.resume_from.clone() else {
            return Ok(());
        };
        crate::dispatch_internal::refuse_resume_on_bare_hosted_path(&opts)?;
        crate::dispatch_internal::validate_resume_checkpoint_content(&resume_from, &opts.role_id)?;
        Ok(())
    }
}

/// `dispatch.single_shot`: one container-free chat-completions call, hosted when `config.endpoint` is set. The hosted
/// arm passes the endpoint's window and the dispatch cap before the call; local is never metered (#1412, #2902).
pub struct DispatchSingleShotStepKind;

/// (#1444) A pure function so its token block is testable. Unreported fields are `null`, never a fabricated `0`.
fn hosted_single_shot_step_payload(
    step_id: &str,
    budget: Option<u64>,
    max_tokens_requested: u32,
    max_tokens_sent: u32,
    reply: &crate::single_shot::SingleShotReply,
) -> StepResultPayload {
    let counts = &reply.counts;
    StepResultPayload {
        // (#2902) Contract 8: the wire keeps the key v3.13.0 shipped.
        tokens_per_dispatch: budget,
        max_tokens_requested: Some(u64::from(max_tokens_requested)),
        max_tokens_sent: Some(u64::from(max_tokens_sent)),
        prompt_tokens: counts.prompt,
        completion_tokens: counts.completion,
        total_tokens: counts.total_tokens(),
        reasoning_tokens: counts.reasoning,
        cached_tokens: counts.cached,
        ..StepResultPayload::new(step_id, "dispatch.single_shot")
    }
}

/// The contract 2 bookends of one role execution a Tier 1 kind runs, keyed on the task session.
/// The savings hero reads `payload.endpoint` only here; it is absent for a local call.
struct ExecutionBookends<'a> {
    kind: &'static str,
    session: &'a SessionId,
    execution: &'a ExecutionId,
    step: &'a Step,
    model: &'a str,
    endpoint_label: Option<&'a str>,
    /// (#3125) The step's session emitter publishes its beat: the `dispatch.start` promises it.
    beats: bool,
}

impl ExecutionBookends<'_> {
    fn record(&self, level: darkmux_flow::Level, payload: darkmux_flow::Payload) -> darkmux_flow::FlowRecord {
        darkmux_flow::FlowRecord {
            source: Some(darkmux_flow::FlowSource::Scheduler),
            model: Some(self.model.to_string()),
            ..darkmux_flow::FlowRecord::for_execution_with(
                self.session,
                self.execution,
                level,
                darkmux_flow::Category::Work,
                darkmux_flow::Stage::Dispatch,
                payload,
                self.step.id.clone(),
            )
        }
    }

    fn start_payload(&self, item_index: Option<u64>) -> DispatchStartPayload {
        DispatchStartPayload {
            step_id: Some(self.step.id.clone()),
            kind: Some(self.kind.to_string()),
            item_index,
            endpoint: self.endpoint_label.map(str::to_string),
            beats: self.beats,
            ..Default::default()
        }
    }

    fn end_payload(&self, total_turns: u64) -> DispatchEndPayload {
        self.stamp(DispatchEndPayload::new(total_turns))
    }

    fn stamp(&self, payload: DispatchEndPayload) -> DispatchEndPayload {
        DispatchEndPayload {
            step_id: Some(self.step.id.clone()),
            kind: Some(self.kind.to_string()),
            endpoint: self.endpoint_label.map(str::to_string),
            ..payload
        }
    }

    /// Dropping the guard without `close` (a `?`, a panic) writes a `dispatch.error` saying `abort_message`.
    fn open<'c>(&self, ctx: Option<&'c StepRunCtx>, item_index: Option<u64>, abort_message: &str) -> StepBookend<'c> {
        let abort = DispatchEndPayload {
            item_index,
            result_class: Some(ResultClass::Error),
            error: Some(abort_message.to_string()),
            ..self.end_payload(0)
        };
        StepBookend::new(
            ctx,
            self.record(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchStart(self.start_payload(item_index))),
            self.record(darkmux_flow::Level::Error, darkmux_flow::Payload::DispatchError(abort)),
        )
    }
}

/// (#2925) A call the endpoint may have processed is counted and charged like a reply with no usage;
/// any other failure spends nothing.
fn charge_failed_hosted_step_call(
    err: &anyhow::Error,
    req: &crate::single_shot::HostedSingleShotRequest<'_>,
    bucket: &Mutex<DispatchBudget>,
    caller: &crate::budget::BudgetCaller<'_>,
    ctx: Option<&StepRunCtx>,
    step_and_endpoint: (&str, &str),
) {
    if !crate::dispatch_internal::call_may_have_spent(err) {
        return;
    }
    let (step_id, endpoint_label) = step_and_endpoint;
    let usage = crate::dispatch::build_telemetry_record(
        darkmux_flow::Level::Info,
        darkmux_flow::FlowSource::Tokens,
        step_id,
        caller.session,
        caller.execution,
        Some(req.model),
        None,
        darkmux_flow::Payload::TelemetryTokens(crate::usage::usage_payload(
            &crate::usage::CallFacts {
                call_kind: crate::usage::CallKind::SingleShot,
                role_id: None,
                requested_model: req.model,
                reported_model: None,
                endpoint: endpoint_label,
                endpoint_id: req.endpoint.named_id(),
            },
            &darkmux_trajectory::UsageCounts::default(),
        )),
    );
    match ctx {
        Some(c) => c.emit(usage),
        None => {
            let _ = darkmux_flow::record(usage);
        }
    }
    if let Ok(body) = req.body() {
        crate::budget::settle_dispatch_live(
            bucket,
            crate::dispatch_internal::unanswered_hosted_spend(err, req.max_tokens, &body),
            step_id,
            caller,
        );
    }
}

impl StepKind for DispatchSingleShotStepKind {
    fn id(&self) -> &'static str {
        ConfigKind::DispatchSingleShot.id()
    }

    fn display_name(&self) -> &'static str {
        "Dispatch (single-shot)"
    }

    /// (#1979) Task-scoped on purpose: sibling seats in one task share the key, so their tokens join to their endpoint.
    fn session_scope(&self) -> SessionScope {
        SessionScope::Task
    }


    /// (#2394) The local arm claims `LocalModel` only with `model` and `n_ctx` stamped; a bare hand-written step
    /// claims `LocalModelUnresolved`, since it really runs unleased.
    fn seat(
        &self,
        step: &Step,
        _task: &Task,
        _input: &BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        // (#2902) An UNMANAGED endpoint is the hosted track; an unresolvable one keeps the hosted claim and `run` refuses it.
        let cfg: SingleShotConfig = match load(step, ConfigKind::DispatchSingleShot) {
            Ok(cfg) => cfg,
            Err(e) => return SeatClaim::LocalModelUnresolved { reason: format!("{e:#}") },
        };
        let call = &cfg.call;
        match step_endpoint(call) {
            Ok(None) => {}
            Ok(Some(ep)) => return SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::of(&ep)),
            Err(_) => return SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::unresolved()),
        }
        let Some(min_ctx) = call.n_ctx.and_then(|n| n.as_u32()) else {
            return SeatClaim::LocalModelUnresolved {
                reason: format!("local model `{}` has no usable config.n_ctx", call.model),
            };
        };
        SeatClaim::LocalModel(darkmux_gestalt::Placement {
            model_key: call.model_key.clone().unwrap_or_else(|| call.model.clone()),
            identifier: local_dispatch_wire_model_id(call),
            min_ctx,
            seat: format!("step:{}", step.id),
        })
    }

    fn run(&self, step: &Step, task: &Task, input: &BTreeMap<String, String>, ctx: &StepRunCtx) -> Result<StepOutcome> {
        self.run_single_shot(step, task, input, ctx)
    }
}

impl DispatchSingleShotStepKind {
    fn run_single_shot(
        &self,
        step: &Step,
        task: &Task,
        input: &BTreeMap<String, String>,
        run_ctx: &StepRunCtx,
    ) -> Result<StepOutcome> {
        use crate::single_shot::HostedSingleShotRequest;
        let ctx = run_ctx.live();
        let session = &run_ctx.session(self, step)?;
        let execution = &ExecutionId::mint();

        let cfg: SingleShotConfig = load(step, ConfigKind::DispatchSingleShot)?;
        let call = &cfg.call;
        // (#2570) The wire identifier, computed once so the records and the call never disagree.
        let endpoint = step_endpoint(call).with_context(|| format!("step `{}`: config.endpoint", step.id))?;
        let managed_endpoint =
            step_managed_endpoint(call).with_context(|| format!("step `{}`: config.endpoint", step.id))?;
        let is_hosted = endpoint.is_some();
        let wire_model = step_wire_model(call, is_hosted);
        let system = call.system.as_deref().unwrap_or("");
        let user = compose_message(cfg.user.as_deref().unwrap_or_default(), &model_inputs(step, input));
        let max_tokens = call.max_tokens.map_or(4096, |c| c.saturating_u32());
        let timeout_seconds = call.timeout_seconds.map_or(120, |c| c.saturating_u32());

        // (#2344) Contract 2 bookends, opened before any model work and closed on every exit via `StepBookend`'s Drop.
        let endpoint_label: Option<String> =
            endpoint.as_ref().map(|ep| crate::target::endpoint_route_label(ep, wire_model.as_ref()));
        // (#3125) Spawned BEFORE the start record, so the record can promise a beat that really published.
        let mut session_emitter =
            darkmux_flow::session_presence::spawn_session_emitter(session, None, Some(wire_model.to_string()));
        let records = ExecutionBookends {
            kind: "dispatch.single_shot",
            session,
            execution,
            step,
            model: wire_model.as_ref(),
            endpoint_label: endpoint_label.as_deref(),
            beats: darkmux_flow::session_presence::beats(session_emitter.as_ref()),
        };
        let mut bookend = records.open(ctx, None, "dispatch.single_shot terminated before completion (early return or panic)");

        // (#2344) Session heartbeat on the task session; `SessionEmitter::drop` removes the key on a `?` or panic.

        let mut flow_records = Vec::new();

        let call_started = std::time::Instant::now();
        let budget_caller = crate::budget::BudgetCaller {
            session,
            execution,
            role_id: None,
            model: Some(wire_model.as_ref()),
            phase_id: Some(&task.phase_id),
            profiles_file: call.config_path.as_deref(),
        };
        // (#3121) A failed call's terminal names its own error, not the guard's "early return or panic".
        let attempt = match &endpoint {
            Some(endpoint) => hosted_single_shot_reply(
                step,
                &HostedSingleShotRequest {
                    endpoint,
                    model: wire_model.as_ref(),
                    system,
                    user: &user,
                    max_tokens,
                    timeout_seconds,
                    temperature: None,
                },
                endpoint_label.as_deref(),
                session,
                &budget_caller,
                ctx,
                &mut flow_records,
            ),
            None => local_single_shot_reply(
                step,
                managed_endpoint.as_ref(),
                call,
                wire_model.as_ref(),
                system,
                &user,
                (max_tokens, timeout_seconds),
                &budget_caller,
            ),
        };
        let reply = match attempt {
            Ok(reply) => reply,
            Err(e) => {
                if let Some(em) = session_emitter.take() {
                    em.stop();
                }
                bookend.fail(&e, call_started.elapsed().as_millis() as u64);
                return Err(e);
            }
        };

        // (#2902) The one usage record for this call, under the same handle, session and mission as the bookends.
        let usage_endpoint =
            endpoint_label.clone().unwrap_or_else(|| crate::usage::lmstudio_endpoint(None));
        let usage_record = crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Tokens,
            &step.id,
            session,
            execution,
            Some(wire_model.as_ref()),
            None,
            // (#2914) A step runs no role: the call's `purpose` comes from its kind alone.
            darkmux_flow::Payload::TelemetryTokens(reply.usage_payload(
                crate::usage::CallKind::SingleShot,
                None,
                wire_model.as_ref(),
                &usage_endpoint,
                endpoint.as_ref().or(managed_endpoint.as_ref()).and_then(|ep| ep.named_id()),
            )),
        );
        match ctx {
            Some(c) => c.emit(usage_record),
            None => flow_records.push(usage_record),
        }

        // (#2344) Stop the heartbeat before the terminal record, as `dispatch.map` and the container path do.
        if let Some(em) = session_emitter.take() {
            em.stop();
        }
        let wall_ms = call_started.elapsed().as_millis() as u64;
        close_answered_single_shot(&mut bookend, &records, &reply, max_tokens, &step.id, wall_ms).map(|()| StepOutcome {
            output: reply.content,
            flow_records,
            degraded: None,
        })
    }
}

/// (#3445) `dispatch.complete`, unless it stopped at `max_tokens` with no answer, which fails the step naming
/// the cap. The usage record stands either way.
fn close_answered_single_shot(
    bookend: &mut StepBookend<'_>,
    records: &ExecutionBookends<'_>,
    reply: &crate::single_shot::SingleShotReply,
    max_tokens: u32,
    step_id: &str,
    wall_ms: u64,
) -> Result<()> {
    if reply.hit_cap_with_no_answer() {
        let e = crate::dispatch_internal::cap_hit_error(
            max_tokens,
            reply.counts.completion,
            &format!("set `max_tokens` in step `{step_id}`'s config"),
        );
        bookend.fail(&e, wall_ms);
        return Err(e);
    }
    bookend.close(records.record(
        darkmux_flow::Level::Info,
        darkmux_flow::Payload::DispatchComplete(records.stamp(crate::dispatch_internal::single_call_complete(
            &crate::dispatch_envelope::DirectTokens::of(&reply.counts),
            wall_ms,
            reply.content.len() as u64,
        ))),
    ));
    Ok(())
}

// ─── dispatch.map (#1442) ───────────────────────────────────────────────

// (#3035) Each hosted map item gets its own `DispatchBudget`; a whole-run budget is the endpoint's `limits.window`.


/// (#1442) One item's outcome in the step's output array; `ok == false` is an isolated failure the loop continued past.
/// `served_model` is hosted-only (`None` locally, never the request echoed back); `wall_ms` sums every attempt.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct MapItemResult {
    pub index: usize,
    pub ok: bool,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    /// (#1530) The split `tokensOffMeter()` classifies by; `None` when a provider reports only a total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    /// (#1444) Summed per field across attempts; `None` when the provider never named it, never a zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    #[serde(default)]
    pub wall_ms: u64,
    /// (#1605) `retry_on_error` attempts consumed, loud on purpose so a recovered item reads differently.
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub retried: u32,
    /// (#3445) The last attempt stopped at the cap with no answer. Read by the terminal, never in the output.
    #[serde(skip)]
    pub stopped_at_cap: bool,
    /// Failed while the run was being stopped: counted as stopped, never as its own failure; never in the output.
    #[serde(skip)]
    pub cut_by_stop: bool,
}

impl MapItemResult {
    /// Read as the item ends, so an item that failed before any stop keeps reading as failed.
    fn ended(self) -> Self {
        Self { cut_by_stop: !self.ok && crate::step_stop::is_stopped(), ..self }
    }
}

fn u32_is_zero(n: &u32) -> bool {
    *n == 0
}

/// A JSON-string item substitutes verbatim (no quotes); any other value as its compact serialization.
fn map_item_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// (#2310, #2339) Only an exact `{"system": <string>, "item": <value>}` object overrides `system` for its item,
/// so a collection item that merely contains those keys is never hijacked.
fn item_system_and_payload(item: &serde_json::Value) -> (Option<&str>, &serde_json::Value) {
    match item.as_object() {
        Some(obj) if obj.len() == 2 => match (obj.get("system").and_then(|v| v.as_str()), obj.get("item")) {
            (Some(system), Some(payload)) => (Some(system), payload),
            _ => (None, item),
        },
        _ => (None, item),
    }
}

/// Precedence: `config.collection`, then `collection_input`, then a non-first step's predecessor (#2310), then
/// a lone input. Every typo-shaped source is a loud `Err`, never a silent empty (#1442, #1418).
fn resolve_map_collection(
    step: &Step,
    task: &Task,
    input: &BTreeMap<String, String>,
) -> Result<Vec<serde_json::Value>> {
    let source: MapSource = load(step, ConfigKind::DispatchMap)?;
    if let Some(items) = source.collection {
        return Ok(items);
    }
    let present_keys = || {
        if input.is_empty() {
            "none".to_string()
        } else {
            input.keys().cloned().collect::<Vec<_>>().join(", ")
        }
    };
    let predecessor_source: Option<&String> = task
        .step_ids
        .iter()
        .position(|id| id == &step.id)
        .filter(|&i| i > 0)
        .and_then(|i| task.step_ids.get(i - 1))
        .and_then(|prev_id| input.get(prev_id));
    let source: Option<&String> = match source.collection_input.as_deref() {
        Some(key) => match input.get(key) {
            Some(s) => Some(s),
            None => bail!(
                "step `{}`: `dispatch.map` config.collection_input names `{key}`, which is \
                 not among this step's dependency inputs (present: {})",
                step.id,
                present_keys()
            ),
        },
        None if predecessor_source.is_some() => predecessor_source,
        None if input.len() == 1 => input.values().next(),
        None if input.len() > 1 => bail!(
            "step `{}`: `dispatch.map` has two or more dependency inputs ({}) and no \
             config.collection_input — name which input carries the collection",
            step.id,
            present_keys()
        ),
        None => None,
    };
    let Some(source) = source else {
        return Ok(Vec::new());
    };
    let source = source.trim();
    if source.is_empty() {
        return Ok(Vec::new());
    }
    let val: serde_json::Value = serde_json::from_str(source).with_context(|| {
        format!("step `{}`: `dispatch.map` collection input is not valid JSON", step.id)
    })?;
    match val {
        serde_json::Value::Array(items) => Ok(items),
        _ => bail!(
            "step `{}`: `dispatch.map` collection input must be a JSON array",
            step.id
        ),
    }
}

/// (#1442) `dispatch.map`: one single-shot per item of a runtime collection, Tier 1 (#1352). A failed item is isolated,
/// retries are opt-in (`retry_on_empty`, `retry_on_error` #1605), a stop ends the map, and `user_template` sees only `{item}`.
pub struct DispatchMapStepKind;

impl DispatchMapStepKind {
    fn seat_without_config(step: &Step, task: &Task, input: &BTreeMap<String, String>, cause: &anyhow::Error) -> SeatClaim {
        match resolve_map_collection(step, task, input) {
            Ok(items) if items.is_empty() => SeatClaim::NoModel,
            Ok(_) => SeatClaim::LocalModelUnresolved { reason: format!("{cause:#}") },
            Err(e) => SeatClaim::LocalModelUnresolved { reason: format!("collection: {e:#}") },
        }
    }

    /// Field-aligned with `dispatch.single_shot`'s hosted "step result" record.
    fn item_record(session: &SessionId, execution: &ExecutionId, step: &Step, model: &str, unmanaged: bool, res: &MapItemResult) -> darkmux_flow::FlowRecord {
        darkmux_flow::FlowRecord {
            source: Some(darkmux_flow::FlowSource::Scheduler),
            model: Some(model.to_string()),
            ..darkmux_flow::FlowRecord::for_execution_with(
                session,
                execution,
                if res.ok { darkmux_flow::Level::Info } else { darkmux_flow::Level::Warn },
                darkmux_flow::Category::Work,
                darkmux_flow::Stage::Dispatch,
                darkmux_flow::Payload::StepResult(StepResultPayload {
                    index: Some(res.index as u64),
                    ok: Some(res.ok),
                    unmanaged: Some(unmanaged),
                    total_tokens: res.total_tokens,
                    served_model: res.served_model.clone(),
                    wall_ms: Some(res.wall_ms),
                    error: res.error.clone(),
                    ..StepResultPayload::new(&step.id, "dispatch.map")
                }),
                step.id.clone(),
            )
        }
    }

    fn item_terminal(records: &ExecutionBookends<'_>, res: &MapItemResult) -> darkmux_flow::FlowRecord {
        let tokens = crate::dispatch_envelope::DirectTokens {
            prompt_tokens: res.prompt_tokens,
            completion_tokens: res.completion_tokens,
            total_tokens: res.total_tokens,
            reasoning_tokens: res.reasoning_tokens,
            cached_tokens: res.cached_tokens,
        };
        // (#3445) A reply that stopped at the cap is a failed execution that still took its turn and spent its counts.
        let replied = crate::dispatch_internal::single_call_complete(&tokens, res.wall_ms, res.content.chars().count() as u64);
        let base = if res.ok {
            replied
        } else if res.stopped_at_cap {
            DispatchEndPayload { exit_code: None, ..replied }
        } else {
            DispatchEndPayload { wall_ms: Some(res.wall_ms), ..DispatchEndPayload::new(0) }
        };
        let payload = DispatchEndPayload {
            item_index: Some(res.index as u64),
            result_class: Some(if res.ok { ResultClass::Ok } else { ResultClass::Error }),
            error: res.error.clone(),
            ..records.stamp(base)
        };
        if res.ok {
            records.record(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchComplete(payload))
        } else {
            records.record(darkmux_flow::Level::Error, darkmux_flow::Payload::DispatchError(payload))
        }
    }

    /// (#1442) The one step-level aggregate, SUMMED, for the mission graph's max-fold token meter.
    /// Items a stop cut off or kept from starting count as neither ok nor failed.
    fn aggregate_record(
        session: &SessionId,
        step: &Step,
        model: &str,
        unmanaged: bool,
        results: &[MapItemResult],
        items_in: usize,
    ) -> darkmux_flow::FlowRecord {
        let ok_count = results.iter().filter(|r| r.ok).count();
        let failed_count = results.iter().filter(|r| !r.ok && !r.cut_by_stop).count();
        let total_tokens: u64 = results.iter().filter_map(|r| r.total_tokens).sum();
        let total_wall_ms: u64 = results.iter().map(|r| r.wall_ms).sum();
        darkmux_flow::FlowRecord {
            source: Some(darkmux_flow::FlowSource::Scheduler),
            model: Some(model.to_string()),
            ..darkmux_flow::FlowRecord::for_session_with(
                session,
                if failed_count == 0 { darkmux_flow::Level::Info } else { darkmux_flow::Level::Warn },
                darkmux_flow::Category::Work,
                darkmux_flow::Stage::Dispatch,
                darkmux_flow::Payload::StepResult(StepResultPayload {
                    items_in: Some(items_in as u64),
                    ok_count: Some(ok_count as u64),
                    failed_count: Some(failed_count as u64),
                    unmanaged: Some(unmanaged),
                    total_tokens: Some(total_tokens),
                    total_wall_ms: Some(total_wall_ms),
                    ..StepResultPayload::new(&step.id, "dispatch.map")
                }),
                step.id.clone(),
            )
        }
    }

    fn short_circuit_record(session: &SessionId, step: &Step) -> darkmux_flow::FlowRecord {
        darkmux_flow::FlowRecord {
            source: Some(darkmux_flow::FlowSource::Scheduler),
            model: load::<MapConfig>(step, ConfigKind::DispatchMap).ok().map(|cfg| cfg.call.model),
            ..darkmux_flow::FlowRecord::for_session_with(
                session,
                darkmux_flow::Level::Info,
                darkmux_flow::Category::Work,
                darkmux_flow::Stage::Dispatch,
                darkmux_flow::Payload::StepResult(StepResultPayload {
                    items_in: Some(0),
                    items_out: Some(0),
                    short_circuit: Some("empty collection: dispatch.map skipped before any model load".to_string()),
                    ..StepResultPayload::new(&step.id, "dispatch.map")
                }),
                step.id.clone(),
            )
        }
    }

    fn run_map(
        &self,
        step: &Step,
        task: &Task,
        input: &BTreeMap<String, String>,
        run_ctx: &StepRunCtx,
    ) -> Result<MapRun> {
        let ctx = run_ctx.live();
        let session = &run_ctx.session(self, step)?;
        let items = resolve_map_collection(step, task, input)?;
        let mut batched: Vec<darkmux_flow::FlowRecord> = Vec::new();
        let push = |rec: darkmux_flow::FlowRecord, batched: &mut Vec<darkmux_flow::FlowRecord>| {
            match ctx {
                Some(c) => c.emit(rec),
                None => batched.push(rec),
            }
        };

        if items.is_empty() {
            // Before the `model`/`user_template` requirements: an empty upstream is a clean no-op, not a config error.
            push(Self::short_circuit_record(session, step), &mut batched);
            return Ok(MapRun {
                outcome: StepOutcome { output: "[]".to_string(), flow_records: batched, degraded: None },
                verdict: MapVerdict::Clean,
            });
        }

        let cfg: MapConfig = load_checked(step, ConfigKind::DispatchMap)?;
        let call = &cfg.call;
        // (#2570) The wire identifier, computed once so the records and the calls never disagree.
        let endpoint = step_endpoint(call).with_context(|| format!("step `{}`: config.endpoint", step.id))?;
        let managed_endpoint =
            step_managed_endpoint(call).with_context(|| format!("step `{}`: config.endpoint", step.id))?;
        let is_hosted = endpoint.is_some();
        let wire_model = step_wire_model(call, is_hosted);
        let user_template = cfg.user_template.as_str();
        let system = call.system.as_deref().unwrap_or("");
        let max_tokens = call.max_tokens.map_or(4096, |c| c.saturating_u32());
        let timeout_seconds = call.timeout_seconds.map_or(120, |c| c.saturating_u32());
        // A value beyond `u32` was refused at config load: it must never become ~4 billion re-dispatches. Why: #1442.
        let retry_on_empty = cfg.retry_on_empty.map_or(0, |n| n.saturating_u32());
        let retry_on_error = cfg.retry_on_error.map_or(0, |n| n.saturating_u32());

        // (#1607) Bookends per item; their endpoint label attributes the task session to an endpoint.
        let endpoint_label: Option<String> = endpoint
            .as_ref()
            .map(|ep| crate::target::endpoint_route_label(ep, wire_model.as_ref()));
        let usage_endpoint =
            endpoint_label.clone().unwrap_or_else(|| crate::usage::lmstudio_endpoint(None));
        // (#2344) Session heartbeat, TASK-scoped to match the records (#1979). Known cost: teardown pre-claims the
        // session-end edge for 60s, a sequencing hazard if one task ever holds two model steps.
        let session_emitter = darkmux_flow::session_presence::spawn_session_emitter(
            session,
            task.role_id.clone(),
            Some(wire_model.to_string()),
        );

        // (#1442) The scheduler's test override; `None` on all production paths.
        let ovr = run_ctx.dispatch_override();

        let temperature = call.temperature();
        let mut results: Vec<MapItemResult> = Vec::with_capacity(items.len());
        // A stop ends the map: no item starts after it, and the items it kept from starting are not run, never failed.
        let not_stopped = |_: &(usize, &serde_json::Value)| !crate::step_stop::is_stopped();
        for (index, item) in items.iter().enumerate().take_while(not_stopped) {
            let execution = &ExecutionId::mint();
            let records = ExecutionBookends {
                kind: "dispatch.map",
                session,
                execution,
                step,
                model: wire_model.as_ref(),
                endpoint_label: endpoint_label.as_deref(),
                beats: darkmux_flow::session_presence::beats(session_emitter.as_ref()),
            };
            let mut bookend = records.open(
                ctx,
                Some(index as u64),
                "dispatch.map item terminated before completion (early return or panic)",
            );
            let budget_caller = crate::budget::BudgetCaller {
                session,
                execution,
                role_id: task.role_id.as_deref(),
                model: Some(wire_model.as_ref()),
                phase_id: Some(&task.phase_id),
                profiles_file: call.config_path.as_deref(),
            };
            let (item_system_override, payload) = item_system_and_payload(item);
            let item_system = item_system_override.unwrap_or(system);
            let user = user_template.replace("{item}", &map_item_text(payload));
            let mut calls: Vec<MapCall> = Vec::new();
            let res = match &endpoint {
                Some(ep) => {
                    let item_bucket =
                        Mutex::new(DispatchBudget::for_endpoint(ep).map_err(|e| anyhow::anyhow!(e))?);
                    map_hosted_item(
                        index, &item_bucket, ep, wire_model.as_ref(), item_system, &user, max_tokens,
                        timeout_seconds, retry_on_empty, retry_on_error, ovr, &mut calls,
                        &step.id, &budget_caller,
                    )
                }
                None => {
                    // (#3035) A managed `config.endpoint` carries its limits: each item gets its own cap bucket.
                    let item_bucket = item_cap_bucket(managed_endpoint.as_ref())?;
                    let limits = LocalLimits::of(managed_endpoint.as_ref(), item_bucket.as_ref(), &step.id, &budget_caller);
                    map_local_item(
                        index, wire_model.as_ref(), item_system, &user, temperature, max_tokens,
                        timeout_seconds, retry_on_empty, retry_on_error, ovr, &mut calls, limits.as_ref(),
                    )
                }
            }
            .ended();
            push(Self::item_record(session, execution, step, wire_model.as_ref(), endpoint.is_some(), &res), &mut batched);
            // (#1361, #1530) `telemetry.tokens` per call, with the split the dashboard classifies by. (#2902) One record
            // per call; a reply without usage emits `absent`, no reply emits nothing.
            for call in &calls {
                push(
                    crate::dispatch::build_telemetry_record(
                        darkmux_flow::Level::Info,
                        darkmux_flow::FlowSource::Tokens,
                        &step.id,
                        session,
                        execution,
                        Some(wire_model.as_ref()),
                        None,
                        darkmux_flow::Payload::TelemetryTokens(map_call_token_payload(
                            call,
                            res.index,
                            wire_model.as_ref(),
                            &usage_endpoint,
                            endpoint.as_ref().or(managed_endpoint.as_ref()).and_then(|ep| ep.named_id()),
                        )),
                    ),
                    &mut batched,
                );
            }
            bookend.close(Self::item_terminal(&records, &res));
            results.push(res);
        }

        // (#2344) Stop the heartbeat before the terminal records.
        if let Some(em) = session_emitter {
            em.stop();
        }

        // (#1442) The mission graph folds step tokens with max, so only a SUMMED aggregate shows the step's spend.
        push(Self::aggregate_record(session, step, wire_model.as_ref(), endpoint.is_some(), &results, items.len()), &mut batched);

        let output = serde_json::to_string(&results).context("serializing dispatch.map results")?;
        Ok(MapRun {
            outcome: StepOutcome { output, flow_records: batched, degraded: None },
            verdict: MapVerdict::of(&results, items.len()),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MapVerdict {
    Stopped { total: usize, cut: usize, not_run: usize },
    AllFailed { total: usize, first_error: String },
    Partial { failed: usize, total: usize },
    Clean,
}

struct MapRun {
    outcome: StepOutcome,
    verdict: MapVerdict,
}

impl MapRun {
    fn into_outcome(self, step_id: &str) -> Result<StepOutcome> {
        match self.verdict {
            // The interrupt marker tells a stopped step from one that failed on its own.
            MapVerdict::Stopped { total, cut, not_run } => Err(anyhow!(
                "{}: step `{step_id}` dispatch.map stopped with {not_run} of {total} item(s) not run and {cut} cut off",
                crate::step_stop::interrupted_by()
            )),
            MapVerdict::AllFailed { total, first_error } => Err(anyhow!(
                "step `{step_id}` dispatch.map: all {total} item(s) failed; first error: {first_error}"
            )),
            MapVerdict::Partial { failed, total } => Ok(StepOutcome {
                degraded: Some(format!("dispatch.map step `{step_id}`: {failed} of {total} item(s) failed")),
                ..self.outcome
            }),
            MapVerdict::Clean => Ok(self.outcome),
        }
    }
}

impl MapVerdict {
    fn of(results: &[MapItemResult], total: usize) -> Self {
        let cut = results.iter().filter(|r| r.cut_by_stop).count();
        let not_run = total - results.len();
        if cut + not_run > 0 {
            return MapVerdict::Stopped { total, cut, not_run };
        }
        let failed = results.iter().filter(|r| !r.ok).count();
        match failed {
            0 => MapVerdict::Clean,
            n if n == total => MapVerdict::AllFailed {
                total,
                first_error: results.iter().find_map(|r| r.error.clone()).unwrap_or_else(|| "no error recorded".to_string()),
            },
            failed => MapVerdict::Partial { failed, total },
        }
    }
}

/// (#1607, #2344) RAII bookends: Drop emits the error terminal on every exit path; `close` emits the real one instead.
/// Without a `ctx` Drop no-ops: those records are lost on `Err` anyway.
struct StepBookend<'a> {
    ctx: Option<&'a StepRunCtx>,
    on_abort: Option<darkmux_flow::FlowRecord>,
}

impl<'a> StepBookend<'a> {
    fn new(
        ctx: Option<&'a StepRunCtx>,
        start: darkmux_flow::FlowRecord,
        on_abort: darkmux_flow::FlowRecord,
    ) -> Self {
        if let Some(c) = ctx {
            c.emit(start);
        }
        Self { ctx, on_abort: Some(on_abort) }
    }

    /// Emit the real terminal and disarm. Without a ctx it emits NOTHING: the start never went out, and liveness
    /// surfaces key on the pair (#857), so half a pair is worse than neither.
    fn close(&mut self, finished: darkmux_flow::FlowRecord) {
        self.on_abort = None;
        if let Some(c) = self.ctx {
            c.emit(crate::step_stop::naming_abort(finished));
        }
    }

    /// (#3121) The abort terminal naming the failure; the Drop fallback's text is for a panic or unexplained return.
    fn fail(&mut self, error: &anyhow::Error, wall_ms: u64) {
        if let Some(mut rec) = self.on_abort.take() {
            if let Some(darkmux_flow::Payload::DispatchError(p)) = rec.payload.as_mut() {
                p.error = Some(format!("{error:#}"));
                p.wall_ms = Some(wall_ms);
            }
            self.on_abort = Some(rec);
        }
        self.emit_abort();
    }

    /// Stamped now: a terminal carrying its start time reads as a zero-length execution (#3121).
    fn emit_abort(&mut self) {
        if let (Some(mut rec), Some(c)) = (self.on_abort.take(), self.ctx) {
            rec.ts = darkmux_flow::ts_utc_now();
            c.emit(crate::step_stop::naming_abort(rec.naming_operator_stop()));
        }
    }
}

impl Drop for StepBookend<'_> {
    fn drop(&mut self) {
        self.emit_abort();
    }
}

// (#1442) Test-only seam for the hosted arm, compiled out of production. A thread-local, since `dispatch.map`
// is a unit-struct builtin with no instance to hang a field off.
#[cfg(test)]
thread_local! {
    #[allow(clippy::type_complexity)]
    static MAP_HOSTED_OVERRIDE: std::cell::RefCell<
        Option<Box<dyn Fn(&crate::single_shot::HostedSingleShotRequest) -> Result<crate::single_shot::SingleShotReply>>>,
    > = const { std::cell::RefCell::new(None) };
}

fn map_hosted_dispatch(
    req: &crate::single_shot::HostedSingleShotRequest,
) -> Result<crate::single_shot::SingleShotReply> {
    #[cfg(test)]
    {
        let hooked = MAP_HOSTED_OVERRIDE.with(|o| o.borrow().is_some());
        if hooked {
            return MAP_HOSTED_OVERRIDE.with(|o| (o.borrow().as_ref().unwrap())(req));
        }
    }
    crate::single_shot::single_shot_chat_hosted(req)
}

impl MapItemResult {
    /// The sum of its calls' counts, so the item and its records cannot disagree; an unreported field stays `None`.
    fn tokens_of(calls: &[MapCall]) -> Self {
        let sum = |f: fn(&darkmux_trajectory::UsageCounts) -> Option<u64>| {
            calls.iter().filter_map(|c| f(&c.counts)).reduce(u64::saturating_add)
        };
        Self {
            total_tokens: sum(darkmux_trajectory::UsageCounts::total_tokens),
            prompt_tokens: sum(|c| c.prompt),
            completion_tokens: sum(|c| c.completion),
            reasoning_tokens: sum(|c| c.reasoning),
            cached_tokens: sum(|c| c.cached),
            ..Self::default()
        }
    }
}

/// (#2902) One per attempt that got a reply, so retries account every call; no reply pushes nothing.
#[derive(Debug, Clone)]
pub(crate) struct MapCall {
    pub counts: darkmux_trajectory::UsageCounts,
    pub reported_model: Option<String>,
}

impl MapCall {
    fn from_reply(reply: &crate::single_shot::SingleShotReply) -> Self {
        Self { counts: reply.counts.clone(), reported_model: reply.model.clone() }
    }
}

/// (#1530, #2902) One map call's `telemetry.tokens` payload; split fields are omitted, never zeroed.
/// (#2690) `unmanaged` and `index` carry the seat's identity, which the viewer cannot recover from a shared task session.
fn map_call_token_payload(
    call: &MapCall,
    index: usize,
    requested_model: &str,
    endpoint: &str,
    endpoint_id: Option<&str>,
) -> crate::usage::UsagePayload {
    let mut payload = crate::usage::usage_payload(
        &crate::usage::CallFacts {
            call_kind: crate::usage::CallKind::MapItem,
            role_id: None,
            requested_model,
            reported_model: call.reported_model.as_deref(),
            endpoint,
            endpoint_id,
        },
        &call.counts,
    );
    // Unconditional: a fact about this emitter's call. Every attempt of an item carries the item's index.
    payload.index = Some(index as u64);
    payload
}

/// (tests) One call's payload with `res`'s accumulated counts.
#[cfg(test)]
fn map_item_token_payload(
    res: &MapItemResult,
    requested_model: &str,
    endpoint: &str,
) -> Option<crate::usage::UsagePayload> {
    let call = MapCall {
        counts: darkmux_trajectory::UsageCounts {
            prompt: res.prompt_tokens,
            completion: res.completion_tokens,
            total: res.total_tokens,
            reasoning: res.reasoning_tokens,
            cached: res.cached_tokens,
            cache_write: None,
        },
        reported_model: res.served_model.clone(),
    };
    Some(map_call_token_payload(&call, res.index, requested_model, endpoint, None))
}

/// (#1605) Short on purpose: the single-shot primitives already own the real 429/503 ladder.
const RETRY_ON_ERROR_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);

fn map_attempt_not_stopped() -> Result<()> {
    crate::step_stop::bail_if_stopped("the dispatch.map item's next attempt was not sent")
}

/// (#3445) A cap hit with no answer fails the item; it is not the "dispatched, said nothing" empty success.
fn cap_hit_failure(reply: &crate::single_shot::SingleShotReply, max_tokens: u32) -> Option<String> {
    reply.hit_cap_with_no_answer().then(|| {
        let raise = "set `max_tokens` in the `dispatch.map` step's config";
        format!("{:#}", crate::dispatch_internal::cap_hit_error(max_tokens, reply.counts.completion, raise))
    })
}

#[allow(clippy::too_many_arguments)]
fn map_local_item(
    index: usize,
    model: &str,
    system: &str,
    user: &str,
    temperature: f32,
    max_tokens: u32,
    timeout_seconds: u32,
    retry_on_empty: u32,
    retry_on_error: u32,
    ovr: Option<&MapDispatchOverride>,
    calls: &mut Vec<MapCall>,
    limits: Option<&LocalLimits<'_>>,
) -> MapItemResult {
    use crate::single_shot::{single_shot_chat, SingleShotRequest};
    // (#1442) A local item's `served_model` is always `None`: the echoed `model` is not ground truth locally.
    let mut wall_ms = 0u64;
    let mut empty_budget = retry_on_empty;
    let mut error_budget = retry_on_error;
    let mut error_retries_used = 0u32;
    let mut last_error: Option<String> = None;
    let capped = loop {
        // (#3035) A managed endpoint's window gate, then the item's cap reservation, before every attempt.
        let admitted = map_attempt_not_stopped()
            .and_then(|()| limits.map_or(Ok(()), |l| crate::budget::admit_endpoint(l.endpoint, l.caller)));
        if let Err(e) = admitted {
            return MapItemResult {
                index,
                ok: false,
                content: String::new(),
                error: Some(format!("{e:#}")),
                served_model: None,
                wall_ms,
                retried: error_retries_used,
                ..MapItemResult::tokens_of(calls)
            };
        }
        let req = SingleShotRequest {
            base_url: None,
            model,
            system,
            user,
            temperature,
            max_tokens,
            timeout_seconds,
        };
        let t0 = std::time::Instant::now();
        // (#1442) The override replaces the TRANSPORT only; retries and token accounting are identical.
        let dispatch = match ovr {
            Some(f) => f(&OverrideDispatchCall {
                model,
                system,
                user,
                temperature,
                max_tokens,
                timeout_seconds,
                endpoint: None,
            }),
            None => single_shot_chat(&req),
        };
        wall_ms += t0.elapsed().as_millis() as u64;
        if let Some(l) = limits {
            let spent = dispatch.as_ref().map_or(0, |r| {
                crate::budget::conservative_spend(r.counts.total_tokens(), max_tokens, &format!("{system}{user}"))
            });
            crate::budget::settle_dispatch_live(l.bucket, spent, l.label, l.caller);
        }
        match dispatch {
            Ok(reply) => {
                calls.push(MapCall::from_reply(&reply));
                if !reply.content.trim().is_empty() {
                    return MapItemResult {
                        index,
                        ok: true,
                        content: reply.content,
                        error: None,
                        served_model: None,
                        wall_ms,
                        retried: error_retries_used,
                        ..MapItemResult::tokens_of(calls)
                    };
                }
                if empty_budget == 0 {
                    break cap_hit_failure(&reply, max_tokens);
                }
                empty_budget -= 1;
            }
            // (#1605) Retried only when `retry_on_error` opted in: by default a retry would hide a real infra problem.
            Err(e) => {
                if error_budget == 0 {
                    let e = with_residency_lost_hint(model, e);
                    return MapItemResult {
                        index,
                        ok: false,
                        content: String::new(),
                        error: Some(format!("{e:#}")),
                        served_model: None,
                        wall_ms,
                        retried: error_retries_used,
                        ..MapItemResult::tokens_of(calls)
                    };
                }
                error_budget -= 1;
                error_retries_used += 1;
                last_error = Some(format!("{e:#}"));
                // A stop wakes it; the next attempt's gate then sends nothing.
                darkmux_types::interrupt::sleep(RETRY_ON_ERROR_BACKOFF);
            }
        }
    };
    // (#3074) No attempt produced content. All-empty is an ok item (#3445: unless capped with no answer);
    // after an errored attempt the item reports that error, not an empty success (#1605).
    let stopped_at_cap = capped.is_some();
    let error = capped.or(last_error);
    MapItemResult {
        index,
        ok: error.is_none(),
        stopped_at_cap,
        content: String::new(),
        error,
        served_model: None,
        wall_ms,
        retried: error_retries_used,
        ..MapItemResult::tokens_of(calls)
    }
}

/// (#1442) The budgeted sibling of [`map_local_item`]: each attempt passes the endpoint window and the item's cap
/// (#3035), never skipped or clamped; only a stopped run ends the item early, with nothing sent.
#[allow(clippy::too_many_arguments)]
fn map_hosted_item(
    index: usize,
    bucket: &Mutex<DispatchBudget>,
    endpoint: &darkmux_types::ModelEndpoint,
    model: &str,
    system: &str,
    user: &str,
    max_tokens: u32,
    timeout_seconds: u32,
    retry_on_empty: u32,
    retry_on_error: u32,
    ovr: Option<&MapDispatchOverride>,
    calls: &mut Vec<MapCall>,
    dispatch_label: &str,
    caller: &crate::budget::BudgetCaller<'_>,
) -> MapItemResult {
    use crate::single_shot::HostedSingleShotRequest;
    // (#1442) The last non-`None` reported model wins, so a later usage-less reply never erases it.
    let mut wall_ms = 0u64;
    let mut served_model: Option<String> = None;
    let mut empty_budget = retry_on_empty;
    let mut error_budget = retry_on_error;
    // (#1605) Kept so the fallthrough never reports success for an item whose only real dispatch failed.
    let mut last_error: Option<String> = None;
    let mut error_retries_used = 0u32;
    let clamped = max_tokens;
    let req = HostedSingleShotRequest {
        endpoint,
        model,
        system,
        user,
        max_tokens: clamped,
        timeout_seconds,
        temperature: None,
    };
    // An unreported spend is charged against the prompt this body carries. An unresolvable dialect fails here,
    // before any budget is touched.
    let body = match req.body() {
        Ok(b) => b,
        Err(e) => {
            return MapItemResult {
                index,
                ok: false,
                content: String::new(),
                error: Some(format!("{e:#}")),
                served_model,
                wall_ms,
                retried: 0,
                ..MapItemResult::tokens_of(calls)
            };
        }
    };
    let capped = loop {
        // (#2902, #3035) The window gate may warn or hold; only a stopped run or unusable limits return, sending nothing.
        if let Err(e) = map_attempt_not_stopped().and_then(|()| crate::budget::admit_endpoint(endpoint, caller)) {
            return MapItemResult {
                index,
                ok: false,
                content: String::new(),
                error: Some(format!("{e:#}")),
                served_model,
                wall_ms,
                retried: error_retries_used,
                ..MapItemResult::tokens_of(calls)
            };
        }
        let t0 = std::time::Instant::now();
        // (#1442) The override replaces the TRANSPORT only; the reserve/settle metering is identical.
        let dispatch = match ovr {
            Some(f) => f(&OverrideDispatchCall {
                model,
                system,
                user,
                temperature: 0.0,
                max_tokens: clamped,
                timeout_seconds,
                endpoint: Some(endpoint),
            }),
            None => map_hosted_dispatch(&req),
        };
        wall_ms += t0.elapsed().as_millis() as u64;
        match dispatch {
            Ok(reply) => {
                calls.push(MapCall::from_reply(&reply));
                crate::budget::settle_dispatch_live(
                    bucket,
                    crate::budget::conservative_hosted_spend(reply.counts.total_tokens(), clamped, &body),
                    dispatch_label,
                    caller,
                );
                if reply.model.is_some() {
                    served_model = reply.model.clone();
                }
                if !reply.content.trim().is_empty() {
                    return MapItemResult {
                        index,
                        ok: true,
                        content: reply.content,
                        error: None,
                        served_model,
                        wall_ms,
                        retried: error_retries_used,
                        ..MapItemResult::tokens_of(calls)
                    };
                }
                if empty_budget == 0 {
                    break cap_hit_failure(&reply, clamped);
                }
                empty_budget -= 1;
            }
            Err(e) => {
                // (#2925) `call_may_have_spent`: a call the endpoint may have processed is charged and counted; any other error spends nothing.
                if crate::dispatch_internal::call_may_have_spent(&e) {
                    calls.push(MapCall { counts: Default::default(), reported_model: None });
                }
                crate::budget::settle_dispatch_live(
                    bucket,
                    crate::dispatch_internal::unanswered_hosted_spend(&e, clamped, &body),
                    dispatch_label,
                    caller,
                );
                if error_budget == 0 {
                    return MapItemResult {
                        index,
                        ok: false,
                        content: String::new(),
                        error: Some(format!("{e:#}")),
                        served_model,
                        wall_ms,
                        retried: error_retries_used,
                        ..MapItemResult::tokens_of(calls)
                    };
                }
                error_budget -= 1;
                error_retries_used += 1;
                last_error = Some(format!("{e:#}"));
                // A stop wakes it; the next attempt's gate then sends nothing.
                darkmux_types::interrupt::sleep(RETRY_ON_ERROR_BACKOFF);
            }
        }
    };
    // (#1605, #3445) `ok` is a claim about what happened: an errored or capped last attempt reports that.
    let stopped_at_cap = capped.is_some();
    let error = capped.or(last_error);
    MapItemResult {
        index,
        ok: error.is_none(),
        stopped_at_cap,
        content: String::new(),
        error,
        served_model,
        wall_ms,
        retried: error_retries_used,
        ..MapItemResult::tokens_of(calls)
    }
}

impl StepKind for DispatchMapStepKind {
    fn id(&self) -> &'static str {
        ConfigKind::DispatchMap.id()
    }

    fn display_name(&self) -> &'static str {
        "Dispatch (map)"
    }

    /// (#1979) Task-scoped on purpose: sibling seats in one task share the key, so their tokens join to their endpoint.
    fn session_scope(&self) -> SessionScope {
        SessionScope::Task
    }


    /// (#1442) Records emit live through the scheduler's [`StepRunCtx`] channel; without an emitter they batch.
    fn run(&self, step: &Step, task: &Task, input: &BTreeMap<String, String>, ctx: &StepRunCtx) -> Result<StepOutcome> {
        self.run_map(step, task, input, ctx)?.into_outcome(&step.id)
    }

    /// (#1442, #2394) An endpoint is `UnmanagedEndpoint`, an EMPTY collection `NoModel` (zero model loads), a malformed
    /// collection or missing `model`/`n_ctx` `LocalModelUnresolved`, else `LocalModel`.
    fn seat(
        &self,
        step: &Step,
        task: &Task,
        input: &BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        let cfg: MapConfig = match load(step, ConfigKind::DispatchMap) {
            Ok(cfg) => cfg,
            Err(e) => return Self::seat_without_config(step, task, input, &e),
        };
        let call = &cfg.call;
        // (#2902 step 3) Same rule as `dispatch.single_shot`'s seat.
        match step_endpoint(call) {
            Ok(None) => {}
            Ok(Some(ep)) => return SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::of(&ep)),
            Err(_) => return SeatClaim::UnmanagedEndpoint(crate::step_kinds::EndpointSlot::unresolved()),
        }
        match resolve_map_collection(step, task, input) {
            Ok(items) if items.is_empty() => return SeatClaim::NoModel,
            Ok(_) => {}
            Err(e) => {
                return SeatClaim::LocalModelUnresolved { reason: format!("collection: {e:#}") }
            }
        }
        let Some(min_ctx) = call.n_ctx.and_then(|n| n.as_u32()) else {
            return SeatClaim::LocalModelUnresolved { reason: "no usable config.n_ctx".to_string() };
        };
        // (#1442) The bare model key the wave loader's `lms load` needs; the wire `model` is the namespaced id.
        SeatClaim::LocalModel(darkmux_gestalt::Placement {
            model_key: call.model_key.clone().unwrap_or_else(|| call.model.clone()),
            identifier: local_dispatch_wire_model_id(call),
            min_ctx,
            seat: format!("step:{}", step.id),
        })
    }

}

/// `procedural.shell`: `sh -c` on `command`, in [`resolve_shell_cwd`]'s directory (#2532). Each dependency output is
/// `DARKMUX_STEP_INPUT_<ID>` and a file in `$DARKMUX_STEP_INPUTS_DIR` ([`export_step_inputs`]); a non-zero exit is an `Err`.
pub struct ProceduralShellStepKind;

/// (#2532) Step `cwd`, then `Task.workdir`, then step `workdir` (Task first, as in `dispatch_opts_for`), then the ambient
/// directory if it still exists. Validated by the shared `validate_workdir` (#2302); missing is an error, unlike `mods.gate`'s skip.
fn resolve_shell_cwd(step: &Step, task: &Task, cfg: &ShellConfig) -> Result<Option<std::path::PathBuf>> {
    if let Some(explicit) = cfg.cwd.as_deref() {
        return Ok(Some(validated_shell_cwd(step, "step config `cwd`", std::path::Path::new(explicit))?));
    }
    if let Some(path) = task.workdir.as_deref() {
        return Ok(Some(validated_shell_cwd(step, "the owning task's `workdir`", path)?));
    }
    if let Some(explicit) = cfg.workdir.as_deref() {
        return Ok(Some(validated_shell_cwd(step, "step config `workdir`", std::path::Path::new(explicit))?));
    }
    match std::env::current_dir() {
        // Every test reaching this branch reads a process-global, so it must be `#[serial_test::serial]` (see `CwdGuard`).
        Ok(_) => Ok(None),
        Err(e) => bail!(
            "step `{}`: no `cwd`/`workdir` configured on the step or its task, and the \
             process's own working directory no longer exists ({e}) — routine when darkmux \
             was started from a worktree a later step in this workflow deleted. Set `cwd` \
             (or `workdir`) on the step, or a `workdir` on the owning task.",
            step.id
        ),
    }
}

/// `source` names which tier supplied the path, which the shared validator's own message cannot know.
fn validated_shell_cwd(step: &Step, source: &str, raw: &std::path::Path) -> Result<std::path::PathBuf> {
    // An empty string gets its own message: through the validator it renders as empty backticks, which read as
    // a darkmux bug rather than an unfilled `grow.config` placeholder.
    if raw.as_os_str().is_empty() {
        bail!(
            "step `{}`: {source} is set but empty — name a directory, or remove the key \
             to run from the process's own working directory",
            step.id
        );
    }
    darkmux_types::workdir::validate_workdir(raw)
        .with_context(|| format!("step `{}`: resolving {source} ({})", step.id, raw.display()))
}

impl StepKind for ProceduralShellStepKind {
    /// (#2312) Untyped: satisfies only a consumer asking for [`labels::TEXT`].
    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 1] = [Port::data(labels::TEXT)];
        &PORTS
    }

    /// (#2394) `NoModel`: runs on the dispatch-free track, not queued behind a serial endpoint.
    fn seat(
        &self,
        _step: &Step,
        _task: &Task,
        _input: &BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        SeatClaim::NoModel
    }

    fn id(&self) -> &'static str {
        ConfigKind::ProceduralShell.id()
    }

    fn display_name(&self) -> &'static str {
        "Shell"
    }

    /// (#1979) The documented no-dispatch opt-out, named on `step_kinds::registry`'s conformance list.
    fn session_scope(&self) -> SessionScope {
        SessionScope::None
    }

    /// (#2577) The one kind that legitimately does: see [`CwdPolicy::AmbientWithRefusal`].
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::AmbientWithRefusal
    }

    fn run(&self, step: &Step, task: &Task, input: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
        let cfg: ShellConfig = load(step, ConfigKind::ProceduralShell)?;
        let cwd = resolve_shell_cwd(step, task, &cfg)?;
        let mut cmd = shell_command(&cfg, cwd.as_deref());
        let budget = input_env_budget(darkmux_platform::current().exec_env_limits());
        let inputs = export_step_inputs(step, &mut cmd, input, budget)?;
        let unset = unset_inputs_reason(step, &cfg.command, &inputs.unset);
        export_darkmux_bin(&mut cmd);
        // (#2361) Bounded, in its own process group, and registered so a caught SIGTERM/SIGINT reaches the child.
        let timeout = crate::bounded_command::configured_timeout();
        let (ran, cut) = crate::bounded_command::run_bounded_with_cuts(cmd, timeout);
        shell_outcome(step, cwd.as_deref(), ran, cut, unset)
    }
}

fn shell_command(cfg: &ShellConfig, cwd: Option<&std::path::Path>) -> std::process::Command {
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c").arg(&cfg.command);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    // (#3074) Declared values first, so the darkmux-set variables set after them win over a clashing name.
    for (name, value) in cfg.env.iter().flatten() {
        match value {
            serde_json::Value::String(text) => cmd.env(name, text),
            other => cmd.env(name, other.to_string()),
        };
    }
    cmd
}

/// (#2310) THIS darkmux by absolute path, for a command that calls darkmux back. Known misses (#3914): under
/// `cargo test` it is the test harness, and after a `cp` over a running binary the path may not exist.
fn export_darkmux_bin(cmd: &mut std::process::Command) {
    if let Ok(exe) = std::env::current_exe() {
        cmd.env("DARKMUX_BIN", exe);
    }
}

fn shell_outcome(
    step: &Step,
    cwd: Option<&std::path::Path>,
    ran: crate::bounded_command::Bounded,
    cut: crate::bounded_command::OutputCut,
    unset: Option<String>,
) -> Result<StepOutcome> {
    use crate::bounded_command::Bounded;
    match ran {
        Bounded::Finished { success: false, code, stdout, stderr } => bail!(
            "step `{}`: command exited with {:?}\nstdout: {}\nstderr: {}",
            step.id,
            code,
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr),
        ),
        Bounded::Finished { stdout, .. } => Ok(StepOutcome {
            output: String::from_utf8_lossy(&stdout).to_string(),
            flow_records: Vec::new(),
            degraded: either_reason(cut_output_reason(step, cut.stdout), unset),
        }),
        // Unlike `mods.gate`, which records a hung `test_command` as data, a killed command is a step error.
        Bounded::TimedOut { seconds } => bail!(
            "step `{}`: command exceeded {seconds}s and was killed \
             (`runtime.step_command_timeout_seconds`)",
            step.id
        ),
        Bounded::Interrupted => bail!(
            "step `{}`: {} before the command finished; the child was killed",
            step.id,
            crate::step_stop::interrupted_by()
        ),
        // (#2532) Names the directory: a vanished cwd's spawn error reads exactly like a missing `sh`.
        Bounded::SpawnFailed(e) => {
            let where_ = cwd.map_or_else(|| "<inherited from the process>".to_string(), |p| p.display().to_string());
            Err(anyhow::Error::new(e)).with_context(|| format!("step `{}`: spawning shell command in {where_}", step.id))
        }
    }
}

/// Its output is incomplete, so the run must not read Clean.
fn cut_output_reason(step: &Step, cut: u64) -> Option<String> {
    (cut > 0).then(|| {
        format!(
            "step `{}`: the command wrote more than the {}-byte output cap; {cut} bytes were cut from the \
             middle of its stdout, so the step's output is incomplete",
            step.id,
            crate::bounded_command::OUTPUT_CAP_BYTES
        )
    })
}

/// Room kept under a per-string limit for a variable's name, its `=` and
/// its terminating NUL, so the value itself never reaches the limit.
const STEP_INPUT_NAME_ROOM: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputEnvBudget {
    per: usize,
    total: usize,
}

/// Each input under the per-string limit (Linux `MAX_ARG_STRLEN`) less the name room, all within three quarters
/// of `ARG_MAX`, the rest left for the inherited environment and the command. Why: #3651.
fn input_env_budget(limits: darkmux_platform::ExecEnvLimits) -> InputEnvBudget {
    InputEnvBudget {
        per: limits.per_string.map_or(usize::MAX, |n| n.saturating_sub(STEP_INPUT_NAME_ROOM)),
        total: limits.total.map_or(usize::MAX, |n| n / 4 * 3),
    }
}

fn inputs_too_large_for_env(input: &BTreeMap<String, String>, budget: InputEnvBudget) -> std::collections::BTreeSet<&str> {
    let mut used = 0;
    let mut too_large = std::collections::BTreeSet::new();
    for (dep_id, output) in input {
        if output.len() > budget.per || used + output.len() > budget.total {
            too_large.insert(dep_id.as_str());
        } else {
            used += output.len();
        }
    }
    too_large
}

struct StepInputsDir(std::path::PathBuf);

impl Drop for StepInputsDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct StepInputs {
    /// Held for its `Drop`: the files are removed once the command is done.
    _dir: Option<StepInputsDir>,
    unset: Vec<(String, String)>,
}

/// Every input is a file in a fresh 0700 directory; one that fits `budget` is also its variable, else that variable is
/// UNSET, so a spawn never fails on size and `${VAR:?}` fails loudly. Why: #3651.
fn export_step_inputs(
    step: &Step,
    cmd: &mut std::process::Command,
    input: &BTreeMap<String, String>,
    budget: InputEnvBudget,
) -> Result<StepInputs> {
    if input.is_empty() {
        return Ok(StepInputs::default());
    }
    let base = std::env::temp_dir().join(format!("darkmux-step-inputs-{}-{}", std::process::id(), unix_nanos()));
    let dir = StepInputsDir(
        crate::exclusive_fs::create_dir_exclusive_unique_0700(&base)
            .with_context(|| format!("step `{}`: creating a directory for its inputs", step.id))?,
    );
    let too_large = inputs_too_large_for_env(input, budget);
    let mut unset = Vec::new();
    for (dep_id, output) in input {
        let key = sanitize_env_key(dep_id);
        crate::exclusive_fs::write_file_refusing_symlinks_0600(&dir.0.join(&key), output.as_bytes())
            .map_err(|e| anyhow!("step `{}`: writing the output of `{dep_id}` for its command: {e}", step.id))?;
        let name = format!("DARKMUX_STEP_INPUT_{key}");
        if too_large.contains(dep_id.as_str()) {
            cmd.env_remove(&name);
            eprintln!("{}", unset_input_warning(step, dep_id, output.len(), &name, &key));
            unset.push((name, key));
        } else {
            cmd.env(&name, output);
        }
    }
    cmd.env("DARKMUX_STEP_INPUTS_DIR", &dir.0);
    Ok(StepInputs { _dir: Some(dir), unset })
}

/// `0` on a clock set before 1970: the exclusive create steps past a taken name either way.
fn unix_nanos() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

fn unset_input_warning(step: &Step, dep_id: &str, len: usize, name: &str, key: &str) -> String {
    format!(
        "darkmux: step `{}`: the output of `{dep_id}` is {len} bytes, more than this step command's \
         environment carries, so `{name}` is unset; the command reads it from \"$DARKMUX_STEP_INPUTS_DIR/{key}\"",
        step.id
    )
}

/// No shell parsing: a mention in a comment counts too, which errs toward saying so.
fn names_variable(command: &str, name: &str) -> bool {
    command
        .match_indices(name)
        .any(|(at, _)| !command[at + name.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}

/// An unset input reads as empty, which can pass for a clean result, so the run must not read Clean.
fn unset_inputs_reason(step: &Step, command: &str, unset: &[(String, String)]) -> Option<String> {
    let named: Vec<String> = unset
        .iter()
        .filter(|(name, _)| names_variable(command, name))
        .map(|(name, key)| format!("`{name}` (read \"$DARKMUX_STEP_INPUTS_DIR/{key}\" instead)"))
        .collect();
    (!named.is_empty()).then(|| {
        format!(
            "step `{}`: the command reads {}, unset because the input is too large for the environment, \
             so it saw no value there",
            step.id,
            named.join(", ")
        )
    })
}

fn either_reason(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (a, b) => a.or(b),
    }
}

fn sanitize_env_key(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .collect()
}

/// A no-op kind for graph-structure tests; `config.output` overrides the output, else the step's id.
pub struct ProceduralNoopStepKind;

impl StepKind for ProceduralNoopStepKind {
    /// (#2394) `NoModel`: runs on the dispatch-free track, not queued behind a serial endpoint.
    fn seat(
        &self,
        _step: &Step,
        _task: &Task,
        _input: &BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        SeatClaim::NoModel
    }

    fn id(&self) -> &'static str {
        ConfigKind::ProceduralNoop.id()
    }

    fn display_name(&self) -> &'static str {
        "No-op"
    }

    /// (#1979) The documented no-dispatch opt-out, named on `step_kinds::registry`'s conformance list.
    fn session_scope(&self) -> SessionScope {
        SessionScope::None
    }


    fn run(&self, step: &Step, _task: &Task, _input: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
        let cfg: NoopConfig = load(step, ConfigKind::ProceduralNoop)?;
        let output = cfg.output.unwrap_or_else(|| step.id.clone());
        Ok(StepOutcome {
            output,
            flow_records: Vec::new(),
            degraded: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial] // the interrupt flag is process-wide
    fn an_armed_abort_written_after_an_operator_stop_names_the_stop() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        darkmux_types::interrupt::reset_for_test();
        let session = darkmux_types::session_id::SessionId::task(crate::test_run(), "t1");
        let execution = darkmux_types::execution_id::ExecutionId::mint();
        let rec = |payload| {
            darkmux_flow::FlowRecord::for_execution_with(
                &session,
                &execution,
                darkmux_flow::Level::Info,
                darkmux_flow::Category::Work,
                darkmux_flow::Stage::Dispatch,
                payload,
                "s1",
            )
        };
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let abort_phase = || crate::step_stop::tests::abort_phase(&crate::test_run(), "p1");
        for (stop, named) in [
            (&darkmux_types::interrupt::simulate_sigterm_for_test as &dyn Fn(), "SIGTERM"),
            (&abort_phase, "darkmux mission abort --phase"),
        ] {
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = StepRunCtx::new(crate::test_run(), Some(tx), None, std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()));
            let bookend = StepBookend::new(
                Some(&ctx),
                rec(darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default())),
                rec(darkmux_flow::Payload::DispatchError(DispatchEndPayload::aborted(None))),
            );
            stop();
            crate::step_stop::within(&crate::test_run(), "p1", || drop(bookend));
            darkmux_types::interrupt::reset_for_test();
            drop(ctx);
            let stops: Vec<Option<String>> = rx
                .into_iter()
                .filter_map(|sig| match sig {
                    crate::step_kinds::WaveSignal::Record(darkmux_flow::FlowRecord {
                        payload: Some(darkmux_flow::Payload::DispatchError(p)), ..
                    }) => Some(p.stop_reason),
                    _ => None,
                })
                .collect();
            assert_eq!(stops, [Some(named.to_string())]);
        }
    }
    use std::sync::Arc;
    use serde_json::json;
    use tempfile::TempDir;

    fn step(id: &str, kind: &str, config: serde_json::Value) -> Step {
        Step {
            id: id.to_string(),
            task_id: "t1".to_string(),
            gate: None,
            kind: kind.to_string(),
            status: crate::types::NodeStatus::Planned,
            config,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    fn empty_task() -> Task {
        Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "t1".to_string(),
            phase_id: "p1".to_string(),
            description: "test task".to_string(),
            display_name: None,
            step_ids: vec!["s1".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        }
    }

    fn task_session() -> darkmux_types::session_id::SessionId {
        darkmux_types::session_id::SessionId::task(crate::test_run(), "t1")
    }

    /// None of `seat()`'s Tier 1 implementations read the bus, so an empty one is enough.
    fn bare_ctx() -> StepRunCtx {
        StepRunCtx::new(crate::test_run(), None, None, std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()))
    }


    #[serial_test::serial]
    #[test]
    fn dispatch_internal_resume_precheck_refuses_a_missing_checkpoint() {
        // (#2718) Every darkmux write destination, pinned for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let resume_from = TempDir::new().unwrap(); // no checkpoint.json written
        let s = step(
            "s1",
            "dispatch.internal",
            json!({
                "role_id": "coder",
                "message": "resume please",
                "resume_from": resume_from.path().to_str().unwrap(),
            }),
        );
        let err = DispatchInternalStepKind
            .resume_precheck(&s, &empty_task(), &BTreeMap::new(), &bare_ctx())
            .expect_err("a --resume-from with no checkpoint must refuse");
        let msg = format!("{err:#}");
        assert!(msg.contains("RESUME CHECKPOINT NOT FOUND"), "{msg}");
        assert!(msg.starts_with("darkmux dispatch: RESUME CHECKPOINT NOT FOUND"), "one clear prefix: {msg}");
    }

    #[test]
    fn dispatch_internal_resume_precheck_is_a_noop_with_no_resume_from_configured() {
        let s = step("s1", "dispatch.internal", json!({"role_id": "coder", "message": "hi"}));
        DispatchInternalStepKind
            .resume_precheck(&s, &empty_task(), &BTreeMap::new(), &bare_ctx())
            .expect("no `resume_from` key at all must never refuse");
    }

    /// `pr-reviewer` is a real tool-less built-in role; the registry's only profile is remote, and a correct refusal never dials it.
    #[test]
    #[serial_test::serial]
    fn dispatch_internal_resume_precheck_names_the_unmanaged_single_shot_path_not_the_checkpoint() {
        // (#2718) Every darkmux write destination, pinned for this test.
        let _isolated = darkmux_types::test_isolation::IsolatedState::new();
        let home = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", home.path()) };

        let registry_dir = TempDir::new().unwrap();
        let pf = registry_dir.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"cloud":{"models":[
                    {"id":"gpt-remote","n_ctx":100000,"endpoint":"mock"}
                ]}},
                "endpoints":{"mock":{"url":"http://127.0.0.1:1"}},
                "default_profile":"cloud"}"#,
        )
        .unwrap();

        let resume_from = TempDir::new().unwrap(); // deliberately no checkpoint.json

        let s = step(
            "s1",
            "dispatch.internal",
            json!({
                "role_id": "pr-reviewer",
                "message": "resume please",
                "resume_from": resume_from.path().to_str().unwrap(),
                "config_path": pf.to_str().unwrap(),
            }),
        );

        let result = DispatchInternalStepKind.resume_precheck(&s, &empty_task(), &BTreeMap::new(), &bare_ctx());

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        let err = result.expect_err("a bare-hosted role with --resume-from must refuse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("not supported on the unmanaged-endpoint single-shot dispatch path"),
            "must name the unmanaged-endpoint single-shot path as the reason: {msg}"
        );
        assert!(
            !msg.contains("RESUME CHECKPOINT NOT FOUND"),
            "must not surface a checkpoint-content error first for a role this can never \
             resume regardless of checkpoint validity: {msg}"
        );
    }


    fn call_of(step: &Step) -> ModelCallConfig {
        crate::step_config::model_call(&step.kind, &step.config).expect("a model-call step with a model")
    }

    #[test]
    fn local_dispatch_wire_model_id_matches_what_seat_claims_without_an_override() {
        let single = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "qwen3-4b", "user": "hi", "n_ctx": 8192 }),
        );
        let SeatClaim::LocalModel(placement) =
            DispatchSingleShotStepKind.seat(&single, &empty_task(), &BTreeMap::new(), &bare_ctx())
        else {
            panic!("expected LocalModel");
        };
        assert_eq!(
            local_dispatch_wire_model_id(&call_of(&single)),
            placement.identifier,
            "the wire helper must derive the identical identifier seat() claimed residency \
             under, or load and wire disagree"
        );
        assert_eq!(placement.identifier, "darkmux:qwen3-4b");

        let map = map_step(json!({
            "model": "qwen3-4b",
            "user_template": "check {item}",
            "n_ctx": 8192,
            "collection": ["a"],
        }));
        let SeatClaim::LocalModel(placement) =
            DispatchMapStepKind.seat(&map, &empty_task(), &BTreeMap::new(), &bare_ctx())
        else {
            panic!("expected LocalModel");
        };
        assert_eq!(local_dispatch_wire_model_id(&call_of(&map)), placement.identifier);
        assert_eq!(placement.identifier, "darkmux:qwen3-4b");
    }

    #[test]
    fn local_dispatch_wire_model_id_honors_an_explicit_identifier_override() {
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "qwen3-4b", "identifier": "my-own-alias", "user": "hi", "n_ctx": 8192 }),
        );
        assert_eq!(local_dispatch_wire_model_id(&call_of(&s)), "my-own-alias");
        let SeatClaim::LocalModel(placement) =
            DispatchSingleShotStepKind.seat(&s, &empty_task(), &BTreeMap::new(), &bare_ctx())
        else {
            panic!("expected LocalModel");
        };
        assert_eq!(
            placement.identifier, "my-own-alias",
            "the wire helper and seat()'s own claim must still agree with an override present"
        );
    }

    #[test]
    fn map_local_dispatch_wire_model_id_honors_an_explicit_identifier_override() {
        let m = map_step(json!({
            "model": "qwen3-4b",
            "identifier": "my-own-alias",
            "user_template": "check {item}",
            "n_ctx": 8192,
            "collection": ["a"],
        }));
        assert_eq!(local_dispatch_wire_model_id(&call_of(&m)), "my-own-alias");
        let SeatClaim::LocalModel(placement) =
            DispatchMapStepKind.seat(&m, &empty_task(), &BTreeMap::new(), &bare_ctx())
        else {
            panic!("expected LocalModel");
        };
        assert_eq!(
            placement.identifier, "my-own-alias",
            "the wire helper and seat()'s own claim must still agree with an override present"
        );
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn dispatch_single_shot_local_addresses_the_namespaced_identifier_it_would_load() {
        // The mock only answers a body naming the NAMESPACED identifier; a bare-key request fails the dispatch.
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"model": "darkmux:qwen3-4b"}"#);
            then.status(200).header("content-type", "application/json").json_body(json!({
                "id": "mock-1",
                "object": "chat.completion",
                "created": 0,
                "model": "qwen3-4b",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
            }));
        });

        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }

        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi" }));
        let out = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test());

        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }

        let out = out.expect(
            "a local dispatch.single_shot with no identifier override must address \
             `darkmux:qwen3-4b` — the mock only answers that body, so a failure here means the \
             bare key went out instead",
        );
        assert_eq!(out.output, "ok");
        mock.assert_hits(1);
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn dispatch_map_local_addresses_the_namespaced_identifier_it_would_load() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"model": "darkmux:qwen3-4b"}"#);
            then.status(200).header("content-type", "application/json").json_body(json!({
                "id": "mock-1",
                "object": "chat.completion",
                "created": 0,
                "model": "qwen3-4b",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
            }));
        });

        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }

        let s = map_step(json!({
            "model": "qwen3-4b",
            "user_template": "check {item}",
            "collection": ["a", "b"],
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test());

        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }

        let out = out.expect("dispatch.map's local per-item dispatch must not fail outright");
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results.iter().all(|r| r.ok && r.content == "ok"),
            "every item must have addressed `darkmux:qwen3-4b` — the mock only answers that \
             body, so a bare-key item shows up here as a failure: {results:?}"
        );
        mock.assert_hits(2);

        let item_records: Vec<&darkmux_flow::FlowRecord> = out
            .flow_records
            .iter()
            .filter(|r| r.action == darkmux_flow::FlowAction::StepResult && r.payload_json().get("index").is_some())
            .collect();
        assert_eq!(item_records.len(), 2, "one `step result` record per item: {:?}", out.flow_records);
        for rec in &item_records {
            assert_eq!(
                rec.model.as_deref(),
                Some("darkmux:qwen3-4b"),
                "item_record must carry the namespaced identifier the item actually \
                 addressed: {rec:?}"
            );
        }

        let aggregate = out
            .flow_records
            .iter()
            .find(|r| r.action == darkmux_flow::FlowAction::StepResult && r.payload_json().get("items_in").is_some())
            .expect("aggregate_record must be present");
        assert_eq!(
            aggregate.model.as_deref(),
            Some("darkmux:qwen3-4b"),
            "aggregate_record must carry the namespaced identifier: {aggregate:?}"
        );

        let telemetry_records: Vec<&darkmux_flow::FlowRecord> =
            out.flow_records.iter().filter(|r| r.action == darkmux_flow::FlowAction::TelemetryTokens).collect();
        assert_eq!(
            telemetry_records.len(),
            2,
            "one telemetry.tokens record per item that reported usage (the mock reports usage \
             for both): {:?}",
            out.flow_records
        );
        for rec in &telemetry_records {
            assert_eq!(
                rec.model.as_deref(),
                Some("darkmux:qwen3-4b"),
                "telemetry.tokens record must carry the namespaced identifier: {rec:?}"
            );
        }
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn dispatch_single_shot_that_hits_its_cap_with_no_answer_fails_naming_max_tokens() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).header("content-type", "application/json").json_body(json!({
                "model": "qwen3-4b",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": "" }, "finish_reason": "length" }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 300, "total_tokens": 305 },
            }));
        });
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }
        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi", "max_tokens": 300 }));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), Some(tx), None, std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()));
        let result = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx);
        drop(ctx);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
        let msg = format!("{:#}", result.expect_err("an empty answer at the cap fails the step"));
        assert!(msg.contains("300") && msg.contains("`max_tokens`"), "names the cap and the step's knob: {msg}");
        let emitted: Vec<darkmux_flow::FlowRecord> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .collect();
        let count = |a: darkmux_flow::FlowAction| emitted.iter().filter(|r| r.action == a).count();
        assert_eq!(count(darkmux_flow::FlowAction::DispatchComplete), 0, "{emitted:?}");
        assert_eq!(count(darkmux_flow::FlowAction::DispatchError), 1, "{emitted:?}");
        assert_eq!(count(darkmux_flow::FlowAction::TelemetryTokens), 1, "the spent call keeps its usage record: {emitted:?}");
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn dispatch_single_shot_local_streaming_bookends_carry_the_namespaced_identifier() {
        // The local arm's bookends are observable only on the streaming path, through the live channel.
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"model": "darkmux:qwen3-4b"}"#);
            then.status(200).header("content-type", "application/json").json_body(json!({
                "id": "mock-1",
                "object": "chat.completion",
                "created": 0,
                "model": "qwen3-4b",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
            }));
        });

        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }

        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi" }));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), 
            Some(tx),
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );
        let result = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx);
        drop(ctx);

        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }

        result.expect(
            "a local dispatch.single_shot with no identifier override must address \
             `darkmux:qwen3-4b` — the mock only answers that body",
        );
        mock.assert_hits(1);

        let emitted: Vec<darkmux_flow::FlowRecord> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .collect();
        let bookends: Vec<&darkmux_flow::FlowRecord> =
            emitted.iter().filter(|r| matches!(r.action, darkmux_flow::FlowAction::DispatchStart | darkmux_flow::FlowAction::DispatchComplete | darkmux_flow::FlowAction::DispatchError)).collect();
        assert_eq!(
            bookends.len(),
            2,
            "expected exactly a start and a complete bookend: {emitted:?}"
        );
        for rec in &bookends {
            assert_eq!(
                rec.model.as_deref(),
                Some("darkmux:qwen3-4b"),
                "bookend record must carry the namespaced identifier the dispatch actually \
                 addressed, not the bare config.model: {rec:?}"
            );
        }
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn dispatch_single_shot_local_failure_names_the_lost_residency() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(400).header("content-type", "application/json").json_body(json!({
                "error": { "message": "Model \"darkmux:qwen3-4b\" not found" },
            }));
        });

        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }

        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi" }));
        let out = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test());

        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }

        let err = out.expect_err("a 400 'not found' response must surface as an Err");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("darkmux dispatches only to its OWN namespaced instance"),
            "the local arm must attach residency_lost_detail's hint, not just the bare LMStudio \
             error: {msg}"
        );
        mock.assert_hits(1);
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn dispatch_map_local_item_failure_names_the_lost_residency() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(400).header("content-type", "application/json").json_body(json!({
                "error": { "message": "Model \"darkmux:qwen3-4b\" not found" },
            }));
        });

        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }

        let s = map_step(json!({
            "model": "qwen3-4b",
            "user_template": "check {item}",
            "collection": ["a"],
        }));
        let out = DispatchMapStepKind.run_map(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).map(|run| run.outcome);

        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }

        let out = out.expect("the item pass completes even when an item fails");
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok, "the item must be marked failed: {results:?}");
        let err_text = results[0].error.as_deref().unwrap_or_default();
        assert!(
            err_text.contains("darkmux dispatches only to its OWN namespaced instance"),
            "map_local_item must attach residency_lost_detail's hint to the item error, not \
             just the bare LMStudio error: {err_text}"
        );
        mock.assert_hits(1);
    }


    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn dispatch_single_shot_local_streaming_drop_path_error_bookend_carries_the_namespaced_identifier() {
        // A 400 makes `run_single_shot` return early, so `StepBookend`'s Drop writes the abort record.
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(400).header("content-type", "application/json").json_body(json!({
                "error": { "message": "Model \"darkmux:qwen3-4b\" not found" },
            }));
        });

        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }

        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi" }));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), 
            Some(tx),
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );
        let result = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx);
        drop(ctx);

        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }

        result.expect_err("the mocked 400 must surface as an Err — this test needs the drop path, not the clean one");
        mock.assert_hits(1);

        let emitted: Vec<darkmux_flow::FlowRecord> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .collect();
        let error_bookends: Vec<&darkmux_flow::FlowRecord> =
            emitted.iter().filter(|r| r.action == darkmux_flow::FlowAction::DispatchError).collect();
        assert_eq!(
            error_bookends.len(),
            1,
            "expected exactly the drop-emitted error bookend (no start-only or double-emit): \
             {emitted:?}"
        );
        assert_eq!(
            error_bookends[0].model.as_deref(),
            Some("darkmux:qwen3-4b"),
            "the DROP-PATH error bookend must carry the namespaced identifier the dispatch \
             actually addressed, not the bare config.model: {:?}",
            error_bookends[0]
        );
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn a_failed_single_shot_call_writes_its_own_error_into_the_execution_terminal() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(400).header("content-type", "application/json").json_body(json!({
                "error": { "message": "Model \"darkmux:qwen3-4b\" not found" },
            }));
        });
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }
        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi" }));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(),
            Some(tx),
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );
        let result = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx);
        drop(ctx);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
        let err = format!("{:#}", result.expect_err("the mocked 400 fails the step"));
        mock.assert_hits(1);
        let terminal = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .find(|r| r.action == darkmux_flow::FlowAction::DispatchError)
            .expect("the execution has a terminal");
        let payload = terminal.payload_json();
        let recorded = payload["error"].as_str().unwrap_or_default();
        assert!(!recorded.contains("early return or panic"), "the guard's fallback, not the cause: {payload}");
        assert!(recorded.contains("not found"), "names the failure the step returned ({err}): {payload}");
        assert!(payload["wall_ms"].is_u64(), "how long the call ran: {payload}");
    }

    #[test]
    fn a_step_bookend_stamps_its_abort_terminal_when_it_writes_it() {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(),
            Some(tx),
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );
        let s = step("s1", "dispatch.single_shot", json!({ "model": "m", "user": "hi" }));
        let session = crate::test_session("sess-3121");
        let execution = ExecutionId::mint();
        let records = ExecutionBookends {
            kind: "dispatch.single_shot",
            session: &session,
            execution: &execution,
            step: &s,
            model: "m",
            endpoint_label: None,
            beats: false,
        };
        let mut start = records.record(darkmux_flow::Level::Info, darkmux_flow::Payload::DispatchStart(records.start_payload(None)));
        start.ts = "2000-01-01T00:00:00Z".to_string();
        let mut abort = records.record(
            darkmux_flow::Level::Error,
            darkmux_flow::Payload::DispatchError(records.end_payload(0)),
        );
        abort.ts = "2000-01-01T00:00:00Z".to_string();
        drop(StepBookend::new(Some(&ctx), start, abort));
        drop(ctx);
        let terminal = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .find(|r| r.action == darkmux_flow::FlowAction::DispatchError)
            .expect("the dropped guard writes its terminal");
        let written = darkmux_flow::parse_ts_utc(&terminal.ts).expect("a record ts");
        let now = darkmux_flow::parse_ts_utc(&darkmux_flow::ts_utc_now()).unwrap();
        assert!(now - written <= 5, "stamped at write time, not at open: {}", terminal.ts);
    }

    #[serial_test::serial]
    #[test]
    fn dispatch_map_local_streaming_drop_path_error_bookend_carries_the_namespaced_identifier() {
        // A panic in the override seam is the only route to `StepBookend`'s Drop for a map. LOCAL, since only there
        // does `wire_model` differ from the bare `config.model` (#2570).
        let ovr: MapDispatchOverride =
            Arc::new(|_call: &OverrideDispatchCall<'_>| -> Result<crate::single_shot::SingleShotReply> {
                panic!("deliberate panic — this test needs run_map to exit via unwind, not `?`, \
                        to exercise StepBookend's Drop-emitted record");
            });

        let s = map_step(json!({
            "model": "qwen3-4b",
            "user_template": "check {item}",
            "collection": ["a"],
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), 
            Some(tx),
            Some(ovr),
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx)
        }));
        drop(ctx);

        assert!(
            result.is_err(),
            "the override's panic must propagate out of run_streaming — this test needs the \
             UNWIND path, not a caught error, to reach StepBookend's Drop"
        );

        let emitted: Vec<darkmux_flow::FlowRecord> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .collect();
        let error_bookends: Vec<&darkmux_flow::FlowRecord> =
            emitted.iter().filter(|r| r.action == darkmux_flow::FlowAction::DispatchError).collect();
        assert_eq!(
            error_bookends.len(),
            1,
            "expected exactly the drop-emitted error bookend (no clean complete — run_map \
             panicked before reaching bookend.close): {emitted:?}"
        );
        assert_eq!(
            error_bookends[0].model.as_deref(),
            Some("darkmux:qwen3-4b"),
            "the DROP-PATH error bookend must carry the namespaced identifier the map step \
             actually addresses, not the bare config.model: {:?}",
            error_bookends[0]
        );
    }

    #[test]
    fn a_step_message_names_the_workspace_as_its_model_sees_it() {
        use darkmux_sandbox::BackendKind;
        let dir = tempfile::TempDir::new().unwrap();
        let msg = "mounted at `${WORKSPACE_ROOT}/<source>`, so `${WORKSPACE_ROOT}/<source>/src/x.ts`";
        assert_eq!(
            expand_workspace_root(msg, Some(BackendKind::Docker), Some(dir.path())),
            "mounted at `/workspace/<source>`, so `/workspace/<source>/src/x.ts`"
        );
        for kind in [BackendKind::Seatbelt, BackendKind::Landlock] {
            assert_eq!(
                expand_workspace_root(msg, Some(kind), Some(dir.path())),
                "mounted at `./<source>`, so `./<source>/src/x.ts`",
                "{kind:?}"
            );
        }
        let plain = "a user's own message names /workspace";
        assert_eq!(expand_workspace_root(plain, Some(BackendKind::Seatbelt), Some(dir.path())), plain);
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_internal_expands_the_workspace_placeholder_through_the_selection() {
        let dir = TempDir::new().unwrap();
        let cfg = json!({"role_id": "coder", "workdir": dir.path().display().to_string(),
            "message": "read `${WORKSPACE_ROOT}/<source>/x`"});
        let opts_now = || dispatch_opts_for(&step("s1", "dispatch.internal", cfg.clone()), &empty_task(), &BTreeMap::new(), &StepRunCtx::for_test()).unwrap();
        let docker = opts_now();
        assert_eq!(docker.message, "read `/workspace/<source>/x`");
        assert_eq!(docker.sandbox.and_then(Result::ok).map(|s| s.kind), Some(darkmux_sandbox::BackendKind::Docker));
        // A refused read is handed on as the refusal, never dropped to
        // `None` (which the dispatch would answer with a second read).
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        unsafe { std::env::set_var("DARKMUX_SANDBOX", "podman") };
        let refused = opts_now().sandbox;
        unsafe {
            match &prev { Some(v) => std::env::set_var("DARKMUX_SANDBOX", v), None => std::env::remove_var("DARKMUX_SANDBOX") }
        }
        assert!(matches!(&refused, Some(Err(why)) if why.contains("podman")), "{refused:?}");
        if !darkmux_sandbox::SeatbeltBackend::available() {
            return;
        }
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        unsafe { std::env::set_var("DARKMUX_SANDBOX", "seatbelt") };
        let seatbelt_opts = opts_now();
        let seatbelt = seatbelt_opts.message;
        unsafe {
            match prev { Some(v) => std::env::set_var("DARKMUX_SANDBOX", v), None => std::env::remove_var("DARKMUX_SANDBOX") }
        }
        assert_eq!(seatbelt, "read `./<source>/x`");
        assert_eq!(seatbelt_opts.sandbox.and_then(Result::ok).map(|s| s.kind), Some(darkmux_sandbox::BackendKind::Seatbelt));
    }

    #[test]
    fn the_shipped_mod_writer_messages_use_the_workspace_placeholder() {
        for name in ["review.json", "crawl.json"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/builtin/mission-configs").join(name);
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("${WORKSPACE_ROOT}/<source>"), "{name}");
            assert!(!text.contains("`/workspace/<source>"), "{name} still names the container path");
        }
    }

    const SUMMARY_WITH_HOST_PATHS: &str = r#"{"finding_refs":[{"key":"exec-1/1","id":"exec-1-1","rule":"r","tree_root":"/Users/op/.darkmux/runs/m/tree"}],"units":[{"out_dir":"/Users/op/.darkmux/runs/m/out"}]}"#;

    #[test]
    fn a_grown_steps_message_never_carries_its_grow_sources_output() {
        let cfg = json!({"role_id": "coder", "message": "propose the mod",
            "grown_from": {"task": "summary", "item": "exec-1-1", "index": 0}});
        let mut input = BTreeMap::new();
        input.insert("summary".to_string(), SUMMARY_WITH_HOST_PATHS.to_string());
        input.insert("notes".to_string(), "keep me".to_string());
        let opts = dispatch_opts_for(&step("s1", "dispatch.internal", cfg), &empty_task(), &input, &StepRunCtx::for_test()).unwrap();
        assert!(!opts.message.contains("/Users/op") && !opts.message.contains("tree_root"), "{}", opts.message);
        assert!(opts.message.contains("keep me") && opts.message.ends_with("propose the mod"), "{}", opts.message);
        let plain = dispatch_opts_for(&step("s1", "dispatch.internal", json!({"role_id": "coder", "message": "m"})), &empty_task(), &input, &StepRunCtx::for_test()).unwrap();
        assert!(plain.message.contains("tree_root"), "{}", plain.message);
    }

    #[test]
    fn no_shipped_dispatch_is_fed_a_host_artifact() {
        use crate::mission_config::{grow::grow_task, MissionConfig};
        const COMPOSING: [&str; 3] = ["dispatch.internal", "dispatch.single_shot", "dispatch.map"];
        let shipped = crate::mission_config::load::embedded_all();
        let on_disk = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/mission-configs"))
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "json"))
            .count();
        assert_eq!(shipped.len(), on_disk, "every shipped mission config is embedded, so none is skipped here");
        for (name, text) in shipped {
            let config: MissionConfig = serde_json::from_str(text).unwrap();
            for task in config.phases.iter().flat_map(|p| &p.tasks) {
                if !task.steps.iter().any(|s| COMPOSING.contains(&s.kind.as_str())) {
                    continue;
                }
                let from = task.grow.as_ref().map(|g| g.from.clone());
                for dep in task.depends_on.iter().chain(task.reads.iter()) {
                    assert_eq!(Some(dep), from.as_ref(), "{name}: `{}` composes `{dep}`'s output into a model message", task.id);
                }
                let Some(spec) = task.grow.as_ref() else { continue };
                let item = json!({ "id": "f1", "key": "exec-1/1", "rule": "r", "tree_root": "/Users/op/.darkmux/runs/m/tree" });
                let growth = grow_task(task, spec, &[item], SUMMARY_WITH_HOST_PATHS).unwrap();
                let mut input = BTreeMap::new();
                input.insert(spec.from.clone(), SUMMARY_WITH_HOST_PATHS.to_string());
                let copy = &growth.tasks[0];
                for s in copy.steps.iter().filter(|s| s.kind == "dispatch.internal") {
                    let mut config = s.config.clone();
                    config.as_object_mut().unwrap().remove("brief_refs");
                    let mut t = empty_task();
                    t.role_id = copy.role_id.clone();
                    let opts = dispatch_opts_for(&step(&s.id, &s.kind, config), &t, &input, &StepRunCtx::for_test()).unwrap();
                    assert!(!opts.message.contains("/Users/op"), "{name}: `{}`: {}", copy.id, opts.message);
                    assert!(opts.message.contains("A finding recorded earlier"), "{name}: the copy's own message: {}", opts.message);
                }
            }
        }
    }

    #[test]
    fn a_dependency_envelope_reaches_the_model_without_its_file_list() {
        let envelope = serde_json::json!({
            "result": "stop",
            "workspace_changes": {"method": "snapshot", "files_changed": 1, "not_measured": null, "lines_added": 1,
                "lines_removed": 0, "excluded": [], "files": [{"path": "customer-acme.csv", "change": "added",
                "lines_added": 1, "lines_removed": 0}], "files_omitted": 0}
        })
        .to_string();
        let input: BTreeMap<String, String> =
            [("code".to_string(), envelope), ("note".to_string(), "plain text".to_string())].into_iter().collect();
        let composed = compose_message("base", &model_inputs(&step("s", "dispatch.internal", serde_json::json!({})), &input));
        assert!(!composed.contains("customer-acme"), "{composed}");
        assert!(composed.contains("\"files_changed\":1"), "the counts stay: {composed}");
        assert!(composed.contains("plain text"));
    }

    #[test]
    fn compose_message_with_no_input_returns_base_unchanged() {
        let input = BTreeMap::new();
        assert_eq!(compose_message("hello", &input), "hello");
    }

    #[test]
    fn compose_message_prepends_dependency_outputs_in_key_order() {
        let mut input = BTreeMap::new();
        input.insert("b-step".to_string(), "B output".to_string());
        input.insert("a-step".to_string(), "A output".to_string());
        let composed = compose_message("base task", &input);
        let a_pos = composed.find("A output").unwrap();
        let b_pos = composed.find("B output").unwrap();
        let base_pos = composed.find("base task").unwrap();
        assert!(a_pos < b_pos, "a-step sorts before b-step (BTreeMap key order)");
        assert!(b_pos < base_pos, "dependency output precedes the base message");
    }

    #[test]
    fn parse_failed_verifiers_extracts_from_envelope() {
        let stdout = r#"{"failed_tool_invocations":[{"command":"cargo test","reason":"not found"}]}"#;
        let out = parse_failed_verifiers(stdout);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].command, "cargo test");
        assert_eq!(out[0].reason, "not found");
    }

    #[test]
    fn parse_failed_verifiers_empty_on_no_field() {
        let stdout = r#"{"status":"ok"}"#;
        assert!(parse_failed_verifiers(stdout).is_empty());
    }

    #[test]
    fn parse_failed_verifiers_empty_on_garbage() {
        assert!(parse_failed_verifiers("not json at all").is_empty());
    }

    #[test]
    fn raw_dispatch_outcome_round_trips_through_json() {
        let original = RawDispatchOutcome {
            exit_code: 2,
            stdout: "some output".to_string(),
            stderr: "some warning".to_string(),
            session_id: crate::test_session("123-0"),
            execution_id: None,
            out_dir: Some(std::path::PathBuf::from("/tmp/darkmux-out")),
        };
        let json = serde_json::to_string(&original).unwrap();
        let back: RawDispatchOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(back.exit_code, 2);
        assert_eq!(back.stdout, "some output");
        assert_eq!(back.stderr, "some warning");
        assert_eq!(back.session_id, crate::test_session("123-0"));
        assert_eq!(back.out_dir, Some(std::path::PathBuf::from("/tmp/darkmux-out")));
    }

    #[test]
    fn raw_dispatch_outcome_out_dir_omitted_when_none() {
        let original = RawDispatchOutcome {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            session_id: crate::test_session("s"),
            execution_id: None,
            out_dir: None,
        };
        let json = serde_json::to_string(&original).unwrap();
        assert!(!json.contains("out_dir"), "None out_dir must not serialize a key: {json}");
        let back: RawDispatchOutcome = serde_json::from_str(&json).unwrap();
        assert_eq!(back.out_dir, None);
    }


    #[test]
    fn parse_failed_verifiers_falls_back_to_last_line() {
        let stdout = "some leading log noise\n{\"failed_tool_invocations\":[{\"command\":\"pytest\",\"reason\":\"toolchain missing\"}]}";
        let out = parse_failed_verifiers(stdout);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].command, "pytest");
    }

    #[test]
    fn dispatch_internal_requires_role_id() {
        let s = step("s1", "dispatch.internal", json!({"message": "hi"}));
        let err = DispatchInternalStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("config.role_id"), "{err}");
    }

    #[test]
    fn dispatch_single_shot_requires_model() {
        let s = step("s1", "dispatch.single_shot", json!({"user": "hi"}));
        let err = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("missing required key `config.model`"), "{err}");
    }

    #[test]
    fn procedural_shell_requires_command() {
        let s = step("s1", "procedural.shell", json!({}));
        let err = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("missing required key `config.command`"), "{err}");
    }

    #[test]
    // Serial: no `cwd`/`workdir`, so it reads the process cwd (see `CwdGuard`).
    #[serial_test::serial]
    fn procedural_shell_runs_and_captures_stdout() {
        let s = step("s1", "procedural.shell", json!({"command": "echo hello-shell"}));
        let out = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert!(out.output.contains("hello-shell"));
    }

    #[test]
    // Serial: no `cwd`/`workdir`, so it reads the process cwd (see `CwdGuard`).
    #[serial_test::serial]
    fn procedural_shell_nonzero_exit_is_an_error() {
        let s = step("s1", "procedural.shell", json!({"command": "exit 3"}));
        let err = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("exited with"), "{err}");
    }

    #[test]
    // Serial: scopes `DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS` and reads the process cwd (see `CwdGuard`).
    #[serial_test::serial]
    fn procedural_shell_past_the_deadline_is_killed_and_errors_with_the_bound() {
        let k = "DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS";
        let prev = std::env::var(k).ok();
        unsafe { std::env::set_var(k, "2") };
        let s = step("s1", "procedural.shell", json!({"command": "sleep 300"}));
        let started = std::time::Instant::now();
        let err = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        let elapsed = started.elapsed();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        assert!(elapsed < std::time::Duration::from_secs(20), "must return at its bound, took {elapsed:?}");
        assert!(err.to_string().contains("exceeded 2s"), "{err}");
    }

    #[test]
    // Serial: no `cwd`/`workdir`, so it reads the process cwd (see `CwdGuard`).
    #[serial_test::serial]
    fn procedural_shell_exposes_dependency_output_as_env_var() {
        let mut input = BTreeMap::new();
        input.insert("upstream-step".to_string(), "value-from-upstream".to_string());
        let s = step(
            "s1",
            "procedural.shell",
            json!({"command": "echo $DARKMUX_STEP_INPUT_UPSTREAM_STEP"}),
        );
        let out = ProceduralShellStepKind.run(&s, &empty_task(), &input, &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert!(out.output.contains("value-from-upstream"), "got: {}", out.output);
    }

    #[test]
    // (#2532) Reads the process cwd through `resolve_shell_cwd`'s ambient tier.
    #[serial_test::serial]
    fn procedural_shell_hands_an_input_too_large_for_the_environment_over_in_a_file() {
        let big = format!("first-line\n{}\nlast-line", "z".repeat(2 * 1024 * 1024));
        let input = BTreeMap::from([("upstream-step".to_string(), big.clone())]);
        let command = r#"f="$DARKMUX_STEP_INPUTS_DIR/UPSTREAM_STEP"; printf 'bytes=%s\n' "$(wc -c < "$f" | tr -d ' ')"; tail -n 1 "$f"; echo; printf 'var=%s' "${DARKMUX_STEP_INPUT_UPSTREAM_STEP-unset}""#;
        let s = step("s1", "procedural.shell", json!({"command": command}));
        let out = ProceduralShellStepKind
            .run(&s, &empty_task(), &input, &crate::step_kinds::StepRunCtx::for_test())
            .expect("a large input must not fail the step's spawn");
        assert!(out.output.contains(&format!("bytes={}", big.len())), "the file holds the whole input: {}", out.output);
        assert!(out.output.contains("last-line"), "{}", out.output);
        assert!(out.output.ends_with("var=unset"), "the variable is unset, not a stand-in: {}", out.output);
    }

    #[test]
    // (#2532) Reads the process cwd through `resolve_shell_cwd`'s ambient tier.
    #[serial_test::serial]
    fn procedural_shell_an_unset_large_input_fails_a_required_reference_and_its_file_has_it() {
        let log = format!("{}\ntest result: FAILED\n", "ok line\n".repeat(2 * 1024 * 1024 / 8));
        let input = BTreeMap::from([("tests".to_string(), log)]);
        let ctx = crate::step_kinds::StepRunCtx::for_test();
        let required = step("s1", "procedural.shell", json!({"command": r#"printf %s "${DARKMUX_STEP_INPUT_TESTS:?}" | grep -c FAILED"#}));
        let err = ProceduralShellStepKind.run(&required, &empty_task(), &input, &ctx).unwrap_err();
        assert!(err.to_string().contains("DARKMUX_STEP_INPUT_TESTS"), "the shell names the unset variable: {err}");
        let from_file = step("s2", "procedural.shell", json!({"command": r#"grep -c FAILED "$DARKMUX_STEP_INPUTS_DIR/TESTS""#}));
        let out = ProceduralShellStepKind.run(&from_file, &empty_task(), &input, &ctx).unwrap();
        assert_eq!(out.output.trim(), "1");
    }

    #[test]
    // (#2532) Reads the process cwd through `resolve_shell_cwd`'s ambient tier.
    #[serial_test::serial]
    fn procedural_shell_writes_every_input_to_its_file_as_well_as_the_environment() {
        let input = BTreeMap::from([("upstream-step".to_string(), "value-from-upstream\nsecond line".to_string())]);
        let command = r#"[ "$(cat "$DARKMUX_STEP_INPUTS_DIR/UPSTREAM_STEP")" = "$DARKMUX_STEP_INPUT_UPSTREAM_STEP" ] && printf same"#;
        let s = step("s1", "procedural.shell", json!({"command": command}));
        let out = ProceduralShellStepKind.run(&s, &empty_task(), &input, &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert_eq!(out.output, "same");
    }

    #[test]
    #[cfg(unix)]
    fn step_inputs_are_owner_only_and_removed_after_the_command() {
        use std::os::unix::fs::PermissionsExt as _;
        let input = BTreeMap::from([("dep".to_string(), "secret".to_string())]);
        let mut cmd = std::process::Command::new("true");
        let budget = InputEnvBudget { per: usize::MAX, total: usize::MAX };
        let dir = export_step_inputs(&step("s1", "procedural.shell", json!({})), &mut cmd, &input, budget).unwrap()._dir.expect("a directory");
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.0), 0o700, "the directory");
        assert_eq!(mode(&dir.0.join("DEP")), 0o600, "the file");
        let path = dir.0.clone();
        drop(dir);
        assert!(!path.exists(), "removed after the command");
        assert!(export_step_inputs(&step("s1", "procedural.shell", json!({})), &mut cmd, &BTreeMap::new(), budget).unwrap()._dir.is_none(), "no inputs, no directory");
    }

    #[test]
    // (#2532) Reads the process cwd through `resolve_shell_cwd`'s ambient tier.
    #[serial_test::serial]
    fn procedural_shell_output_past_the_cap_is_recorded_with_a_cut_note() {
        let command = r#"printf 'start\n'; head -c 2000000 /dev/zero | tr '\0' x; printf '\nverdict: ok'"#;
        let s = step("s1", "procedural.shell", json!({"command": command}));
        let out = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let cap = crate::bounded_command::OUTPUT_CAP_BYTES;
        assert!(out.output.len() <= cap + 512, "kept {} bytes", out.output.len());
        assert!(out.output.starts_with("start\n") && out.output.ends_with("verdict: ok"), "head and tail survive");
        assert!(out.output.contains(&format!("cut {} bytes from the middle of stdout", "start\n".len() + 2_000_000 + "\nverdict: ok".len() - cap)), "no cut note");
        assert!(out.degraded.is_some(), "an incomplete output is recorded as degraded");
    }

    #[test]
    fn inputs_too_large_for_the_environment_are_picked() {
        let input = BTreeMap::from([
            ("a".to_string(), "x".repeat(4)),
            ("b".to_string(), "x".repeat(5)),
            ("c".to_string(), "x".repeat(4)),
            ("d".to_string(), "x".repeat(2)),
            ("e".to_string(), "x".to_string()),
        ]);
        let budget = |per, total| InputEnvBudget { per, total };
        let too_large: Vec<_> = inputs_too_large_for_env(&input, budget(4, 7)).into_iter().collect();
        assert_eq!(too_large, ["b", "c"], "b is over 4; c would make 8 of 7; d makes 6, e makes 7 exactly");
        assert!(inputs_too_large_for_env(&input, budget(5, 16)).is_empty(), "everything fits: 16 of 16");
        let per_only: Vec<_> = inputs_too_large_for_env(&input, budget(4, 100)).into_iter().collect();
        assert_eq!(per_only, ["b"], "the per-input limit applies with room left in the total");
    }

    #[test]
    // (#2532) Reads the process cwd through `resolve_shell_cwd`'s ambient tier.
    #[serial_test::serial]
    fn procedural_shell_unsets_inputs_past_the_environments_total() {
        let input: BTreeMap<String, String> = (0..40).map(|i| (format!("dep-{i:02}"), "y".repeat(100 * 1024))).collect();
        let command = r#"printf '%s %s ' "${#DARKMUX_STEP_INPUT_DEP_00}" "${DARKMUX_STEP_INPUT_DEP_39-unset}"; ls "$DARKMUX_STEP_INPUTS_DIR" | wc -l | tr -d ' '"#;
        let s = step("s1", "procedural.shell", json!({"command": command}));
        let out = ProceduralShellStepKind
            .run(&s, &empty_task(), &input, &crate::step_kinds::StepRunCtx::for_test())
            .expect("many inputs must not fail the step's spawn");
        assert_eq!(out.output.trim(), format!("{} unset 40", 100 * 1024));
    }

    #[test]
    fn the_input_budget_sits_under_the_platforms_limits() {
        use darkmux_platform::ExecEnvLimits;
        let linux = input_env_budget(ExecEnvLimits { per_string: Some(128 * 1024), total: Some(2 * 1024 * 1024) });
        assert_eq!(linux, InputEnvBudget { per: 120 * 1024, total: 1536 * 1024 });
        let mac = input_env_budget(ExecEnvLimits { per_string: None, total: Some(1024 * 1024) });
        assert_eq!(mac, InputEnvBudget { per: usize::MAX, total: 768 * 1024 });
        assert_eq!(input_env_budget(ExecEnvLimits::default()), InputEnvBudget { per: usize::MAX, total: usize::MAX });
    }

    #[test]
    // (#2532) Reads the process cwd through `resolve_shell_cwd`'s ambient tier.
    #[serial_test::serial]
    fn procedural_shell_a_100_kib_input_still_reaches_a_bare_variable() {
        let log = format!("{}\ntest result: FAILED\n", "ok line\n".repeat(100 * 1024 / 8));
        let input = BTreeMap::from([("tests".to_string(), log)]);
        let s = step("s1", "procedural.shell", json!({"command": REVIEWER_PROBE}));
        let err = ProceduralShellStepKind.run(&s, &empty_task(), &input, &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("exited with Some(1)"), "{err}");
    }

    const REVIEWER_PROBE: &str = r#"if printf %s "$DARKMUX_STEP_INPUT_TESTS" | grep -q FAILED; then exit 1; fi; echo tests-green"#;

    #[test]
    // (#2532) Reads the process cwd through `resolve_shell_cwd`'s ambient tier.
    #[serial_test::serial]
    fn procedural_shell_naming_an_unset_input_is_degraded_and_reading_the_file_is_not() {
        let log = format!("{}\ntest result: FAILED\n", "ok line\n".repeat(2 * 1024 * 1024 / 8));
        let input = BTreeMap::from([("tests".to_string(), log)]);
        let ctx = crate::step_kinds::StepRunCtx::for_test();
        let probe = ProceduralShellStepKind.run(&step("s1", "procedural.shell", json!({"command": REVIEWER_PROBE})), &empty_task(), &input, &ctx).unwrap();
        assert_eq!(probe.output.trim(), "tests-green");
        let reason = probe.degraded.expect("naming an unset input degrades the step");
        assert!(reason.contains("DARKMUX_STEP_INPUT_TESTS") && reason.contains("$DARKMUX_STEP_INPUTS_DIR/TESTS"), "{reason}");
        let file_only = r#"if grep -q FAILED "$DARKMUX_STEP_INPUTS_DIR/TESTS"; then echo saw-failure; fi"#;
        let read = ProceduralShellStepKind.run(&step("s2", "procedural.shell", json!({"command": file_only})), &empty_task(), &input, &ctx).unwrap();
        assert_eq!((read.output.trim(), read.degraded), ("saw-failure", None));
    }

    #[test]
    fn an_unset_input_counts_only_when_the_command_names_it() {
        assert!(names_variable("echo ${X_A:?}", "X_A") && names_variable("echo $X_A", "X_A"));
        assert!(!names_variable("echo $X_AB $X_A_2", "X_A"));
        let s = step("s1", "procedural.shell", json!({}));
        let unset = [("X_A".to_string(), "A".to_string()), ("X_B".to_string(), "B".to_string())];
        let reason = unset_inputs_reason(&s, "cat \"$X_B\"", &unset).unwrap();
        assert!(reason.contains("`X_B`") && reason.contains("/B") && !reason.contains("X_A"), "{reason}");
        assert_eq!(unset_inputs_reason(&s, "cat \"$DARKMUX_STEP_INPUTS_DIR/A\"", &unset), None);
        assert_eq!(either_reason(Some("a".into()), Some("b".into())).as_deref(), Some("a; b"));
        assert_eq!(either_reason(None, Some("b".into())).as_deref(), Some("b"));
        assert_eq!(either_reason(None, None), None);
    }

    #[test]
    fn shell_outcome_maps_every_bounded_result() {
        use crate::bounded_command::{Bounded, OutputCut};
        let s = step("s1", "procedural.shell", json!({}));
        let finished = |success| Bounded::Finished { success, code: Some(if success { 0 } else { 3 }), stdout: b"out".to_vec(), stderr: b"err".to_vec() };
        let ok = shell_outcome(&s, None, finished(true), OutputCut::default(), None).unwrap();
        assert_eq!((ok.output.as_str(), ok.degraded), ("out", None));
        let named = shell_outcome(&s, None, finished(true), OutputCut::default(), Some("reads `X`".into())).unwrap();
        assert_eq!(named.degraded.as_deref(), Some("reads `X`"), "an unset input the command names degrades it");
        let only_stderr_cut = shell_outcome(&s, None, finished(true), OutputCut { stdout: 0, stderr: 9 }, None).unwrap();
        assert_eq!(only_stderr_cut.degraded, None, "stderr is not the step's output");
        let cut = shell_outcome(&s, None, finished(true), OutputCut { stdout: 42, stderr: 0 }, None).unwrap();
        let reason = cut.degraded.expect("a cut output is degraded");
        assert!(reason.contains("42 bytes") && reason.contains(&crate::bounded_command::OUTPUT_CAP_BYTES.to_string()), "{reason}");
        let failed = shell_outcome(&s, None, finished(false), OutputCut::default(), None).unwrap_err().to_string();
        assert!(failed.contains("exited with Some(3)") && failed.contains("stdout: out") && failed.contains("stderr: err"), "{failed}");
        let timed_out = shell_outcome(&s, None, Bounded::TimedOut { seconds: 7 }, OutputCut::default(), None).unwrap_err().to_string();
        assert!(timed_out.contains("exceeded 7s") && timed_out.contains("step_command_timeout_seconds"), "{timed_out}");
        let interrupted = shell_outcome(&s, None, Bounded::Interrupted, OutputCut::default(), None).unwrap_err().to_string();
        assert!(interrupted.contains(darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL), "{interrupted}");
        let gone = || Bounded::SpawnFailed(std::io::Error::from(std::io::ErrorKind::NotFound));
        let inherited = format!("{:#}", shell_outcome(&s, None, gone(), OutputCut::default(), None).unwrap_err());
        assert!(inherited.contains("<inherited from the process>"), "{inherited}");
        let named = format!("{:#}", shell_outcome(&s, Some(std::path::Path::new("/gone/dir")), gone(), OutputCut::default(), None).unwrap_err());
        assert!(named.contains("/gone/dir"), "{named}");
    }

    #[test]
    // Serial: no `cwd`/`workdir`, so it reads the process cwd (see `CwdGuard`).
    #[serial_test::serial]
    fn procedural_shell_exports_the_running_darkmux_binarys_path() {
        let s = step("s1", "procedural.shell", json!({"command": "printf %s \"${DARKMUX_BIN:-}\""}));
        let out = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let seen = std::path::PathBuf::from(out.output.trim());
        assert!(
            seen.is_absolute() && seen.exists(),
            "DARKMUX_BIN must name the running binary by absolute path, got {:?}",
            out.output
        );
        assert_eq!(
            seen,
            std::env::current_exe().unwrap(),
            "and it must be THIS process's binary, never a PATH lookup"
        );
    }

    /// Changes the process cwd for the test and restores it on drop. Every test that reads OR writes the cwd must be
    /// `#[serial_test::serial]`: find the readers by panicking in `resolve_shell_cwd`'s ambient branch and running the crate.
    struct CwdGuard {
        prev: std::path::PathBuf,
    }

    impl CwdGuard {
        fn enter(dir: &std::path::Path) -> Self {
            let prev = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            Self { prev }
        }
    }

    impl Drop for CwdGuard {
        /// A failed restore is fatal: later cwd readers would fail for an unrelated reason. `panicking()` avoids a double panic.
        fn drop(&mut self) {
            if let Err(e) = std::env::set_current_dir(&self.prev) {
                let msg = format!("CwdGuard could not restore the process cwd to {}: {e}", self.prev.display());
                if std::thread::panicking() {
                    eprintln!("{msg}");
                } else {
                    panic!("{msg}");
                }
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn procedural_shell_removed_ambient_cwd_is_refused_not_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = CwdGuard::enter(dir.path());
        std::fs::remove_dir(dir.path()).unwrap();
        // getcwd() now fails (ENOENT) even though nothing has chdir'd away.

        let s = step("s1", "procedural.shell", json!({"command": "echo should-not-run"}));
        let err = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(
            err.to_string().contains("no longer exists"),
            "expected a refusal naming the missing directory, got: {err}"
        );
    }

    #[test]
    // Reads the process cwd by construction, so it is serialized against the guard that deletes it.
    #[serial_test::serial]
    fn procedural_shell_valid_ambient_cwd_still_works_with_no_config() {
        let s = step("s1", "procedural.shell", json!({"command": "echo still-fine"}));
        let out = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert!(out.output.contains("still-fine"));
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn a_shell_step_in_a_directory_it_names_leaves_the_callers_repository_alone() {
        darkmux_types::run_in_own_process!();
        use darkmux_types::host_git::fixture::{assert_unchanged, enter_a_hook_of, files_under, git, repository_at};
        let dir = tempfile::tempdir().unwrap();
        let (user, other) = (dir.path().join("user"), dir.path().join("other"));
        repository_at(&user);
        repository_at(&other);
        std::fs::write(other.join("new.txt"), "new\n").unwrap();
        let before = files_under(&user);
        enter_a_hook_of(&user);

        let commits = "git add -A && git -c user.name=t -c user.email=t@example.com commit --allow-empty -qm step";
        let mut in_its_task = empty_task();
        in_its_task.workdir = Some(other.clone());
        for (task, config) in [
            (empty_task(), json!({"command": commits, "cwd": other})),
            (in_its_task, json!({"command": commits})),
        ] {
            let s = step("s1", "procedural.shell", config);
            ProceduralShellStepKind.run(&s, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        }
        assert_unchanged(&user, &before, "a shell step");
        assert_eq!(git(&other, &["log", "--format=%s"]), "step\nstep\none\n");
        assert_eq!(git(&other, &["ls-files"]), "a.txt\nnew.txt\n");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn a_shell_step_keeps_the_callers_repository_when_it_names_no_directory_and_its_own_when_it_names_one() {
        darkmux_types::run_in_own_process!();
        let [dir, elsewhere] = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        darkmux_types::host_git::fixture::repository_at(dir.path());
        let _guard = CwdGuard::enter(dir.path());
        let callers = dir.path().join(".git").display().to_string();
        // SAFETY: serial, in a process of its own.
        unsafe { std::env::set_var("GIT_DIR", &callers) };
        let prints = "printf %s \"$GIT_DIR\"";
        for (config, want) in [
            (json!({"command": prints}), callers.as_str()),
            (json!({"command": prints, "cwd": dir.path()}), callers.as_str()),
            (json!({"command": prints, "cwd": elsewhere.path()}), ""),
            (json!({"command": prints, "cwd": elsewhere.path(), "env": {"GIT_DIR": "/declared/.git"}}), "/declared/.git"),
        ] {
            let s = step("s1", "procedural.shell", config.clone());
            let out = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
            assert_eq!(out.output, want, "{config}");
        }
    }

    /// Does NOT claim it fixes the shipped `wait-for-mod-step`: that command has no cwd dependency (#2532).
    #[serial_test::serial]
    #[test]
    fn procedural_shell_step_config_workdir_key_sets_the_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let s = step(
            "s1",
            "procedural.shell",
            json!({"command": "pwd", "workdir": dir.path().to_str().unwrap()}),
        );
        let out = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert_eq!(
            std::fs::canonicalize(out.output.trim()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[serial_test::serial]
    #[test]
    fn procedural_shell_env_values_reach_the_command_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("injected");
        let evil = format!("0';touch {};#", marker.display());
        let s = step(
            "s1",
            "procedural.shell",
            json!({
                "command": "printf '%s' \"$DARKMUX_TEST_VALUE\"",
                "env": {"DARKMUX_TEST_VALUE": evil},
            }),
        );
        let out = ProceduralShellStepKind
            .run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        assert_eq!(out.output, evil);
        assert!(!marker.exists(), "the value was run as shell");
    }

    #[serial_test::serial]
    #[test]
    fn procedural_shell_task_workdir_is_the_default_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let mut task = empty_task();
        task.workdir = Some(dir.path().to_path_buf());
        let s = step("s1", "procedural.shell", json!({"command": "pwd"}));
        let out = ProceduralShellStepKind.run(&s, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert_eq!(
            std::fs::canonicalize(out.output.trim()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[serial_test::serial]
    #[test]
    fn procedural_shell_task_workdir_outranks_a_step_config_workdir() {
        let task_dir = tempfile::tempdir().unwrap();
        let step_dir = tempfile::tempdir().unwrap();
        let mut task = empty_task();
        task.workdir = Some(task_dir.path().to_path_buf());
        let s = step(
            "s1",
            "procedural.shell",
            json!({"command": "pwd", "workdir": step_dir.path().to_str().unwrap()}),
        );
        let out = ProceduralShellStepKind.run(&s, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert_eq!(
            std::fs::canonicalize(out.output.trim()).unwrap(),
            std::fs::canonicalize(task_dir.path()).unwrap(),
            "the Task's `workdir` outranks a step config `workdir`, matching `dispatch_opts_for`"
        );
    }

    /// `src/acp_panel.rs`'s `apply_default_cwd` depends on this: it injects the panel session's directory as `cwd`.
    #[serial_test::serial]
    #[test]
    fn procedural_shell_step_cwd_outranks_the_task_workdir() {
        let task_dir = tempfile::tempdir().unwrap();
        let step_dir = tempfile::tempdir().unwrap();
        let mut task = empty_task();
        task.workdir = Some(task_dir.path().to_path_buf());
        let s = step(
            "s1",
            "procedural.shell",
            json!({"command": "pwd", "cwd": step_dir.path().to_str().unwrap()}),
        );
        let out = ProceduralShellStepKind.run(&s, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert_eq!(
            std::fs::canonicalize(out.output.trim()).unwrap(),
            std::fs::canonicalize(step_dir.path()).unwrap()
        );
    }

    #[test]
    fn procedural_shell_explicit_cwd_that_does_not_exist_is_refused() {
        let s = step(
            "s1",
            "procedural.shell",
            json!({"command": "echo hi", "cwd": "/definitely/not/a/real/darkmux/path/2532"}),
        );
        let err = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(rendered.contains("does not exist"), "{rendered}");
        assert!(rendered.contains("step config `cwd`"), "the refusal must name WHICH tier: {rendered}");
    }

    #[test]
    fn procedural_shell_cwd_through_a_symlink_is_refused_by_the_shared_validator() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let s = step("s1", "procedural.shell", json!({"command": "pwd", "cwd": link.to_str().unwrap()}));
        let err = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("symlink"),
            "the shared validator's symlink refusal must be what surfaces: {rendered}"
        );
    }

    #[test]
    fn procedural_shell_empty_cwd_says_the_key_is_empty() {
        let s = step("s1", "procedural.shell", json!({"command": "echo hi", "cwd": ""}));
        let err = ProceduralShellStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        let rendered = format!("{err:#}");
        assert!(rendered.contains("is set but empty"), "{rendered}");
    }

    #[test]
    fn procedural_noop_defaults_output_to_step_id() {
        let s = step("marker-step", "procedural.noop", json!(null));
        let out = ProceduralNoopStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert_eq!(out.output, "marker-step");
    }

    #[test]
    fn procedural_noop_honors_config_output_override() {
        let s = step("s1", "procedural.noop", json!({"output": "custom"}));
        let out = ProceduralNoopStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert_eq!(out.output, "custom");
    }

    // ── (#1402) Tier 1 display names ────────────────────────────────────

    #[test]
    fn tier1_display_names_match_the_spec() {
        assert_eq!(DispatchInternalStepKind.display_name(), "Dispatch");
        assert_eq!(DispatchSingleShotStepKind.display_name(), "Dispatch (single-shot)");
        assert_eq!(DispatchMapStepKind.display_name(), "Dispatch (map)");
        assert_eq!(ProceduralShellStepKind.display_name(), "Shell");
        assert_eq!(ProceduralNoopStepKind.display_name(), "No-op");
    }

    // ── (#1442) dispatch.map — the generic per-item map block ────────────

    fn map_step(config: serde_json::Value) -> Step {
        step("m1", "dispatch.map", config)
    }

    #[test]
    fn dispatch_map_requires_model() {
        // A non-empty collection reaches the model check; an empty one
        // short-circuits BEFORE it (tested separately), so give one item.
        let s = map_step(json!({ "user_template": "check {item}", "collection": ["a"] }));
        let err = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("missing required key `config.model`"), "{err}");
    }

    #[test]
    fn dispatch_map_requires_user_template_once_the_collection_is_non_empty() {
        let s = map_step(json!({ "model": "m", "collection": ["a"] }));
        let err = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("missing required key `config.user_template`"), "{err}");
    }

    #[test]
    fn map_item_text_substitutes_strings_verbatim_and_json_compactly() {
        assert_eq!(map_item_text(&json!("hello")), "hello");
        assert_eq!(map_item_text(&json!({ "id": "b1" })), r#"{"id":"b1"}"#);
        assert_eq!(map_item_text(&json!(42)), "42");
    }

    #[test]
    fn item_system_and_payload_only_overrides_for_the_full_system_and_item_shape() {
        let full = json!({ "system": "OVERRIDE", "item": "hello" });
        let (system, payload) = item_system_and_payload(&full);
        assert_eq!(system, Some("OVERRIDE"));
        assert_eq!(payload, &json!("hello"));

        let plain_string = json!("plain string");
        let (system, payload) = item_system_and_payload(&plain_string);
        assert_eq!(system, None);
        assert_eq!(payload, &plain_string);

        let unrelated_object = json!({ "id": "b1" });
        let (system, payload) = item_system_and_payload(&unrelated_object);
        assert_eq!(system, None, "an unrelated object is not mistaken for the override shape");
        assert_eq!(payload, &unrelated_object);

        let system_only = json!({ "system": "lonely" });
        let (system, payload) = item_system_and_payload(&system_only);
        assert_eq!(system, None, "a \"system\" key with no \"item\" sibling is not an override");
        assert_eq!(payload, &system_only);

        let extra_key = json!({ "system": "OVERRIDE", "item": "hello", "id": "b1" });
        let (system, payload) = item_system_and_payload(&extra_key);
        assert_eq!(system, None, "an object with the two keys PLUS extras is a plain item, not an override");
        assert_eq!(payload, &extra_key);

        let non_string_system = json!({ "system": 5, "item": "hello" });
        let (system, payload) = item_system_and_payload(&non_string_system);
        assert_eq!(system, None, "a non-string system is not an override, and the payload is NOT swapped either");
        assert_eq!(payload, &non_string_system);

        let item_only = json!({ "item": "lonely" });
        let (system, payload) = item_system_and_payload(&item_only);
        assert_eq!(system, None, "an \"item\" key with no \"system\" sibling is not an override");
        assert_eq!(payload, &item_only);
    }

    #[test]
    fn resolve_map_collection_prefers_config_collection() {
        let s = map_step(json!({ "collection": ["a", "b", "c"] }));
        let out = resolve_map_collection(&s, &empty_task(), &BTreeMap::new()).unwrap();
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn resolve_map_collection_reads_the_single_dependency_input_as_a_json_array() {
        let s = map_step(json!({}));
        let mut input = BTreeMap::new();
        input.insert("upstream".to_string(), r#"["x","y"]"#.to_string());
        let out = resolve_map_collection(&s, &empty_task(), &input).unwrap();
        assert_eq!(out, vec![json!("x"), json!("y")]);
    }

    #[test]
    fn resolve_map_collection_reads_the_named_collection_input() {
        let s = map_step(json!({ "collection_input": "bundles" }));
        let mut input = BTreeMap::new();
        input.insert("bundles".to_string(), r#"["only-this"]"#.to_string());
        input.insert("other".to_string(), r#"["ignored"]"#.to_string());
        let out = resolve_map_collection(&s, &empty_task(), &input).unwrap();
        assert_eq!(out, vec![json!("only-this")]);
    }

    #[test]
    fn resolve_map_collection_truly_absent_or_blank_source_is_an_empty_collection() {
        let s = map_step(json!({}));
        assert!(resolve_map_collection(&s, &empty_task(), &BTreeMap::new()).unwrap().is_empty());
        let mut input = BTreeMap::new();
        input.insert("u".to_string(), "   ".to_string());
        assert!(resolve_map_collection(&s, &empty_task(), &input).unwrap().is_empty());
    }

    /// Unlike `empty_task()`, whose step id never matches `"m1"`, this controls whether the map step is first.
    fn task_with_step_ids(ids: &[&str]) -> Task {
        let mut t = empty_task();
        t.step_ids = ids.iter().map(|s| s.to_string()).collect();
        t
    }

    #[test]
    fn resolve_map_collection_non_first_step_prefers_predecessor_over_ambiguity() {
        let task = task_with_step_ids(&["render-step", "m1"]);
        let s = map_step(json!({}));
        let mut input = BTreeMap::new();
        input.insert("render-step".to_string(), r#"["from-predecessor"]"#.to_string());
        input.insert("some-read-task".to_string(), r#"["from-a-task-level-read"]"#.to_string());
        let out = resolve_map_collection(&s, &task, &input).unwrap();
        assert_eq!(
            out,
            vec![json!("from-predecessor")],
            "a non-first map step must resolve its collection from its predecessor, \
             not bail on the extra `reads`-sourced input"
        );
    }

    #[test]
    fn resolve_map_collection_non_first_step_explicit_collection_input_beats_predecessor() {
        let task = task_with_step_ids(&["render-step", "m1"]);
        let s = map_step(json!({ "collection_input": "some-read-task" }));
        let mut input = BTreeMap::new();
        input.insert("render-step".to_string(), r#"["from-predecessor"]"#.to_string());
        input.insert("some-read-task".to_string(), r#"["from-explicit"]"#.to_string());
        let out = resolve_map_collection(&s, &task, &input).unwrap();
        assert_eq!(out, vec![json!("from-explicit")]);
    }

    #[test]
    fn resolve_map_collection_first_step_two_inputs_still_bails_loud() {
        let task = task_with_step_ids(&["m1", "later-step"]);
        let s = map_step(json!({}));
        let mut two = BTreeMap::new();
        two.insert("a".to_string(), r#"["x"]"#.to_string());
        two.insert("b".to_string(), r#"["y"]"#.to_string());
        let err = resolve_map_collection(&s, &task, &two).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("two or more dependency inputs"), "{msg}");
        assert!(msg.contains("collection_input"), "the fix is named: {msg}");
    }

    #[test]
    fn resolve_map_collection_two_inputs_without_collection_input_is_a_loud_error() {
        let s = map_step(json!({}));
        let mut two = BTreeMap::new();
        two.insert("a".to_string(), r#"["x"]"#.to_string());
        two.insert("b".to_string(), r#"["y"]"#.to_string());
        let err = resolve_map_collection(&s, &empty_task(), &two).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("two or more dependency inputs"), "{msg}");
        assert!(msg.contains("collection_input"), "the fix is named: {msg}");
        assert!(msg.contains("a, b"), "the ambiguous inputs are listed: {msg}");
    }

    #[test]
    fn resolve_map_collection_missing_named_input_key_is_a_loud_error() {
        let s = map_step(json!({ "collection_input": "bundles" }));
        let mut input = BTreeMap::new();
        input.insert("upstream".to_string(), r#"["x"]"#.to_string());
        let err = resolve_map_collection(&s, &empty_task(), &input).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("`bundles`"), "the missing key is named: {msg}");
        assert!(msg.contains("upstream"), "the present inputs are named: {msg}");

        let err = resolve_map_collection(&s, &empty_task(), &BTreeMap::new()).unwrap_err();
        assert!(err.to_string().contains("none"), "{err}");
    }

    #[test]
    fn resolve_map_collection_non_array_config_collection_is_a_loud_error() {
        let s = map_step(json!({ "collection": "not-an-array" }));
        let mut input = BTreeMap::new();
        input.insert("u".to_string(), r#"["would-be-used-on-fallthrough"]"#.to_string());
        let err = resolve_map_collection(&s, &empty_task(), &input).unwrap_err();
        assert!(err.to_string().contains("`config.collection` must be a list"), "{err}");
    }

    #[test]
    fn resolve_map_collection_non_array_source_is_a_loud_error() {
        let s = map_step(json!({}));
        let mut input = BTreeMap::new();
        input.insert("u".to_string(), r#"{"not":"an array"}"#.to_string());
        let err = resolve_map_collection(&s, &empty_task(), &input).unwrap_err();
        assert!(err.to_string().contains("must be a JSON array"), "{err}");
    }

    #[test]
    fn dispatch_map_empty_collection_short_circuits_without_dispatch() {
        let s = map_step(json!({ "collection": [] }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        assert_eq!(out.output, "[]");
        assert_eq!(out.flow_records.len(), 1, "one short-circuit record");
        let payload = out.flow_records[0].payload_json();
        assert!(payload["short_circuit"].as_str().unwrap().contains("empty collection"));
    }

    #[test]
    fn dispatch_map_empty_collection_claims_no_model_so_nothing_loads() {
        let s = map_step(json!({
            "model": "some-local-model",
            "user_template": "check {item}",
            "n_ctx": 8192,
            "collection": [],
        }));
        assert!(
            matches!(
                DispatchMapStepKind.seat(&s, &empty_task(), &BTreeMap::new(), &bare_ctx()),
                SeatClaim::NoModel
            ),
            "an empty collection consumes no model at all — not a remote seat, not an \
             unresolved local one"
        );
    }

    #[test]
    fn dispatch_map_local_seat_resolves_a_placement_for_a_non_empty_collection() {
        let s = map_step(json!({
            "model": "qwen3.6-35b-a3b",
            "user_template": "check {item}",
            "n_ctx": 8192,
            "collection": ["a"],
        }));
        let SeatClaim::LocalModel(placement) =
            DispatchMapStepKind.seat(&s, &empty_task(), &BTreeMap::new(), &bare_ctx())
        else {
            panic!("a local model with full residency hints must claim LocalModel");
        };
        assert_eq!(placement.model_key, "qwen3.6-35b-a3b");
        assert_eq!(placement.min_ctx, 8192);
        assert!(placement.identifier.starts_with("darkmux:"), "default identifier is namespaced: {}", placement.identifier);
        assert_eq!(placement.seat, "step:m1");
    }

    #[test]
    fn dispatch_map_hosted_claims_an_unmanaged_endpoint() {
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "n_ctx": 8192,
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
        }));
        assert!(matches!(
            DispatchMapStepKind.seat(&s, &empty_task(), &BTreeMap::new(), &bare_ctx()),
            SeatClaim::UnmanagedEndpoint(_)
        ));
    }

    #[test]
    fn dispatch_map_without_n_ctx_claims_local_unresolved_and_names_why() {
        let s = map_step(json!({ "model": "m", "user_template": "u {item}", "collection": ["a"] }));
        let claim = DispatchMapStepKind.seat(&s, &empty_task(), &BTreeMap::new(), &bare_ctx());
        let SeatClaim::LocalModelUnresolved { reason } = claim else {
            panic!("a local seat missing its n_ctx hint is UNRESOLVED, never silently remote");
        };
        assert!(reason.contains("n_ctx"), "the reason names the missing field: {reason}");
    }

    fn map_ep() -> darkmux_types::ModelEndpoint {
        darkmux_types::ModelEndpoint { url: Some("http://127.0.0.1:1".to_string()), ..Default::default() }
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn a_spent_step_cap_under_warn_never_skips_or_clamps_an_item() {
        let _state = darkmux_types::test_isolation::IsolatedState::new(); // pins HOME/DARKMUX_HOME: the step budget's `budget.warn` goes to the real flow sink otherwise
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(Some(1_000), darkmux_types::BudgetPolicy::Warn)));
        {
            let mut b = bucket.lock().unwrap();
                        b.settle(5_000);
            assert!(b.exhausted());
        }
        let sent = Arc::new(Mutex::new(Vec::<u32>::new()));
        let seen = Arc::clone(&sent);
        let ovr: MapDispatchOverride = Arc::new(move |call: &OverrideDispatchCall<'_>| {
            seen.lock().unwrap().push(call.max_tokens);
            Ok(crate::single_shot::SingleShotReply {
                content: "answer".into(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { total: Some(700), ..Default::default() },
                finish_reason: None,
            })
        });
        let out = map_hosted_item(
            0, &bucket, &map_ep(), "gpt-5.1", "sys", "user", 4_096, 1, 0, 0, Some(&ovr),
            &mut Vec::new(), "s1", &crate::budget::tests::solo_caller(),
        );
        assert!(out.ok, "{out:?}");
        assert_eq!(out.content, "answer");
        assert_eq!(*sent.lock().unwrap(), vec![4_096], "fired once, with the full cap");
        assert_eq!(bucket.lock().unwrap().settled(), 5_700, "settled with the real spend");
    }

    #[test]
    fn a_map_call_settles_the_amount_its_usage_record_carries() {
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(None, darkmux_types::BudgetPolicy::Warn)));
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            Ok(crate::single_shot::SingleShotReply {
                content: "answer".into(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { prompt: Some(30), completion: Some(12), ..Default::default() },
                finish_reason: None,
            })
        });
        let mut calls = Vec::new();
        let out = map_hosted_item(
            0, &bucket, &map_ep(), "gpt-5.1", "sys", "user", 4_096, 0, 0, 0, Some(&ovr),
            &mut calls, "s1", &crate::budget::tests::solo_caller(),
        );
        let record = serde_json::to_value(map_call_token_payload(&calls[0], 0, "gpt-5.1", "ep", None)).unwrap();
        assert_eq!(record["total_tokens"], 42);
        assert_eq!(bucket.lock().unwrap().settled(), 42, "settled with the record's amount, not the 4096 cap");
        assert_eq!(out.total_tokens, Some(42));
    }

    #[test]
    fn a_map_call_with_no_prompt_count_settles_the_cap_plus_its_prompt() {
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(None, darkmux_types::BudgetPolicy::Warn)));
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            Ok(crate::single_shot::SingleShotReply {
                content: "answer".into(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { completion: Some(12), ..Default::default() },
                finish_reason: None,
            })
        });
        let mut calls = Vec::new();
        let out = map_hosted_item(
            0, &bucket, &map_ep(), "gpt-5.1", "sys", "user", 4_096, 0, 0, 0, Some(&ovr),
            &mut calls, "s1", &crate::budget::tests::solo_caller(),
        );
        let record = serde_json::to_value(map_call_token_payload(&calls[0], 0, "gpt-5.1", "ep", None)).unwrap();
        assert!(record.get("total_tokens").is_none_or(|t| t.is_null()), "{record}");
        assert_eq!(record["completion_tokens"], 12, "the partial count is still recorded");
        let prompt = darkmux_trajectory::estimate_tokens("sys") + darkmux_trajectory::estimate_tokens("user");
        let used = bucket.lock().unwrap().settled();
        assert!(used >= 4_096 + prompt as u64, "spend unknown: the cap plus the prompt estimate, got {used}");
        assert_eq!(out.total_tokens, None);
    }

    #[test]
    fn an_unknown_spend_is_charged_the_cap_plus_the_prompt_it_sent() {
        let big = serde_json::json!({ "messages": [{ "role": "user", "content": "x".repeat(40_000) }], "max_tokens": 4096 });
        let charged = crate::budget::conservative_hosted_spend(None, 4096, &big);
        assert!(charged >= 4096 + 10_000, "{charged}");
        assert_eq!(charged, 4096 + darkmux_trajectory::estimate_tokens(&big.to_string()) as u64);
        assert_eq!(crate::budget::conservative_hosted_spend(Some(1234), 4096, &big), 1234, "a known spend is charged as reported");
    }

    #[test]
    fn an_errored_then_empty_item_reports_the_error_not_a_fabricated_success() {
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(None, darkmux_types::BudgetPolicy::Warn)));
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            let mut n = seen.lock().unwrap();
            *n += 1;
            if *n == 1 {
                anyhow::bail!("endpoint refused the draw")
            }
            Ok(crate::single_shot::SingleShotReply {
                content: String::new(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { total: Some(1), ..Default::default() },
                finish_reason: None,
            })
        });
        let out = map_hosted_item(
            0, &bucket, &map_ep(), "gpt-5.1", "sys", "user", 1_000, 1, 0, 1, Some(&ovr),
            &mut Vec::new(), "s1", &crate::budget::tests::solo_caller(),
        );
        assert!(!out.ok, "{out:?}");
        assert!(out.error.as_deref().unwrap_or_default().contains("endpoint refused the draw"), "{out:?}");
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[test]
    fn a_local_item_that_errored_then_came_back_empty_reports_the_error() {
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            let mut n = seen.lock().unwrap();
            *n += 1;
            if *n == 1 {
                anyhow::bail!("local endpoint refused the draw")
            }
            Ok(crate::single_shot::SingleShotReply {
                content: String::new(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { total: Some(1), ..Default::default() },
                finish_reason: None,
            })
        });
        let out = map_local_item(3, "m", "sys", "user", 0.0, 100, 5, 0, 1, Some(&ovr), &mut Vec::new(), None);
        assert!(!out.ok, "{out:?}");
        assert!(out.error.as_deref().unwrap_or_default().contains("local endpoint refused the draw"), "{out:?}");
        assert_eq!(out.index, 3, "the result names its own item, which is how the step output and its usage records key it");
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[test]
    fn a_local_item_that_only_came_back_empty_stays_an_ok_empty_item() {
        let ovr: MapDispatchOverride = Arc::new(|_call: &OverrideDispatchCall<'_>| {
            Ok(crate::single_shot::SingleShotReply {
                content: String::new(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { total: Some(1), ..Default::default() },
                finish_reason: None,
            })
        });
        let out = map_local_item(3, "m", "sys", "user", 0.0, 100, 5, 0, 1, Some(&ovr), &mut Vec::new(), None);
        assert!(out.ok && out.error.is_none() && out.content.is_empty(), "{out:?}");
        assert_eq!(out.index, 3, "{out:?}");
    }

    fn capped_reply(content: &str, completion: u64) -> crate::single_shot::SingleShotReply {
        crate::single_shot::SingleShotReply {
            content: content.to_string(),
            model: None,
            counts: darkmux_trajectory::UsageCounts { completion: Some(completion), ..Default::default() },
            finish_reason: Some("length".to_string()),
        }
    }

    #[test]
    fn a_local_item_that_stops_at_its_cap_with_no_answer_fails_naming_max_tokens() {
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            *seen.lock().unwrap() += 1;
            Ok(capped_reply("", 100))
        });
        let out = map_local_item(3, "m", "sys", "user", 0.0, 100, 5, 1, 0, Some(&ovr), &mut Vec::new(), None);
        assert!(!out.ok && out.content.is_empty(), "{out:?}");
        let error = out.error.as_deref().unwrap_or_default();
        assert!(error.contains("output cap of 100") && error.contains("`max_tokens`"), "{error}");
        assert_eq!(*calls.lock().unwrap(), 2, "retry_on_empty retried it once first");
        assert_eq!(out.completion_tokens, Some(200), "both attempts' spend is kept");
        assert!(out.stopped_at_cap, "its terminal keeps the spent call's turn and counts: {out:?}");
    }

    #[test]
    fn a_hosted_item_that_stops_at_its_cap_with_no_answer_fails_naming_max_tokens() {
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(None, darkmux_types::BudgetPolicy::Warn)));
        // Not the 4096 default: the error names the cap this item was given.
        let ovr: MapDispatchOverride = Arc::new(|_call: &OverrideDispatchCall<'_>| Ok(capped_reply(" \n", 2_048)));
        let out = map_hosted_item(
            0, &bucket, &map_ep(), "gpt-5.1", "sys", "user", 2_048, 1, 0, 0, Some(&ovr),
            &mut Vec::new(), "s1", &crate::budget::tests::solo_caller(),
        );
        assert!(!out.ok, "{out:?}");
        let error = out.error.as_deref().unwrap_or_default();
        assert!(error.contains("output cap of 2048") && error.contains("`max_tokens`"), "{error}");
        assert!(out.stopped_at_cap, "its terminal keeps the spent call's turn and counts: {out:?}");
    }

    fn errored_then_capped() -> MapDispatchOverride {
        let calls = Arc::new(Mutex::new(0usize));
        Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            let mut n = calls.lock().unwrap();
            *n += 1;
            if *n == 1 {
                anyhow::bail!("transport refused the draw")
            }
            Ok(capped_reply("", 300))
        })
    }

    #[test]
    fn an_errored_then_capped_item_names_the_cap_not_the_earlier_error() {
        let assert_names_the_cap = |out: &MapItemResult| {
            assert!(!out.ok, "{out:?}");
            let error = out.error.as_deref().unwrap_or_default();
            assert!(error.contains("output cap of 300") && error.contains("`max_tokens`"), "{error}");
            assert!(!error.contains("transport refused"), "{error}");
        };
        let ovr = errored_then_capped();
        assert_names_the_cap(&map_local_item(0, "m", "sys", "user", 0.0, 300, 5, 0, 1, Some(&ovr), &mut Vec::new(), None));
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(None, darkmux_types::BudgetPolicy::Warn)));
        let ovr = errored_then_capped();
        assert_names_the_cap(&map_hosted_item(
            0, &bucket, &map_ep(), "gpt-5.1", "sys", "user", 300, 1, 0, 1, Some(&ovr),
            &mut Vec::new(), "s1", &crate::budget::tests::solo_caller(),
        ));
    }

    #[test]
    fn a_capped_item_that_answered_on_retry_or_partly_stays_ok() {
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            let mut n = seen.lock().unwrap();
            *n += 1;
            Ok(capped_reply(if *n == 1 { "" } else { "partial answer" }, 100))
        });
        let out = map_local_item(0, "m", "sys", "user", 0.0, 100, 5, 1, 0, Some(&ovr), &mut Vec::new(), None);
        assert!(out.ok && out.error.is_none() && out.content == "partial answer", "{out:?}");

        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            let mut n = seen.lock().unwrap();
            *n += 1;
            let mut reply = capped_reply("", 100);
            if *n == 2 {
                reply.finish_reason = Some("stop".to_string());
            }
            Ok(reply)
        });
        let out = map_local_item(0, "m", "sys", "user", 0.0, 100, 5, 1, 0, Some(&ovr), &mut Vec::new(), None);
        assert!(out.ok && out.error.is_none() && out.content.is_empty(), "the last attempt decides: {out:?}");
    }

    #[test]
    fn dispatch_map_whose_items_all_hit_the_cap_with_no_answer_errors_the_step() {
        let ovr: MapDispatchOverride = Arc::new(|_call: &OverrideDispatchCall<'_>| Ok(capped_reply("", 64)));
        let s = map_step(json!({
            "model": "qwen3-4b",
            "user_template": "check {item}",
            "collection": ["a", "b"],
            "max_tokens": 64,
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), Some(tx), Some(ovr), std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()));
        let result = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx);
        drop(ctx);
        let msg = format!("{:#}", result.expect_err("no item answered, so the step errors"));
        assert!(msg.contains("all 2 item(s) failed") && msg.contains("output cap of 64"), "{msg}");
        let emitted: Vec<darkmux_flow::FlowRecord> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .collect();
        let count = |a: darkmux_flow::FlowAction| emitted.iter().filter(|r| r.action == a).count();
        assert_eq!(count(darkmux_flow::FlowAction::DispatchComplete), 0, "{emitted:?}");
        let errors: Vec<_> = emitted.iter().filter(|r| r.action == darkmux_flow::FlowAction::DispatchError).collect();
        assert_eq!(errors.len(), 2, "{emitted:?}");
        assert!(
            errors.iter().all(|r| r.payload_json()["error"].as_str().is_some_and(|e| e.contains("output cap of 64"))),
            "each terminal names the cap: {errors:?}"
        );
        for r in &errors {
            let p = r.payload_json();
            assert_eq!(p["total_turns"], 1, "{p}");
            assert_eq!(p["completion_tokens"], 64, "{p}");
            assert_eq!(p["result_class"], "error", "{p}");
            assert!(p.get("exit_code").is_none_or(|c| c.is_null()), "{p}");
        }
        assert_eq!(count(darkmux_flow::FlowAction::TelemetryTokens), 2, "each spent call keeps its usage record: {emitted:?}");
    }

    fn budgeted_ep(policy: &str) -> darkmux_types::ModelEndpoint {
        let mut ep: darkmux_types::ModelEndpoint = serde_json::from_value(json!({
            "url": "http://127.0.0.1:1",
            "limits": { "policy": policy, "window": { "period": "1d", "tokens": 1 } },
        }))
        .unwrap();
        ep.source = darkmux_types::EndpointSource::Named("azure".into());
        ep
    }

    #[test]
    #[serial_test::serial]
    fn a_map_item_waiting_on_an_aborted_missions_budget_never_sends() {
        let crew = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", crew.path()) };
        let mpath = crate::lifecycle::mission_path("m-aborted");
        std::fs::create_dir_all(mpath.parent().unwrap()).unwrap();
        std::fs::write(&mpath, r#"{"id":"m-aborted","status":"aborted"}"#).unwrap();
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::full_window().reading_disk_for_stops());
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            *seen.lock().unwrap() += 1;
            anyhow::bail!("must not be called")
        });
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(None, darkmux_types::BudgetPolicy::Warn)));
        let caller = crate::budget::tests::mission_caller("m-aborted");
        let out = crate::budget::with_test_env(env.clone(), || {
            map_hosted_item(
                0, &bucket, &budgeted_ep("wait"), "gpt-5.1", "sys", "user", 1_000, 1, 0, 0, Some(&ovr),
                &mut Vec::new(), "s1", &caller,
            )
        });
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert!(!out.ok);
        let err = out.error.unwrap_or_default();
        assert!(err.contains("mission `m-aborted` is aborted") && err.contains("nothing was sent"), "{err}");
        assert_eq!(*calls.lock().unwrap(), 0, "the transport is never called");
    }

    #[test]
    fn a_failed_hosted_map_call_charges_only_when_the_endpoint_may_have_processed_it() {
        use crate::dispatch_internal::{failure_for_test, HostedFailure};
        let run = |kind: HostedFailure| {
            let bucket = Arc::new(Mutex::new(DispatchBudget::new(None, darkmux_types::BudgetPolicy::Warn)));
            let ovr: MapDispatchOverride =
                Arc::new(move |_c: &OverrideDispatchCall<'_>| Err(failure_for_test(kind, "failed")));
            let mut calls = Vec::new();
            let out = map_hosted_item(
                0, &bucket, &map_ep(), "gpt-5.1", "sys", "user", 4_096, 0, 0, 0, Some(&ovr),
                &mut calls, "s1", &crate::budget::tests::solo_caller(),
            );
            assert!(!out.ok, "{out:?}");
            let settled = bucket.lock().unwrap().settled();
            (settled, calls.len())
        };
        let prompt = (darkmux_trajectory::estimate_tokens("sys") + darkmux_trajectory::estimate_tokens("user")) as u64;
        for kind in [HostedFailure::Unanswered, HostedFailure::ServerError] {
            let (settled, calls) = run(kind);
            assert!(settled >= 4_096 + prompt.min(1), "{kind:?} is charged the cap plus the prompt: {settled}");
            assert_eq!(calls, 1, "{kind:?} is counted as a call");
        }
        for kind in [HostedFailure::NotSent, HostedFailure::Rejected, HostedFailure::RateLimited] {
            assert_eq!(run(kind), (0, 0), "{kind:?} spends nothing and is not a call");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_failed_hosted_single_shot_step_charges_only_when_the_endpoint_may_have_processed_it() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let actions = |status: &'static str, body: &'static str| {
            let url = crate::budget::tests::status_http_mock(status, body);
            let base = url.trim_end_matches("/v1/chat/completions").to_string();
            let reg = tempfile::TempDir::new().unwrap();
            let pf = reg.path().join("profiles.json");
            std::fs::write(
                &pf,
                format!(
                    r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":1}}]}}}},
                        "endpoints":{{"azure":{{"url":"{base}","limits":{{"tokens_per_dispatch":1}}}}}}}}"#
                ),
            )
            .unwrap();
            let s = step(
                "s1",
                "dispatch.single_shot",
                json!({ "model": "gpt-5.1", "user": "hi", "endpoint": "azure", "config_path": pf.to_str().unwrap(), "timeout_seconds": 5 }),
            );
            let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
            let err = crate::budget::with_test_env(env.clone(), || {
                DispatchSingleShotStepKind
                    .run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
                    .unwrap_err()
            });
            assert!(format!("{err:#}").contains("dispatch.single_shot (hosted)"), "{err:#}");
            env.actions()
        };
        assert_eq!(
            actions("500 Internal Server Error", r#"{"error":{"code":401,"message":"body says 401"}}"#),
            vec![darkmux_flow::FlowAction::BudgetWarn],
            "the 500 status decides, not the body's 401: charged against the cap"
        );
        assert!(
            actions("401 Unauthorized", r#"{"error":{"code":500,"message":"body says 500"}}"#).is_empty(),
            "the 401 status decides, not the body's 500: nothing charged"
        );
        assert_eq!(
            actions("502 Bad Gateway", "<html>502</html>"),
            vec![darkmux_flow::FlowAction::BudgetWarn],
            "an HTML 502 is a 5xx: charged"
        );
        assert!(actions("404 Not Found", "<html>404</html>").is_empty(), "an HTML 404 is a 4xx: nothing charged");
    }

    #[test]
    fn a_hosted_map_item_settles_its_reply_into_the_step_cap() {
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            Ok(crate::single_shot::SingleShotReply {
                content: "ok".into(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { total: Some(12), ..Default::default() },
                finish_reason: None,
            })
        });
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(Some(10), darkmux_types::BudgetPolicy::Warn)));
        let ep: darkmux_types::ModelEndpoint = serde_json::from_value(json!({ "url": "https://h.example/v1" })).unwrap();
        let out = crate::budget::with_test_env(env.clone(), || {
            map_hosted_item(
                0, &bucket, &ep, "gpt-5.1", "sys", "user", 5, 1, 0, 0, Some(&ovr),
                &mut Vec::new(), "s1", &crate::budget::tests::solo_caller(),
            )
        });
        assert!(out.ok, "{out:?}");
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn]);
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert_eq!((w["scope"].as_str(), w["spent"].as_u64(), w["limit"].as_u64()), (Some("dispatch"), Some(12), Some(10)), "{w}");
    }

    #[test]
    fn the_endpoint_gate_fires_on_a_hosted_map_item() {
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::full_window());
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            Ok(crate::single_shot::SingleShotReply {
                content: "ok".into(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { total: Some(1), ..Default::default() },
                finish_reason: None,
            })
        });
        let bucket = Arc::new(Mutex::new(DispatchBudget::new(None, darkmux_types::BudgetPolicy::Warn)));
        let out = crate::budget::with_test_env(env.clone(), || {
            map_hosted_item(
                0, &bucket, &budgeted_ep("warn"), "gpt-5.1", "sys", "user", 1_000, 1, 0, 0, Some(&ovr),
                &mut Vec::new(), "s1", &crate::budget::tests::solo_caller(),
            )
        });
        assert!(out.ok, "{out:?}");
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn], "the gate fired");
    }

    #[test]
    fn the_endpoint_gate_fires_on_a_hosted_single_shot_step() {
        let reg = tempfile::TempDir::new().unwrap();
        let pf = reg.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":1}]}},
                "endpoints":{"azure":{"url":"http://127.0.0.1:1",
                    "limits":{"policy":"wait","window":{"period":"1d","tokens":1}}}}}"#,
        )
        .unwrap();
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "gpt-5.1", "user": "hi", "endpoint": "azure", "config_path": pf.to_str().unwrap(), "timeout_seconds": 1 }),
        );
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::full_window().stopped_after(1, "mission `x` is aborted"));
        let msg = crate::budget::with_test_env(env.clone(), || {
            format!("{:#}", DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err())
        });
        assert!(msg.contains("stopped waiting on endpoint `azure`'s budget"), "{msg}");
        assert!(!msg.contains("dispatch.single_shot (hosted)"), "nothing was sent: {msg}");
        assert_eq!(
            env.actions(),
            vec![darkmux_flow::FlowAction::BudgetWait, darkmux_flow::FlowAction::BudgetStop],
            "the ended wait is recorded as a stop"
        );
    }

    #[test]
    #[serial_test::serial]
    fn an_abort_in_one_launch_never_ends_another_launchs_wait() {
        let crew = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", crew.path()) };
        for (mid, status) in [("launch-a", "aborted"), ("launch-b", "active")] {
            let mpath = crate::lifecycle::mission_path(mid);
            std::fs::create_dir_all(mpath.parent().unwrap()).unwrap();
            std::fs::write(&mpath, format!(r#"{{"id":"{mid}","status":"{status}"}}"#)).unwrap();
        }
        let reg = tempfile::TempDir::new().unwrap();
        let pf = reg.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":1}]}},
                "endpoints":{"azure":{"url":"http://127.0.0.1:1",
                    "limits":{"policy":"wait","window":{"period":"1d","tokens":1000}}}}}"#,
        )
        .unwrap();
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "gpt-5.1", "user": "hi", "endpoint": "azure", "config_path": pf.to_str().unwrap(), "timeout_seconds": 1 }),
        );
        let launch = |run: &str, env: std::rc::Rc<crate::budget::tests::FakeEnv>| {
            let ctx = StepRunCtx::solo(darkmux_types::session_id::RunId::mission(run).unwrap());
            let _ = crate::budget::with_test_env(env, || DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx));
        };
        let env_a = std::rc::Rc::new(
            crate::budget::tests::FakeEnv::full_window().stopped_after(1, "mission `launch-a` is aborted"),
        );
        let env_b = std::rc::Rc::new(
            crate::budget::tests::FakeEnv::new(vec![(1_790_000_000 - 86_400 + 90, 1_000)]).reading_disk_for_stops(),
        );
        launch("launch-a", env_a.clone());
        launch("launch-b", env_b.clone());
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        use darkmux_flow::FlowAction::{BudgetResume, BudgetStop, BudgetWait};
        assert_eq!(env_a.actions(), vec![BudgetWait, BudgetStop], "A waits, then its abort ends the wait");
        assert_eq!(env_b.actions(), vec![BudgetWait, BudgetResume], "B reads only its own run: A's abort on disk does not end B's wait");
        let a_stop = env_a.record(BudgetStop).unwrap();
        let b_wait = env_b.record(BudgetWait).unwrap();
        assert_ne!(a_stop.session_id, b_wait.session_id, "A's stop must not close B's wait");
        assert_eq!(a_stop.mission_id.as_deref(), Some("launch-a"));
        assert_eq!(b_wait.mission_id.as_deref(), Some("launch-b"));
    }

    fn azure_registry(url: &str) -> (tempfile::TempDir, String) {
        azure_registry_with(url, json!(null))
    }

    fn azure_registry_with(url: &str, limits: serde_json::Value) -> (tempfile::TempDir, String) {
        let reg = tempfile::TempDir::new().unwrap();
        let pf = reg.path().join("profiles.json");
        std::fs::write(
            &pf,
            json!({
                "profiles": {"p": {"models": [{"id": "m", "n_ctx": 1}]}},
                "endpoints": {"azure": {"url": url, "limits": limits}},
            })
            .to_string(),
        )
        .unwrap();
        let path = pf.to_str().unwrap().to_string();
        (reg, path)
    }

    #[test]
    #[serial_test::serial]
    fn a_named_hosted_single_shot_stamps_its_endpoint_id_and_settles_the_reply() {
        let server = httpmock::MockServer::start();
        let mock = usage_mock(&server, true);
        let (_reg, pf) =
            azure_registry_with(&format!("{}/v1", server.base_url()), json!({"tokens_per_dispatch": 10}));
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "gpt-5.1", "user": "hi", "endpoint": "azure", "config_path": pf, "max_tokens": 5 }),
        );
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let out = crate::budget::with_test_env(env.clone(), || {
            DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        })
        .expect("mock answers");
        mock.assert_hits(1);
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::SingleShot, "single_shot (named)");
        assert_eq!(rec["payload"]["endpoint_id"], "azure", "{rec}");
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn]);
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert_eq!(w["scope"], "dispatch");
        assert_eq!(w["spent"], 12, "the reply's total, not the 5-token grant: {w}");
        assert_eq!(w["limit"], 10);
    }

    fn lms_registry_with(limits: serde_json::Value) -> (tempfile::TempDir, String) {
        let reg = tempfile::TempDir::new().unwrap();
        let pf = reg.path().join("profiles.json");
        std::fs::write(
            &pf,
            json!({
                "profiles": {"p": {"models": [{"id": "m", "n_ctx": 1}]}},
                "endpoints": {"lms": {"managed": "lmstudio", "limits": limits}},
            })
            .to_string(),
        )
        .unwrap();
        let path = pf.to_str().unwrap().to_string();
        (reg, path)
    }

    #[test]
    #[serial_test::serial]
    fn a_managed_endpoint_step_settles_its_dispatch_cap_and_stamps_its_id() {
        let server = httpmock::MockServer::start();
        let mock = usage_mock(&server, true);
        let (_reg, pf) = lms_registry_with(json!({"tokens_per_dispatch": 10}));
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "m", "n_ctx": 1, "user": "hi", "endpoint": "lms", "config_path": pf, "max_tokens": 5 }),
        );
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let url = server.base_url();
        let prev = std::env::var("DARKMUX_LMSTUDIO_URL").ok();
        unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", &url) };
        let out = crate::budget::with_test_env(env.clone(), || {
            DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        });
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
        let out = out.expect("the mock answers");
        mock.assert_hits(1);
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::SingleShot, "single_shot (managed)");
        assert_eq!(rec["payload"]["endpoint_id"], "lms", "{rec}");
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn]);
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert_eq!((w["spent"].as_u64(), w["limit"].as_u64()), (Some(12), Some(10)), "{w}");
    }

    #[test]
    #[serial_test::serial]
    fn a_managed_endpoint_step_that_reports_no_usage_is_charged_the_granted_cap() {
        let server = httpmock::MockServer::start();
        let _mock = usage_mock(&server, false);
        let (_reg, pf) = lms_registry_with(json!({"tokens_per_dispatch": 10}));
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "m", "n_ctx": 1, "user": "hi", "endpoint": "lms", "config_path": pf, "max_tokens": 50 }),
        );
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let prev = std::env::var("DARKMUX_LMSTUDIO_URL").ok();
        unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", server.base_url()) };
        let out = crate::budget::with_test_env(env.clone(), || {
            DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        });
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
        out.expect("the mock answers");
        let w = env.payload(darkmux_flow::FlowAction::BudgetWarn);
        assert!(w["spent"].as_u64().unwrap() >= 50, "{w}");
    }

    #[test]
    #[serial_test::serial]
    fn a_managed_endpoint_map_gives_each_item_its_own_dispatch_cap() {
        let server = httpmock::MockServer::start();
        let _mock = usage_mock(&server, true);
        let (_reg, pf) = lms_registry_with(json!({"tokens_per_dispatch": 10}));
        let s = map_step(json!({
            "model": "m", "n_ctx": 1, "user_template": "check {item}", "collection": ["a", "b"],
            "endpoint": "lms", "config_path": pf, "max_tokens": 5,
        }));
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let prev = std::env::var("DARKMUX_LMSTUDIO_URL").ok();
        unsafe { std::env::set_var("DARKMUX_LMSTUDIO_URL", server.base_url()) };
        let out = crate::budget::with_test_env(env.clone(), || {
            DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        });
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
        let results: Vec<MapItemResult> = serde_json::from_str(&out.expect("the mock answers").output).unwrap();
        assert!(results.iter().all(|r| r.ok), "{results:?}");
        assert_eq!(env.actions(), vec![darkmux_flow::FlowAction::BudgetWarn; 2], "one warning per item");
    }

    #[test]
    #[serial_test::serial]
    fn a_zero_dispatch_cap_is_no_cap_and_never_warns() {
        let server = httpmock::MockServer::start();
        let _mock = usage_mock(&server, true);
        let (_reg, pf) =
            azure_registry_with(&format!("{}/v1", server.base_url()), json!({"tokens_per_dispatch": 0}));
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "gpt-5.1", "user": "hi", "endpoint": "azure", "config_path": pf, "max_tokens": 5 }),
        );
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let out = crate::budget::with_test_env(env.clone(), || {
            DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        })
        .expect("mock answers");
        assert!(env.actions().is_empty(), "no cap, no warning: {:?}", env.actions());
        let recs = as_values(&out.flow_records);
        let step_rec = recs
            .iter()
            .find(|r| r["action"] == "step.result" && r["payload"].get("max_tokens_sent").is_some())
            .unwrap_or_else(|| panic!("the step's telemetry record: {recs:#?}"));
        assert!(step_rec["payload"].get("tokens_per_dispatch").is_none(), "no cap is reported: {step_rec}");
    }

    #[test]
    fn a_named_hosted_map_item_stamps_its_endpoint_id() {
        let server = httpmock::MockServer::start();
        let mock = usage_mock(&server, true);
        let (_reg, pf) = azure_registry(&format!("{}/v1", server.base_url()));
        let s = map_step(json!({
            "model": "gpt-5.1", "user_template": "check {item}", "collection": ["a"],
            "endpoint": "azure", "config_path": pf,
        }));
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let out = crate::budget::with_test_env(env.clone(), || {
            DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        })
        .expect("mock answers");
        mock.assert_hits(1);
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::MapItem, "map item (named)");
        assert_eq!(rec["payload"]["endpoint_id"], "azure", "{rec}");
    }

    #[test]
    fn conservative_hosted_spend_charges_the_granted_cap_when_usage_is_omitted() {
        let empty = serde_json::json!({});
        let prompt = darkmux_trajectory::estimate_tokens(&empty.to_string()) as u64;
        assert_eq!(crate::budget::conservative_hosted_spend(Some(1234), 4096, &empty), 1234);
        assert_eq!(crate::budget::conservative_hosted_spend(None, 4096, &empty), 4096 + prompt);
        assert_eq!(crate::budget::conservative_hosted_spend(None, 0, &empty), prompt);
    }

    #[test]
    fn map_emits_canonical_task_session_ids_not_colon_form() {
        let expected = darkmux_types::session_id::SessionId::task(crate::test_run(), "t1").wire();
        assert!(
            !expected.contains(':'),
            "canonical form must not be colon-delimited, got {expected}"
        );
        assert_eq!(expected, "m-test.task.t1", "the task session in its run");

        // The aggregate is buildable without a live dispatch; the per-item emits use the identical expression.
        let s = map_step(json!({}));
        let results = vec![MapItemResult {
            index: 0,
            ok: true,
            content: "x".to_string(),
            error: None,
            total_tokens: Some(10),
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        }];
        let rec = DispatchMapStepKind::aggregate_record(&task_session(), &s, "m", false, &results, results.len());
        assert_eq!(
            rec.session_id.as_deref(),
            Some(expected.as_str()),
            "aggregate record must carry the canonical id or the graph meters stay blank"
        );
    }

    #[test]
    fn single_shot_step_telemetry_carries_reasoning_and_cached_tokens() {
        let reply = crate::single_shot::SingleShotReply {
            content: "ok".to_string(),
            model: Some("hosted".to_string()),
            counts: darkmux_trajectory::UsageCounts { total: Some(1261), prompt: Some(75), completion: Some(1186), reasoning: Some(1024), cached: Some(64), cache_write: None },
            finish_reason: None,
        };
        let payload = serde_json::to_value(hosted_single_shot_step_payload("s1", Some(500_000), 4096, 4096, &reply)).unwrap();
        assert_eq!(payload["reasoning_tokens"], 1024);
        assert_eq!(payload["cached_tokens"], 64);
        // Neighbors, so a copy-paste slip between fields cannot pass.
        assert_eq!(payload["prompt_tokens"], 75);
        assert_eq!(payload["completion_tokens"], 1186);
        assert_eq!(payload["total_tokens"], 1261);
        assert_eq!(payload["step_id"], "s1");
        assert_eq!(payload["kind"], "dispatch.single_shot");
        assert!(payload.get("runtime").is_none(), "no topology key: {payload}");
        assert_eq!(payload["max_tokens_sent"], 4096);
    }

    #[test]
    fn single_shot_step_telemetry_omits_unreported_details() {
        let reply = crate::single_shot::SingleShotReply {
            content: "ok".to_string(),
            model: None,
            counts: darkmux_trajectory::UsageCounts { total: Some(42), prompt: Some(30), completion: Some(12), ..Default::default() },
            finish_reason: None,
        };
        let payload = serde_json::to_value(hosted_single_shot_step_payload("s1", Some(500_000), 4096, 4096, &reply)).unwrap();
        let obj = payload.as_object().expect("object");
        assert!(!obj.contains_key("reasoning_tokens"), "absent, never a fabricated 0");
        assert!(!obj.contains_key("cached_tokens"));
    }

    #[test]
    fn map_item_token_telemetry_carries_the_prompt_completion_split() {
        let res = MapItemResult {
            index: 0,
            ok: true,
            content: "x".to_string(),
            error: None,
            total_tokens: Some(4547),
            prompt_tokens: Some(2490),
            completion_tokens: Some(2057),
            reasoning_tokens: None,
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        };
        let payload = serde_json::to_value(map_item_token_payload(&res, "m", "ep").expect("a reply with usage emits a record")).unwrap();
        assert_eq!(payload["total_tokens"], 4547);
        assert_eq!(payload["prompt_tokens"], 2490, "GENERATED/fresh/re-read read the split");
        assert_eq!(payload["completion_tokens"], 2057);
    }

    #[test]
    fn map_item_token_telemetry_carries_its_index_and_no_tier() {
        let local = MapItemResult {
            index: 3,
            ok: true,
            content: "x".to_string(),
            error: None,
            total_tokens: Some(100),
            prompt_tokens: Some(90),
            completion_tokens: Some(10),
            reasoning_tokens: None,
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        };
        let payload = serde_json::to_value(map_item_token_payload(&local, "m", "ep").expect("emits")).unwrap();
        assert_eq!(payload["index"], 3, "which item of the fan-out this was");
        assert!(payload.get("remote").is_none(), "a token record names its endpoint and model, never a hosted/local tier: {payload}");
    }

    #[test]
    fn a_map_items_step_result_names_its_execution() {
        let step = map_step(json!({}));
        let res = MapItemResult {
            index: 0,
            ok: true,
            content: String::new(),
            error: None,
            total_tokens: None,
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        };
        let execution = ExecutionId::mint();
        let rec = DispatchMapStepKind::item_record(&task_session(), &execution, &step, "m", false, &res);
        assert_eq!(rec.execution_id.as_ref(), Some(&execution));
    }

    #[test]
    fn map_item_index_agrees_between_the_token_record_and_the_step_result() {
        let step = map_step(json!({}));
        let res = MapItemResult {
            index: 1,
            ok: true,
            content: String::new(),
            error: None,
            total_tokens: Some(42),
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        };
        let tok = serde_json::to_value(map_item_token_payload(&res, "m", "ep").expect("emits")).unwrap();
        let item = DispatchMapStepKind::item_record(&task_session(), &ExecutionId::mint(), &step, "m", false, &res);
        assert_eq!(tok["index"], item.payload_json()["index"], "one item position");
    }

    #[test]
    fn map_item_token_telemetry_carries_reasoning_and_cached_tokens() {
        let res = MapItemResult {
            index: 0,
            ok: true,
            content: "x".to_string(),
            error: None,
            total_tokens: Some(1261),
            prompt_tokens: Some(75),
            completion_tokens: Some(1186),
            reasoning_tokens: Some(1024),
            cached_tokens: Some(64),
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        };
        let payload = serde_json::to_value(map_item_token_payload(&res, "m", "ep").expect("a reply with usage emits a record")).unwrap();
        assert_eq!(payload["reasoning_tokens"], 1024);
        assert_eq!(payload["cached_tokens"], 64);
        // The neighbors must still land where they belong.
        assert_eq!(payload["total_tokens"], 1261);
        assert_eq!(payload["prompt_tokens"], 75);
        assert_eq!(payload["completion_tokens"], 1186);
    }

    #[test]
    fn map_item_token_telemetry_omits_unreported_details_independently() {
        let res = MapItemResult {
            index: 0,
            ok: true,
            content: "x".to_string(),
            error: None,
            total_tokens: Some(550),
            prompt_tokens: Some(200),
            completion_tokens: Some(350),
            reasoning_tokens: Some(300),
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        };
        let payload = serde_json::to_value(map_item_token_payload(&res, "m", "ep").expect("emits")).unwrap();
        assert_eq!(payload["reasoning_tokens"], 300);
        assert!(
            payload.get("cached_tokens").is_none(),
            "an unreported field is omitted, never zeroed — and never dragged \
             along by its sibling being present"
        );

        let neither = MapItemResult { reasoning_tokens: None, cached_tokens: None, ..res };
        let payload = serde_json::to_value(map_item_token_payload(&neither, "m", "ep").expect("emits")).unwrap();
        assert!(payload.get("reasoning_tokens").is_none());
        assert!(payload.get("cached_tokens").is_none());
    }

    #[test]
    fn an_items_tokens_sum_each_reported_field_independently() {
        let call = |counts| MapCall { counts, reported_model: None };
        let none = MapItemResult::tokens_of(&[call(darkmux_trajectory::UsageCounts::default())]);
        assert_eq!((none.total_tokens, none.reasoning_tokens, none.cached_tokens), (None, None, None));

        // Attempt 1 reports both details; attempt 2 reasoning only.
        let both = MapItemResult::tokens_of(&[
            call(darkmux_trajectory::UsageCounts { reasoning: Some(500), cached: Some(20), ..Default::default() }),
            call(darkmux_trajectory::UsageCounts { reasoning: Some(300), ..Default::default() }),
        ]);
        assert_eq!(both.reasoning_tokens, Some(800), "500 + 300 across attempts");
        assert_eq!(both.cached_tokens, Some(20), "attempt 2's silence must not reset what attempt 1 reported");

        // The mirror case: cached reported, reasoning never.
        let mirror = MapItemResult::tokens_of(&[call(darkmux_trajectory::UsageCounts { cached: Some(64), ..Default::default() })]);
        assert_eq!(mirror.reasoning_tokens, None, "a shared flag would have fabricated Some(0) here");
        assert_eq!(mirror.cached_tokens, Some(64));
    }

    #[test]
    fn an_items_total_is_the_sum_of_its_calls_usage_record_totals() {
        let calls = [
            MapCall { counts: darkmux_trajectory::UsageCounts { prompt: Some(30), completion: Some(12), ..Default::default() }, reported_model: None },
            MapCall { counts: darkmux_trajectory::UsageCounts { total: Some(100), prompt: Some(60), completion: Some(20), ..Default::default() }, reported_model: None },
        ];
        let item = MapItemResult::tokens_of(&calls);
        let records: u64 = calls
            .iter()
            .map(|c| map_call_token_payload(c, 0, "m", "ep", None))
            .map(|p| p.total_tokens.unwrap_or(0))
            .sum();
        assert_eq!(item.total_tokens, Some(142), "42 from the split + the provider's own 100");
        assert_eq!(item.total_tokens, Some(records), "the item and its records are one number");
        assert_eq!((item.prompt_tokens, item.completion_tokens), (Some(90), Some(32)));
    }

    #[test]
    fn map_item_token_telemetry_omits_an_unreported_split() {
        let res = MapItemResult {
            index: 0,
            ok: true,
            content: "x".to_string(),
            error: None,
            total_tokens: Some(1521),
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        };
        let payload = serde_json::to_value(map_item_token_payload(&res, "m", "ep").expect("a total alone still emits")).unwrap();
        assert_eq!(payload["total_tokens"], 1521);
        assert!(payload.get("prompt_tokens").is_none(), "never fabricate a split");
        assert!(payload.get("completion_tokens").is_none());
    }

    #[test]
    fn map_item_token_telemetry_derives_a_missing_total_from_the_split() {
        let res = MapItemResult {
            index: 0,
            ok: true,
            content: "x".to_string(),
            error: None,
            total_tokens: None,
            prompt_tokens: Some(30),
            completion_tokens: Some(12),
            reasoning_tokens: None,
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        };
        let payload = serde_json::to_value(map_item_token_payload(&res, "m", "ep").expect("a split alone still emits")).unwrap();
        assert_eq!(payload["total_tokens"], 42, "arithmetic on reported parts, not fabrication");
        assert_eq!(payload["prompt_tokens"], 30);
        assert_eq!(payload["completion_tokens"], 12);
    }


    #[test]
    fn split_accumulates_across_attempts_and_stays_absent_when_never_reported() {
        let call = |prompt, completion| MapCall {
            counts: darkmux_trajectory::UsageCounts { prompt, completion, ..Default::default() },
            reported_model: None,
        };
        let never = MapItemResult::tokens_of(&[call(None, None)]);
        assert_eq!((never.prompt_tokens, never.completion_tokens), (None, None));
        let both = MapItemResult::tokens_of(&[call(None, None), call(Some(10), Some(4)), call(Some(7), Some(3))]);
        assert_eq!((both.prompt_tokens, both.completion_tokens), (Some(17), Some(7)));
        let half = MapItemResult::tokens_of(&[call(Some(5), None)]);
        assert_eq!((half.prompt_tokens, half.completion_tokens), (Some(5), None));
    }

    #[test]
    fn dispatch_map_aggregate_record_sums_tokens_and_counts_outcomes() {
        let results = vec![
            MapItemResult { index: 0, ok: true, content: "a".to_string(), error: None, total_tokens: Some(100), prompt_tokens: None, completion_tokens: None, reasoning_tokens: None, cached_tokens: None, served_model: None, wall_ms: 0, retried: 0, stopped_at_cap: false, cut_by_stop: false },
            MapItemResult { index: 1, ok: false, content: String::new(), error: Some("boom".to_string()), total_tokens: None, prompt_tokens: None, completion_tokens: None, reasoning_tokens: None, cached_tokens: None, served_model: None, wall_ms: 0, retried: 0, stopped_at_cap: false, cut_by_stop: false },
            MapItemResult { index: 2, ok: true, content: "c".to_string(), error: None, total_tokens: Some(250), prompt_tokens: None, completion_tokens: None, reasoning_tokens: None, cached_tokens: None, served_model: None, wall_ms: 0, retried: 0, stopped_at_cap: false, cut_by_stop: false },
        ];
        let s = map_step(json!({}));
        let rec = DispatchMapStepKind::aggregate_record(&task_session(), &s, "m", true, &results, results.len());
        let p = rec.payload_json();
        assert_eq!(p["kind"], "dispatch.map");
        assert_eq!(p["items_in"], 3);
        assert_eq!(p["ok_count"], 2);
        assert_eq!(p["failed_count"], 1);
        assert_eq!(p["unmanaged"], true);
        assert_eq!(p["total_tokens"], 350, "summed across items, absent usage counted as 0 here");
        assert!(
            matches!(rec.level, darkmux_flow::Level::Warn),
            "any failed item raises the level"
        );

        let clean = vec![MapItemResult { index: 0, ok: true, content: "a".to_string(), error: None, total_tokens: Some(5), prompt_tokens: None, completion_tokens: None, reasoning_tokens: None, cached_tokens: None, served_model: None, wall_ms: 0, retried: 0, stopped_at_cap: false, cut_by_stop: false }];
        let rec = DispatchMapStepKind::aggregate_record(&task_session(), &s, "m", false, &clean, clean.len());
        assert!(matches!(rec.level, darkmux_flow::Level::Info));
        assert_eq!(rec.payload_json()["unmanaged"], false);
    }

    fn map_item(index: usize, ok: bool) -> MapItemResult {
        MapItemResult {
            index,
            ok,
            content: String::new(),
            error: (!ok).then(|| format!("item {index} boom")),
            total_tokens: None,
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            served_model: None,
            wall_ms: 0,
            retried: 0,
            stopped_at_cap: false,
            cut_by_stop: false,
        }
    }

    fn run_of(results: &[MapItemResult]) -> MapRun {
        MapRun {
            outcome: StepOutcome { output: serde_json::to_string(results).unwrap(), flow_records: Vec::new(), degraded: None },
            verdict: MapVerdict::of(results, results.len()),
        }
    }

    #[test]
    fn map_run_verdict_maps_item_outcomes_to_the_step_outcome() {
        let all_failed = run_of(&[map_item(0, false), map_item(1, false)]).into_outcome("m1");
        let msg = format!("{:#}", all_failed.expect_err("every item failed, so the step errors"));
        assert!(msg.contains("all 2 item(s) failed") && msg.contains("item 0 boom"), "{msg}");

        let partial = run_of(&[map_item(0, true), map_item(1, false), map_item(2, true)]).into_outcome("m1").unwrap();
        assert_eq!(partial.degraded.as_deref(), Some("dispatch.map step `m1`: 1 of 3 item(s) failed"));
        let kept: Vec<MapItemResult> = serde_json::from_str(&partial.output).unwrap();
        assert_eq!(kept.len(), 3, "a degraded step still delivers every item's result");

        let clean = run_of(&[map_item(0, true), map_item(1, true)]).into_outcome("m1").unwrap();
        assert_eq!(clean.degraded, None);
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_where_every_item_failed_errors_the_step() {
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe { std::env::set_var(url_key, "http://127.0.0.1:1") };
        let s = map_step(json!({
            "model": "m",
            "user_template": "check {item}",
            "collection": ["a", "b"],
            "timeout_seconds": 1,
        }));
        let result = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test());
        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
        let msg = format!("{:#}", result.expect_err("all items failed"));
        assert!(msg.contains("all 2 item(s) failed"), "{msg}");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_local_per_item_error_isolation_continues_past_a_failure() {
        // Port 1 refuses immediately, so every item's dispatch errors.
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, "http://127.0.0.1:1");
        }
        let s = map_step(json!({
            "model": "m",
            "user_template": "check {item}",
            "collection": ["a", "b", "c"],
            "timeout_seconds": 1,
        }));
        let out = DispatchMapStepKind.run_map(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap().outcome;
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 3, "every item produced a result despite each failing");
        assert!(results.iter().all(|r| !r.ok), "each item's dispatch failed and was isolated");
        assert!(results.iter().all(|r| r.error.is_some()), "each failure named");
        assert_eq!(results[0].index, 0);
        assert_eq!(results[2].index, 2);
        assert_eq!(out.flow_records.len(), 4);
        let agg = out.flow_records.last().unwrap().payload_json();
        assert_eq!(agg["items_in"], 3);
        assert_eq!(agg["ok_count"], 0);
        assert_eq!(agg["failed_count"], 3);
        assert_eq!(agg["total_tokens"], 0);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_single_item_degenerate_case_still_produces_one_result() {
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, "http://127.0.0.1:1");
        }
        let s = map_step(json!({
            "model": "m",
            "user_template": "check {item}",
            "collection": ["only"],
            "timeout_seconds": 1,
        }));
        let out = DispatchMapStepKind.run_map(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap().outcome;
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].index, 0);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_a_zero_step_cap_under_warn_dispatches_every_item() {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let seen = calls.clone();
        clear_hosted_override();
        install_hosted_override(move |_req| {
            seen.set(seen.get() + 1);
            Ok(hosted_reply(Some(10)))
        });
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a", "b", "c"],
            "endpoint": { "url": "https://example.com", "limits": { "tokens_per_dispatch": 0 } },
        }));
        let out = DispatchMapStepKind
            .run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.ok), "{results:?}");
        assert_eq!(calls.get(), 3, "every item dispatched");
    }

    // (#1442) `MAP_HOSTED_OVERRIDE` makes item 1 a real spending hosted dispatch, so mid-collection behavior runs without a network.

    fn install_hosted_override(
        f: impl Fn(&crate::single_shot::HostedSingleShotRequest) -> Result<crate::single_shot::SingleShotReply>
            + 'static,
    ) {
        MAP_HOSTED_OVERRIDE.with(|o| *o.borrow_mut() = Some(Box::new(f)));
    }
    fn clear_hosted_override() {
        MAP_HOSTED_OVERRIDE.with(|o| *o.borrow_mut() = None);
    }
    fn hosted_reply(total: Option<u64>) -> crate::single_shot::SingleShotReply {
        crate::single_shot::SingleShotReply {
            content: "flag".to_string(),
            model: Some("hosted".to_string()),
            counts: darkmux_trajectory::UsageCounts { total, ..Default::default() },
            finish_reason: None,
        }
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_each_item_has_its_own_dispatch_cap_and_keeps_going_under_warn() {
        let _state = darkmux_types::test_isolation::IsolatedState::new(); // pins HOME/DARKMUX_HOME: the step budget's `budget.warn` goes to the real flow sink otherwise
        clear_hosted_override();
        install_hosted_override(|_req| Ok(hosted_reply(Some(100))));
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a", "b", "c"],
            "endpoint": { "url": "https://example.com", "limits": { "tokens_per_dispatch": 100 } },
        }));
        let env = std::rc::Rc::new(crate::budget::tests::FakeEnv::new(vec![]));
        let out = crate::budget::with_test_env(env.clone(), || {
            DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap()
        });
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 3);
        for r in &results {
            assert!(r.ok, "item {} dispatched: {r:?}", r.index);
            assert_eq!(r.total_tokens, Some(100));
        }
        assert_eq!(
            env.actions(),
            vec![darkmux_flow::FlowAction::BudgetWarn; 3],
            "one warning per item: each item is its own dispatch with its own cap"
        );
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_hosted_reply_without_usage_stays_honest_none_at_run_level() {
        clear_hosted_override();
        install_hosted_override(|_req| Ok(hosted_reply(None)));
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a", "b"],
            "endpoint": { "url": "https://example.com" },
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.ok), "both dispatched");
        assert!(
            results.iter().all(|r| r.total_tokens.is_none()),
            "no fabricated token count when the endpoint omitted usage"
        );
    }

    // ── (#1442) dispatch.map retry_on_empty ─────────────────────────────

    /// Walks the script one entry per call, clamping to the last entry once exhausted.
    fn install_scripted_hosted(script: Vec<(&'static str, Option<u64>)>) {
        let idx = std::cell::Cell::new(0usize);
        let script = std::rc::Rc::new(script);
        install_hosted_override(move |_req| {
            let i = idx.get().min(script.len().saturating_sub(1));
            idx.set(idx.get() + 1);
            let (content, total) = script[i];
            Ok(crate::single_shot::SingleShotReply {
                content: content.to_string(),
                model: Some("hosted".to_string()),
                counts: darkmux_trajectory::UsageCounts { total, ..Default::default() },
                finish_reason: None,
            })
        });
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_retry_on_empty_retries_then_succeeds() {
        clear_hosted_override();
        install_scripted_hosted(vec![("", Some(50)), ("flag", Some(70))]);
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
            "retry_on_empty": 1,
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "the retry produced usable content");
        assert_eq!(results[0].content, "flag");
        assert_eq!(results[0].total_tokens, Some(120), "tokens billed across BOTH attempts");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_retry_on_empty_gives_up_honestly() {
        clear_hosted_override();
        install_scripted_hosted(vec![("", Some(50)), ("   ", Some(60))]);
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
            "retry_on_empty": 1,
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "it dispatched — the empty content is a real, honest zero");
        assert!(results[0].content.is_empty(), "no usable content after the retries");
        assert_eq!(results[0].total_tokens, Some(110), "every attempt's spend billed");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_retry_on_empty_default_off_accepts_the_first_empty_reply() {
        clear_hosted_override();
        // A wrongly fired retry would show "would-be-retry" content and 90 tokens.
        install_scripted_hosted(vec![("", Some(40)), ("would-be-retry", Some(50))]);
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].ok);
        assert!(results[0].content.is_empty(), "default off does not retry the empty reply");
        assert_eq!(results[0].total_tokens, Some(40), "exactly one call was made");
    }

    // ── (#1605) dispatch.map retry_on_error ──────────────────────────────

    /// Walks one entry per call, clamping to the last, and counts the calls that fired.
    fn install_scripted_hosted_outcomes(
        script: Vec<Result<(&'static str, Option<u64>)>>,
    ) -> std::rc::Rc<std::cell::Cell<usize>> {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let calls_inner = calls.clone();
        let idx = std::cell::Cell::new(0usize);
        let script = std::rc::Rc::new(script);
        install_hosted_override(move |_req| {
            calls_inner.set(calls_inner.get() + 1);
            let i = idx.get().min(script.len().saturating_sub(1));
            idx.set(idx.get() + 1);
            match &script[i] {
                Ok((content, total)) => Ok(crate::single_shot::SingleShotReply {
                    content: content.to_string(),
                    model: Some("hosted".to_string()),
                    counts: darkmux_trajectory::UsageCounts { total: *total, ..Default::default() },
                    finish_reason: None,
                }),
                Err(e) => Err(anyhow!("{e}")),
            }
        });
        calls
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_retry_on_error_retries_then_succeeds() {
        clear_hosted_override();
        let calls = install_scripted_hosted_outcomes(vec![
            Err(anyhow!("transient: connection reset")),
            Ok(("flag", Some(70))),
        ]);
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
            "retry_on_error": 1,
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "the retry recovered the item");
        assert_eq!(results[0].content, "flag");
        assert_eq!(results[0].retried, 1, "exactly one error-retry was consumed");
        assert_eq!(calls.get(), 2, "exactly two calls fired: the failed attempt + the one retry");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_retry_on_error_bounded_to_one_never_retries_twice() {
        clear_hosted_override();
        let calls = install_scripted_hosted_outcomes(vec![
            Err(anyhow!("first failure")),
            Err(anyhow!("second failure")),
            Ok(("would never be reached", Some(999))),
        ]);
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
            "retry_on_error": 1,
        }));
        let out = DispatchMapStepKind.run_map(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap().outcome;
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok, "both attempts failed — isolated, never fabricated a success");
        assert_eq!(results[0].retried, 1, "the one permitted retry was consumed");
        assert!(
            results[0].error.as_deref().unwrap().contains("second failure"),
            "the LAST attempt's error is what's recorded: {:?}",
            results[0].error
        );
        assert_eq!(calls.get(), 2, "bounded to exactly one retry — never a third call");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_retry_on_error_default_off_isolates_immediately() {
        clear_hosted_override();
        let calls = install_scripted_hosted_outcomes(vec![
            Err(anyhow!("boom")),
            Ok(("would never be reached", Some(999))),
        ]);
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
        }));
        let out = DispatchMapStepKind.run_map(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap().outcome;
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        assert_eq!(results[0].retried, 0, "no retry budget — never retried");
        assert_eq!(calls.get(), 1, "exactly one call — the historical no-retry-on-error behavior");
    }

    #[test]
    #[serial_test::serial]
    fn a_stop_during_the_first_call_of_a_map_sends_nothing_more() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let _state = darkmux_types::test_isolation::IsolatedState::new(); // budget records stay off the real flow sink
        let marker = darkmux_types::interrupt::INTERRUPTED_BY_SIGNAL;
        for (arm, endpoint) in [("local", None), ("hosted", Some(json!({ "url": "https://example.com" })))] {
            for call_cut in [true, false] {
                let case = format!("{arm} item, call cut off: {call_cut}");
                darkmux_types::interrupt::reset_for_test();
                let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let seen = Arc::clone(&calls);
                let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    darkmux_types::interrupt::raise_for_test();
                    if call_cut {
                        // What the reap watchdog's kill of the in-flight request returns.
                        return Err(anyhow!("hosted dispatch {marker}: the request was killed mid-flight"));
                    }
                    Ok(crate::single_shot::SingleShotReply {
                        content: "answer".into(),
                        model: None,
                        counts: darkmux_trajectory::UsageCounts { total: Some(10), ..Default::default() },
                        finish_reason: None,
                    })
                });
                let mut config = json!({
                    "model": "m",
                    "user_template": "check {item}",
                    "collection": ["a", "b", "c", "d", "e"],
                    "retry_on_error": 2,
                    "retry_on_empty": 2,
                });
                if let Some(ep) = &endpoint {
                    config["endpoint"] = ep.clone();
                }
                let (tx, rx) = std::sync::mpsc::channel();
                let ctx = StepRunCtx::new(crate::test_run(), Some(tx), Some(ovr), Arc::new(crate::step_kinds::ArtifactBus::new()));
                let result = DispatchMapStepKind.run(&map_step(config), &empty_task(), &BTreeMap::new(), &ctx);
                drop(ctx);
                darkmux_types::interrupt::reset_for_test();
                let records: Vec<darkmux_flow::FlowRecord> = rx
                    .into_iter()
                    .filter_map(|sig| match sig {
                        crate::step_kinds::WaveSignal::Record(r) => Some(r),
                        _ => None,
                    })
                    .collect();
                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "{case}: no model call after the stop");
                let bookends: Vec<&darkmux_flow::FlowRecord> =
                    records.iter().filter(|r| r.action.bookend().is_some()).collect();
                let actions: Vec<&str> = bookends.iter().map(|r| r.action.as_str()).collect();
                let terminal = if call_cut { "dispatch.error" } else { "dispatch.complete" };
                assert_eq!(actions, ["dispatch.start", terminal], "{case}: one execution, opened and closed once");
                if call_cut {
                    assert_eq!(bookends[1].payload_json()["stop_reason"], "interrupted", "{case}: the terminal names the stop");
                }
                let aggregate = records
                    .iter()
                    .map(|r| r.payload_json())
                    .find(|p| p["items_in"].is_u64())
                    .unwrap_or_else(|| panic!("{case}: the map's aggregate record"));
                let ok = u64::from(!call_cut);
                assert_eq!(
                    (aggregate["items_in"].as_u64(), aggregate["ok_count"].as_u64(), aggregate["failed_count"].as_u64()),
                    (Some(5), Some(ok), Some(0)),
                    "{case}: the items the stop kept from running are not failures"
                );
                let err = result.expect_err("a stopped map never ends as a success").to_string();
                assert!(err.contains(marker) && err.contains("4 of 5 item(s) not run"), "{case}: {err}");
            }
        }
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn an_abort_of_its_phase_during_a_maps_first_call_sends_nothing_more() {
        let run = crate::test_run();
        for call_cut in [true, false] {
            let _state = darkmux_types::test_isolation::IsolatedState::new();
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seen = Arc::clone(&calls);
            let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::step_stop::tests::abort_phase(&crate::test_run(), "p1");
                anyhow::ensure!(!call_cut, "the endpoint closed the connection");
                Ok(crate::single_shot::SingleShotReply {
                    content: "answer".into(),
                    model: None,
                    counts: Default::default(),
                    finish_reason: None,
                })
            });
            let config = json!({ "model": "m", "user_template": "check {item}", "collection": ["a", "b", "c"], "retry_on_error": 2 });
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = StepRunCtx::new(run.clone(), Some(tx), Some(ovr), Arc::new(crate::step_kinds::ArtifactBus::new()));
            let result = crate::step_stop::within(&run, "p1", || {
                DispatchMapStepKind.run(&map_step(config), &empty_task(), &BTreeMap::new(), &ctx)
            });
            drop(ctx);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "call cut: {call_cut}: no model call after the abort");
            let err = result.expect_err("a stopped map never ends as a success").to_string();
            let cut = format!("2 of 3 item(s) not run and {} cut off", usize::from(call_cut));
            assert!(err.contains(&cut) && err.contains("`darkmux mission abort --phase`"), "{err}");
            let stops: Vec<Option<String>> = rx
                .into_iter()
                .filter_map(|sig| match sig {
                    crate::step_kinds::WaveSignal::Record(darkmux_flow::FlowRecord {
                        payload: Some(darkmux_flow::Payload::DispatchError(p)), ..
                    }) => Some(p.stop_reason),
                    _ => None,
                })
                .collect();
            let expected = if call_cut { vec![Some("darkmux mission abort --phase".to_string())] } else { vec![] };
            assert_eq!(stops, expected, "the call the abort cut off names it");
        }
    }

    #[test]
    fn dispatch_map_retry_on_error_out_of_range_is_a_loud_config_error() {
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "retry_on_error": u64::from(u32::MAX) + 1,
        }));
        let err = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        assert!(err.to_string().contains("retry_on_error"), "{err}");
    }

    #[test]
    fn dispatch_map_retry_on_empty_out_of_range_is_a_loud_config_error() {
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "retry_on_empty": u64::from(u32::MAX) + 1,
        }));
        let err = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("retry_on_empty"), "{msg}");
        assert!(msg.contains("exceeds the maximum"), "{msg}");
    }

    #[test]
    fn dispatch_map_retry_on_empty_wrong_type_is_a_loud_config_error() {
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "retry_on_empty": "lots",
        }));
        let err = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("retry_on_empty"), "{msg}");
        assert!(msg.contains("non-negative integer"), "{msg}");
    }

    // ── (#1442) per-item served_model + wall_ms telemetry ───────────────

    fn install_hosted_delayed(delay_ms: u64, served: Option<&'static str>, total: Option<u64>) {
        install_hosted_override(move |_req| {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            Ok(crate::single_shot::SingleShotReply {
                content: "flag".to_string(),
                model: served.map(str::to_string),
                counts: darkmux_trajectory::UsageCounts { total, ..Default::default() },
                finish_reason: None,
            })
        });
    }

    #[test]
    #[serial_test::serial] // mutates the remote-budget env var
    fn dispatch_map_hosted_emits_liveness_bookends_carrying_the_endpoint() {
        clear_hosted_override();
        install_hosted_delayed(1, None, Some(42));
        let s = map_step(json!({
            "model": "gpt-4o",
            "user_template": "check {item}",
            "collection": ["a", "b"],
            "endpoint": { "url": "https://example.cognitiveservices.azure.com" },
        }));
        // The batched `run()` path emits no bookends, so drive `run_streaming` with a live emitter.
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), 
            Some(tx),
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );
        DispatchMapStepKind
            .run(&s, &empty_task(), &BTreeMap::new(), &ctx)
            .unwrap();
        drop(ctx);
        clear_hosted_override();

        let emitted: Vec<darkmux_flow::FlowRecord> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .collect();
        let bookends: Vec<&darkmux_flow::FlowRecord> = emitted.iter().filter(|r| r.action.bookend().is_some()).collect();
        let actions: Vec<&str> = bookends.iter().map(|r| r.action.as_str()).collect();
        assert_eq!(
            actions,
            ["dispatch.start", "dispatch.complete", "dispatch.start", "dispatch.complete"],
            "a 2-item map is 2 executions, each opened and closed in turn"
        );
        let id_of = |r: &darkmux_flow::FlowRecord| r.execution_id.clone().expect("a bookend names its execution");
        assert_eq!(id_of(bookends[0]), id_of(bookends[1]), "an item's start and terminal name one execution");
        assert_eq!(id_of(bookends[2]), id_of(bookends[3]));
        assert_ne!(id_of(bookends[0]), id_of(bookends[2]), "two items are two executions");
        for (bookend, index) in [(bookends[0], 0), (bookends[1], 0), (bookends[2], 1), (bookends[3], 1)] {
            assert_eq!(bookend.payload_json()["item_index"].as_u64(), Some(index), "{bookend:?}");
        }
        for start in [bookends[0], bookends[2]] {
            assert_eq!(
                start.payload_json()["endpoint"],
                "azure:example.cognitiveservices.azure.com/gpt-4o",
                "the START names where the seat runs, before any terminal exists"
            );
        }
        for terminal in [bookends[1], bookends[3]] {
            let payload = terminal.payload_json();
            assert_eq!(
                payload["endpoint"], "azure:example.cognitiveservices.azure.com/gpt-4o",
                "the terminal names WHERE the seat ran, in the one format the viewer parses"
            );
            assert!(payload.get("remote_tokens").is_none(), "tokens are on the usage record, not the terminal: {payload}");
            assert_eq!(payload["total_turns"].as_u64(), Some(1), "an item that produced a reply is one turn");
            assert!(payload["wall_ms"].is_u64(), "and carries its own wall clock: {payload}");
            assert_eq!(
                terminal.session_id.as_deref(),
                Some(darkmux_types::session_id::SessionId::task(crate::test_run(), "t1").wire().as_str()),
                "SAME session as the seat's token records: that join is the whole point"
            );
        }
        let usage: Vec<_> = emitted.iter().filter(|r| r.action == darkmux_flow::FlowAction::TelemetryTokens).collect();
        assert_eq!(usage.len(), 2);
        assert_eq!(id_of(usage[0]), id_of(bookends[0]));
        assert_eq!(id_of(usage[1]), id_of(bookends[2]));
    }

    // ── the run bracket around N executions (contract 8) ────────────────

    fn bracketed_map_records(
        item_reply: impl Fn(usize) -> Result<crate::single_shot::SingleShotReply> + 'static,
        close_as: darkmux_flow::FlowAction,
    ) -> Vec<darkmux_flow::FlowRecord> {
        let run_session = darkmux_types::session_id::SessionId::run(crate::test_run());
        let run_record = |action| {
            darkmux_flow::FlowRecord::for_session(
                &run_session,
                darkmux_flow::Level::Info,
                darkmux_flow::Category::Work,
                darkmux_flow::Stage::Dispatch,
                action,
                "bracket-test",
            )
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let record_tx = tx.clone();
        let mut sink = move |r: darkmux_flow::FlowRecord| {
            let _ = record_tx.send(crate::step_kinds::WaveSignal::Record(r));
        };
        let calls = std::cell::Cell::new(0usize);
        clear_hosted_override();
        install_hosted_override(move |_req| {
            let n = calls.get();
            calls.set(n + 1);
            item_reply(n)
        });
        let s = map_step(json!({
            "model": "gpt-4o",
            "user_template": "check {item}",
            "collection": ["a", "b", "c"],
            "endpoint": { "url": "https://example.cognitiveservices.azure.com" },
        }));
        let ctx = StepRunCtx::new(
            crate::test_run(),
            Some(tx),
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = darkmux_flow::BookendGuard::new(&mut sink, |_id, _kind| run_record(darkmux_flow::FlowAction::RunError));
            guard.open("run", "run", run_record(darkmux_flow::FlowAction::RunStart));
            DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx).unwrap();
            guard.close("run", run_record(close_as));
        }));
        std::panic::set_hook(prev_hook);
        clear_hosted_override();
        drop(unwound);
        // Every sender must be gone for the channel to end.
        drop(sink);
        drop(ctx);
        rx.into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .filter(|r| r.action.bookend().is_some())
            .collect()
    }

    fn assert_run_bracket(records: &[darkmux_flow::FlowRecord], executions: usize, run_terminal: darkmux_flow::FlowAction) -> Vec<darkmux_flow::FlowAction> {
        let actions: Vec<darkmux_flow::FlowAction> = records.iter().map(|r| r.action.clone()).collect();
        assert_eq!(actions.first(), Some(&darkmux_flow::FlowAction::RunStart), "{actions:?}");
        assert_eq!(actions.last(), Some(&run_terminal), "{actions:?}");
        let inner = &records[1..records.len() - 1];
        assert_eq!(inner.len(), executions * 2, "{actions:?}");
        let mut seen = std::collections::HashSet::new();
        let mut terminals = Vec::new();
        for pair in inner.chunks(2) {
            assert_eq!(pair[0].action, darkmux_flow::FlowAction::DispatchStart, "{actions:?}");
            assert!(pair[1].action.bookend().is_some_and(|b| b.edge.is_terminal()), "{actions:?}");
            let id = pair[0].execution_id.clone().expect("an execution bookend names its execution");
            assert_eq!(pair[1].execution_id.as_ref(), Some(&id), "a pair names one execution: {actions:?}");
            assert!(seen.insert(id), "two executions share an id: {actions:?}");
            terminals.push(pair[1].action.clone());
        }
        assert!(
            records[0].execution_id.is_none() && records[records.len() - 1].execution_id.is_none(),
            "the run grain names no execution"
        );
        terminals
    }

    #[test]
    #[serial_test::serial]
    fn a_map_inside_a_run_is_run_start_then_n_executions_then_run_complete() {
        use darkmux_flow::FlowAction as A;
        let records = bracketed_map_records(|_| Ok(hosted_reply(Some(7))), A::RunComplete);
        let terminals = assert_run_bracket(&records, 3, A::RunComplete);
        assert_eq!(terminals, [A::DispatchComplete, A::DispatchComplete, A::DispatchComplete]);
    }

    #[test]
    #[serial_test::serial]
    fn an_erroring_item_is_one_errored_execution_inside_a_completed_run() {
        use darkmux_flow::FlowAction as A;
        let records = bracketed_map_records(
            |n| if n == 1 { Err(anyhow!("upstream 500")) } else { Ok(hosted_reply(Some(7))) },
            A::RunComplete,
        );
        let terminals = assert_run_bracket(&records, 3, A::RunComplete);
        assert_eq!(terminals, [A::DispatchComplete, A::DispatchError, A::DispatchComplete]);
    }

    #[test]
    #[serial_test::serial]
    fn a_panic_mid_item_closes_its_execution_and_then_the_run_by_raii() {
        use darkmux_flow::FlowAction as A;
        let records = bracketed_map_records(
            |n| if n == 1 { panic!("simulated mid-item panic") } else { Ok(hosted_reply(Some(7))) },
            A::RunComplete,
        );
        let terminals = assert_run_bracket(&records, 2, A::RunError);
        assert_eq!(terminals, [A::DispatchComplete, A::DispatchError]);
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn dispatch_map_local_streaming_bookends_carry_the_namespaced_identifier() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"model": "darkmux:qwen3-4b"}"#);
            then.status(200).header("content-type", "application/json").json_body(json!({
                "id": "mock-1",
                "object": "chat.completion",
                "created": 0,
                "model": "qwen3-4b",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
            }));
        });

        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, server.base_url());
        }

        let s = map_step(json!({
            "model": "qwen3-4b",
            "user_template": "check {item}",
            "collection": ["a"],
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), 
            Some(tx),
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );
        let result = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx);
        drop(ctx);

        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }

        result.expect("the mock only answers the namespaced body");
        mock.assert_hits(1);

        let emitted: Vec<darkmux_flow::FlowRecord> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .collect();
        let bookends: Vec<&darkmux_flow::FlowRecord> =
            emitted.iter().filter(|r| matches!(r.action, darkmux_flow::FlowAction::DispatchStart | darkmux_flow::FlowAction::DispatchComplete | darkmux_flow::FlowAction::DispatchError)).collect();
        assert_eq!(bookends.len(), 2, "expected a start and a complete bookend: {emitted:?}");
        for rec in &bookends {
            assert_eq!(
                rec.model.as_deref(),
                Some("darkmux:qwen3-4b"),
                "bookend record must carry the namespaced identifier the map step actually \
                 addressed: {rec:?}"
            );
        }
    }

    // ── (#2344) dispatch.map — session-presence heartbeat ────────────────

    /// Parses RESP: one read can hold several commands (a reconnect handshake beside a `DEL`), so only a real `SET` counts.
    fn recorded_sets(entries: &[String], key: impl Fn(&str) -> bool) -> Vec<&str> {
        const SET: &str = "$3\r\nSET\r\n";
        let mut values = Vec::new();
        for entry in entries {
            for (at, _) in entry.match_indices(SET) {
                let rest = &entry[at + SET.len()..];
                if let Some((k, rest)) = resp_bulk(rest) {
                    if let Some((v, _)) = resp_bulk(rest).filter(|_| key(k)) {
                        values.push(v);
                    }
                }
            }
        }
        values
    }

    fn resp_bulk(s: &str) -> Option<(&str, &str)> {
        let (len, rest) = s.strip_prefix('$')?.split_once("\r\n")?;
        let len: usize = len.parse().ok()?;
        let body = rest.get(..len)?;
        Some((body, rest.get(len..)?.strip_prefix("\r\n")?))
    }

    #[test]
    fn recorded_sets_counts_set_commands_not_a_handshake_read_beside_a_del() {
        let k = "darkmux:session-presence:m-test.task.t1";
        let hello = "*4\r\n$6\r\nCLIENT\r\n$7\r\nSETINFO\r\n$8\r\nLIB-NAME\r\n$8\r\nredis-rs\r\n";
        let entries = vec![
            hello.to_string(),
            format!("*5\r\n$3\r\nSET\r\n${}\r\n{k}\r\n$4\r\nbeat\r\n$2\r\nEX\r\n$2\r\n15\r\n", k.len()),
            "*6\r\n$3\r\nSET\r\n$45\r\ndarkmux:edge-claim:session-end:m-test.task.t1\r\n$1\r\n1\r\n$2\r\nNX\r\n$2\r\nEX\r\n$2\r\n60\r\n".to_string(),
            format!("{hello}*2\r\n$3\r\nDEL\r\n${}\r\n{k}\r\n", k.len()),
        ];
        assert_eq!(recorded_sets(&entries, |key| key == k), vec!["beat"]);
        assert_eq!(recorded_sets(&entries, |key| key.starts_with("darkmux:session-presence:")), vec!["beat"]);
        // A longer key with the same prefix is a different key.
        let t10 = format!("*3\r\n$3\r\nSET\r\n${}\r\n{k}0\r\n$1\r\nx\r\n", k.len() + 1);
        assert!(recorded_sets(&[t10], |key| key == k).is_empty());
    }

    /// A fake Redis peer that ACKS everything, unlike `spawn_silent_redis_peer`: the emitter hangs without replies.
    /// One read is one log entry; ~161-byte commands into a 4 KiB buffer have not been seen to split.
    fn spawn_acking_recording_redis_server(log: Arc<Mutex<Vec<String>>>) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    use std::io::{Read, Write};
                    // Two `+OK`s for the `CLIENT SETINFO` pair redis-rs sends on connect.
                    let _ = stream.write_all(b"+OK\r\n+OK\r\n");
                    let _ = stream.flush();
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(2000)));
                    let mut buf = [0u8; 4096];
                    // Each darkmux-flow call opens a fresh connection per command.
                    for _ in 0..4 {
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                log.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).into_owned());
                                let _ = stream.write_all(b"+OK\r\n");
                                let _ = stream.flush();
                            }
                        }
                    }
                });
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        port
    }

    fn for_healthy_and_refused_hubs(mut f: impl FnMut(bool)) {
        let (port, _log) = darkmux_flow::spawn_acking_redis_peer();
        let prev = std::env::var("DARKMUX_REDIS_URL").ok();
        for (url, landed) in [
            (format!("redis://127.0.0.1:{port}"), true),
            (format!("redis://127.0.0.1:{}", darkmux_flow::refused_redis_port()), false),
        ] {
            unsafe { std::env::set_var("DARKMUX_REDIS_URL", url) };
            f(landed);
        }
        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_REDIS_URL", v) },
            None => unsafe { std::env::remove_var("DARKMUX_REDIS_URL") },
        }
    }

    #[test]
    #[serial_test::serial] // mutates the DARKMUX_REDIS_URL env var
    fn dispatch_map_items_promise_the_beat_exactly_when_the_first_beat_landed() {
        for_healthy_and_refused_hubs(|landed| {
            let ovr: MapDispatchOverride = Arc::new(|_call: &OverrideDispatchCall<'_>| {
                Ok(crate::single_shot::SingleShotReply {
                    content: "ok".to_string(),
                    model: None,
                    counts: darkmux_trajectory::UsageCounts { total: Some(5), ..Default::default() },
                    finish_reason: None,
                })
            });
            let s = map_step(json!({ "model": "qwen3.6-35b", "user_template": "check {item}", "collection": ["a", "b"] }));
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = StepRunCtx::new(crate::test_run(), Some(tx), Some(ovr), Arc::new(crate::step_kinds::ArtifactBus::new()));
            DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx).unwrap();
            drop(ctx);
            let starts: Vec<serde_json::Value> = rx
                .into_iter()
                .filter_map(|sig| match sig {
                    crate::step_kinds::WaveSignal::Record(r) if r.action == darkmux_flow::FlowAction::DispatchStart => Some(r.payload_json()),
                    _ => None,
                })
                .collect();
            assert_eq!(starts.len(), 2, "one start per item");
            for start in &starts {
                assert_eq!(start.get("beats").and_then(|b| b.as_bool()), landed.then_some(true), "landed={landed}: {start}");
            }
        });
    }

    #[test]
    #[serial_test::serial] // mutates the DARKMUX_REDIS_URL env var
    fn dispatch_single_shot_promises_the_beat_exactly_when_the_first_beat_landed() {
        use httpmock::prelude::*;
        for_healthy_and_refused_hubs(|landed| {
            let server = MockServer::start();
            let _mock = server.mock(|when, then| {
                when.method(POST).path("/v1/chat/completions");
                then.status(200).header("content-type", "application/json").json_body(json!({
                    "id": "mock-1", "object": "chat.completion", "created": 0, "model": "gpt-5.1",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 },
                }));
            });
            let s = step("s1", "dispatch.single_shot", json!({ "model": "gpt-5.1", "user": "hello", "endpoint": { "url": format!("{}/v1", server.base_url()) } }));
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = StepRunCtx::new(crate::test_run(), Some(tx), None, Arc::new(crate::step_kinds::ArtifactBus::new()));
            DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx).expect("the mock endpoint answers");
            drop(ctx);
            let start = rx
                .into_iter()
                .find_map(|sig| match sig {
                    crate::step_kinds::WaveSignal::Record(r) if r.action == darkmux_flow::FlowAction::DispatchStart => Some(r.payload_json()),
                    _ => None,
                })
                .expect("a start");
            assert_eq!(start.get("beats").and_then(|b| b.as_bool()), landed.then_some(true), "landed={landed}: {start}");
        });
    }

    /// Why: #3793.
    #[test]
    #[serial_test::serial]
    fn a_password_in_a_steps_own_endpoint_url_is_sent_as_basic_and_is_in_no_record_or_error() {
        use httpmock::prelude::*;
        for (status, kind) in [(200, "dispatch.single_shot"), (401, "dispatch.single_shot"), (200, "dispatch.map"), (401, "dispatch.map")] {
            let server = MockServer::start();
            let mock = server.mock(|when, then| {
                when.method(POST).path("/v1/chat/completions").header("authorization", "Basic a2FpbjpzM2NyZXQhcGFzcw==");
                then.status(status).header("content-type", "application/json").json_body(json!({
                    "id": "mock-1", "object": "chat.completion", "created": 0, "model": "gpt-5.1",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 },
                }));
            });
            let url = format!("{}/v1", server.base_url().replace("http://", "http://kain:s3cret%21pass@"));
            let map = kind == "dispatch.map";
            let config = if map {
                json!({ "model": "gpt-5.1", "endpoint": { "url": url }, "user_template": "check {item}", "collection": ["a"] })
            } else {
                json!({ "model": "gpt-5.1", "endpoint": { "url": url }, "user": "hello" })
            };
            let s = step("s1", kind, config);
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = StepRunCtx::new(crate::test_run(), Some(tx), None, Arc::new(crate::step_kinds::ArtifactBus::new()));
            let done = if map {
                DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx)
            } else {
                DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx)
            };
            drop(ctx);
            mock.assert();
            let records = rx.into_iter().filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => serde_json::to_string(&r).ok(),
                _ => None,
            });
            let said = format!("{done:?} {}", records.collect::<String>());
            assert!(said.contains("dispatch.start"), "{said}");
            for secret in ["s3cret", "a2FpbjpzM2", "kain"] {
                assert!(!said.contains(secret), "{kind} {status}: {secret} in {said}");
            }
        }
    }

    #[test]
    #[serial_test::serial] // mutates the DARKMUX_REDIS_URL env var
    fn dispatch_map_writes_and_releases_a_session_presence_beat() {
        // Does NOT assert the final `DEL`: it is best-effort, and under CPU load the fake peer reproduces the blip.
        // Asserted instead: `stop()`'s `SET NX` landed, and no second `SET` came after a full beat interval.
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let port = spawn_acking_recording_redis_server(Arc::clone(&log));

        let prev = std::env::var("DARKMUX_REDIS_URL").ok();
        unsafe {
            std::env::set_var("DARKMUX_REDIS_URL", format!("redis://127.0.0.1:{port}"));
        }

        // The sleep gives the beat thread a window for its first `SET` before `run_map` calls `.stop()`.
        let ovr: MapDispatchOverride = Arc::new(move |_call: &OverrideDispatchCall<'_>| {
            std::thread::sleep(std::time::Duration::from_millis(300));
            Ok(crate::single_shot::SingleShotReply {
                content: "ok".to_string(),
                model: None,
                counts: darkmux_trajectory::UsageCounts { total: Some(5), ..Default::default() },
                finish_reason: None,
            })
        });

        let s = map_step(json!({
            "model": "qwen3.6-35b",
            "user_template": "check {item}",
            "collection": ["a"],
        }));
        let ctx = StepRunCtx::new(crate::test_run(), None, Some(ovr), Arc::new(crate::step_kinds::ArtifactBus::new()));
        DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx).unwrap();

        // Past one full beat interval, a still-ticking thread would have fired a second SET.
        std::thread::sleep(std::time::Duration::from_secs(
            darkmux_flow::session_presence::DEFAULT_BEAT_INTERVAL_SECS + 1,
        ));

        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_REDIS_URL", v) },
            None => unsafe { std::env::remove_var("DARKMUX_REDIS_URL") },
        }

        let expected_key = format!(
            "darkmux:session-presence:{}",
            darkmux_types::session_id::SessionId::task(crate::test_run(), "t1").wire()
        );
        let entries = log.lock().unwrap().clone();
        let set_count = recorded_sets(&entries, |k| k == expected_key).len();
        let saw_claim_edge = entries.iter().any(|e| e.contains(&format!("edge-claim:session-end:{}", darkmux_types::session_id::SessionId::task(crate::test_run(), "t1"))));
        assert_eq!(
            set_count, 1,
            "expected exactly ONE session-presence SET beat for {expected_key} (fired once \
             while the map's item loop ran) and no more after — a second one after the loop \
             finished means the heartbeat thread was never told to stop; saw {entries:?}"
        );
        assert!(
            saw_claim_edge,
            "expected `stop()`'s session-end edge claim — the first thing `stop()` does after \
             joining the beat thread — proving the release path was actually reached, not just \
             the beat's start; saw {entries:?}"
        );
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_REDIS_URL and DARKMUX_LMSTUDIO_URL
    fn dispatch_map_local_session_beat_carries_the_namespaced_identifier() {
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"model": "darkmux:qwen3-4b"}"#);
            then.status(200).header("content-type", "application/json").json_body(json!({
                "id": "mock-1",
                "object": "chat.completion",
                "created": 0,
                "model": "qwen3-4b",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
            }));
        });

        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let redis_port = spawn_acking_recording_redis_server(Arc::clone(&log));

        let lms_key = "DARKMUX_LMSTUDIO_URL";
        let prev_lms = std::env::var(lms_key).ok();
        let redis_key = "DARKMUX_REDIS_URL";
        let prev_redis = std::env::var(redis_key).ok();
        unsafe {
            std::env::set_var(lms_key, server.base_url());
            std::env::set_var(redis_key, format!("redis://127.0.0.1:{redis_port}"));
        }

        let s = map_step(json!({
            "model": "qwen3-4b",
            "user_template": "check {item}",
            "collection": ["a"],
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test());

        unsafe {
            match prev_lms {
                Some(v) => std::env::set_var(lms_key, v),
                None => std::env::remove_var(lms_key),
            }
            match prev_redis {
                Some(v) => std::env::set_var(redis_key, v),
                None => std::env::remove_var(redis_key),
            }
        }

        out.expect("the mock only answers the namespaced body, so a bare-key dispatch fails");
        mock.assert_hits(1);

        let entries = log.lock().unwrap().clone();
        let beat_entry = *recorded_sets(&entries, |k| k.starts_with("darkmux:session-presence:"))
            .first()
            .unwrap_or_else(|| panic!("expected a session-presence SET beat; saw {entries:?}"));
        assert!(
            beat_entry.contains("darkmux:qwen3-4b"),
            "the session-presence beat must name the namespaced identifier the map step \
             actually addressed, not the bare `qwen3-4b` config value: {beat_entry:?}"
        );
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_REDIS_URL
    fn dispatch_single_shot_writes_a_session_presence_beat_and_its_liveness_bookends() {
        // Two fakes: httpmock for the hosted endpoint over the real curl path, and the acking Redis peer above.
        use httpmock::prelude::*;
        let server = MockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).header("content-type", "application/json").json_body(json!({
                "id": "mock-1",
                "object": "chat.completion",
                "created": 0,
                "model": "gpt-5.1",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10 },
            }));
        });

        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let port = spawn_acking_recording_redis_server(Arc::clone(&log));
        let prev = std::env::var("DARKMUX_REDIS_URL").ok();
        unsafe {
            std::env::set_var("DARKMUX_REDIS_URL", format!("redis://127.0.0.1:{port}"));
        }

        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({
                "model": "gpt-5.1",
                "user": "hello",
                "endpoint": { "url": format!("{}/v1", server.base_url()) },
            }),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), 
            Some(tx),
            None,
            std::sync::Arc::new(crate::step_kinds::ArtifactBus::new()),
        );
        let out = DispatchSingleShotStepKind
            .run(&s, &empty_task(), &BTreeMap::new(), &ctx)
            .expect("the mock endpoint answers, so the step completes");
        drop(ctx);

        match prev {
            Some(v) => unsafe { std::env::set_var("DARKMUX_REDIS_URL", v) },
            None => unsafe { std::env::remove_var("DARKMUX_REDIS_URL") },
        }

        assert_eq!(out.output, "ok", "the reply came back over the mock HTTP server");

        let expected_key = format!(
            "darkmux:session-presence:{}",
            darkmux_types::session_id::SessionId::task(crate::test_run(), "t1").wire()
        );
        let entries = log.lock().unwrap().clone();
        assert!(
            !recorded_sets(&entries, |k| k == expected_key).is_empty(),
            "a hosted `dispatch.single_shot` must beat while it is generating — expected a \
             session-presence SET for {expected_key}; saw {entries:?}"
        );
        assert!(
            entries.iter().any(|e| e.contains(&format!("edge-claim:session-end:{}", darkmux_types::session_id::SessionId::task(crate::test_run(), "t1")))),
            "expected `stop()`'s session-end edge claim, proving the beat was released rather \
             than left to TTL out; saw {entries:?}"
        );

        let records: Vec<darkmux_flow::FlowRecord> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(r),
                _ => None,
            })
            .collect();
        let actions: Vec<darkmux_flow::FlowAction> = records.iter().map(|r| r.action.clone()).collect();
        let complete = records.iter().find(|r| r.action == darkmux_flow::FlowAction::DispatchComplete).expect("a terminal").payload_json();
        assert_eq!(complete["total_turns"].as_u64(), Some(1), "one call is one turn");
        assert!(complete["wall_ms"].is_u64(), "the call's own wall clock: {complete}");
        assert_eq!(complete["prompt_tokens"].as_u64(), Some(5));
        assert_eq!(complete["completion_tokens"].as_u64(), Some(5));
        assert_eq!(
            actions.iter().filter(|a| **a == darkmux_flow::FlowAction::DispatchStart).count(),
            1,
            "exactly one liveness start; got {actions:?}"
        );
        let start = records.iter().find(|r| r.action == darkmux_flow::FlowAction::DispatchStart).expect("a start").payload_json();
        assert_eq!(start["beats"].as_bool(), Some(true), "the start promises its published beat: {start}");
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, darkmux_flow::FlowAction::DispatchComplete | darkmux_flow::FlowAction::DispatchError))
                .count(),
            1,
            "exactly one terminal per open — the Drop guard must not double-emit alongside \
             the clean close; got {actions:?}"
        );
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_REDIS_URL and DARKMUX_LMSTUDIO_URL
    fn dispatch_single_shot_local_session_beat_carries_the_namespaced_identifier() {
        // The beat is a Redis SET, not a `FlowRecord`, so only the bytes on the wire show which model it names.
        use httpmock::prelude::*;
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .json_body_partial(r#"{"model": "darkmux:qwen3-4b"}"#);
            then.status(200).header("content-type", "application/json").json_body(json!({
                "id": "mock-1",
                "object": "chat.completion",
                "created": 0,
                "model": "qwen3-4b",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "ok" },
                    "finish_reason": "stop",
                }],
                "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
            }));
        });

        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let redis_port = spawn_acking_recording_redis_server(Arc::clone(&log));

        let lms_key = "DARKMUX_LMSTUDIO_URL";
        let prev_lms = std::env::var(lms_key).ok();
        let redis_key = "DARKMUX_REDIS_URL";
        let prev_redis = std::env::var(redis_key).ok();
        unsafe {
            std::env::set_var(lms_key, server.base_url());
            std::env::set_var(redis_key, format!("redis://127.0.0.1:{redis_port}"));
        }

        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi" }));
        let out = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test());

        unsafe {
            match prev_lms {
                Some(v) => std::env::set_var(lms_key, v),
                None => std::env::remove_var(lms_key),
            }
            match prev_redis {
                Some(v) => std::env::set_var(redis_key, v),
                None => std::env::remove_var(redis_key),
            }
        }

        out.expect("the mock only answers the namespaced body, so a bare-key dispatch fails");
        mock.assert_hits(1);

        let entries = log.lock().unwrap().clone();
        let beat_entry = *recorded_sets(&entries, |k| k.starts_with("darkmux:session-presence:"))
            .first()
            .unwrap_or_else(|| panic!("expected a session-presence SET beat; saw {entries:?}"));
        assert!(
            beat_entry.contains("darkmux:qwen3-4b"),
            "the session-presence beat must name the namespaced identifier the dispatch \
             actually addressed, not the bare `qwen3-4b` config value: {beat_entry:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_local_bookend_carries_no_endpoint() {
        clear_hosted_override();
        let s = map_step(json!({
            "model": "qwen3.6-35b",
            "user_template": "check {item}",
            "collection": [],
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        for r in &out.flow_records {
            if r.payload.is_some() {
                let p = r.payload_json();
                assert!(
                    p.get("endpoint").is_none(),
                    "a local map must never stamp an endpoint: {p}"
                );
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_hosted_item_surfaces_served_model_and_nonzero_wall_ms() {
        clear_hosted_override();
        install_hosted_delayed(15, Some("served-model-x"), Some(10));
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].served_model.as_deref(),
            Some("served-model-x"),
            "the endpoint-reported served model passes through verbatim"
        );
        assert!(
            results[0].wall_ms >= 1,
            "a real ~15ms dispatch earns a nonzero wall_ms, got {}",
            results[0].wall_ms
        );
        let item_payload = out.flow_records[0].payload_json();
        assert_eq!(item_payload["served_model"], "served-model-x");
        assert!(item_payload["wall_ms"].as_u64().unwrap() >= 1);
        let agg = out.flow_records.last().unwrap().payload_json();
        assert_eq!(
            agg["total_wall_ms"].as_u64().unwrap(),
            results[0].wall_ms,
            "the aggregate's total_wall_ms is the sum of the per-item walls"
        );
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_hosted_item_served_model_is_none_when_the_endpoint_omits_it() {
        clear_hosted_override();
        install_hosted_delayed(0, None, Some(10));
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].ok, "it dispatched");
        assert_eq!(
            results[0].served_model, None,
            "an omitting endpoint yields honest None — never a fabricated or echoed value"
        );
        assert_ne!(
            results[0].served_model.as_deref(),
            Some("gpt-5.1"),
            "the requested model is never echoed into served_model"
        );
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_local_item_served_model_is_none_by_construction() {
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, "http://127.0.0.1:1");
        }
        let s = map_step(json!({
            "model": "m",
            "user_template": "check {item}",
            "collection": ["a", "b"],
            "timeout_seconds": 1,
        }));
        let out = DispatchMapStepKind.run_map(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap().outcome;
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results.iter().all(|r| r.served_model.is_none()),
            "a local item never surfaces a served model, even one the response echoed"
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_map_retry_accumulates_wall_across_attempts() {
        clear_hosted_override();
        {
            let idx = std::cell::Cell::new(0usize);
            let script: std::rc::Rc<Vec<(&'static str, Option<u64>)>> =
                std::rc::Rc::new(vec![("", Some(50)), ("flag", Some(70))]);
            install_hosted_override(move |_req| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                let i = idx.get().min(script.len().saturating_sub(1));
                idx.set(idx.get() + 1);
                let (content, total) = script[i];
                Ok(crate::single_shot::SingleShotReply {
                    content: content.to_string(),
                    model: Some("served-r".to_string()),
                    counts: darkmux_trajectory::UsageCounts { total, ..Default::default() },
                    finish_reason: None,
                })
            });
        }
        let s = map_step(json!({
            "model": "gpt-5.1",
            "user_template": "check {item}",
            "collection": ["a"],
            "endpoint": { "url": "https://example.com" },
            "retry_on_empty": 1,
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        clear_hosted_override();
        let results: Vec<MapItemResult> = serde_json::from_str(&out.output).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].total_tokens, Some(120), "both attempts fired (tokens summed)");
        assert!(
            results[0].wall_ms >= 30,
            "wall accumulated across BOTH 20ms attempts (>= 30ms), got {}",
            results[0].wall_ms
        );
        assert_eq!(results[0].served_model.as_deref(), Some("served-r"));
    }

    // ── (#1412, #2902 step 5) dispatch.single_shot hosted-arm budgets ───

    #[test]
    #[serial_test::serial]
    fn dispatch_single_shot_hosted_arm_under_warn_calls_even_with_a_zero_dispatch_cap() {
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "gpt-5.1", "user": "hi", "endpoint": { "url": "http://127.0.0.1:1", "limits": { "tokens_per_dispatch": 0 } }, "timeout_seconds": 1 }),
        );
        let msg = format!("{:#}", DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err());
        assert!(msg.contains("dispatch.single_shot (hosted)"), "the call was attempted: {msg}");
        assert!(!msg.contains("budget"), "no budget refusal: {msg}");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_single_shot_refuses_a_wait_policy_with_no_window_before_sending() {
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({
                "model": "gpt-5.1", "user": "hi", "timeout_seconds": 1,
                "endpoint": { "url": "http://127.0.0.1:1", "limits": { "tokens_per_dispatch": 5, "policy": "wait" } },
            }),
        );
        let msg = format!(
            "{:#}",
            DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap_err()
        );
        assert!(msg.contains("`wait`") && msg.contains("window"), "{msg}");
        assert!(!msg.contains("dispatch.single_shot (hosted)"), "nothing was sent: {msg}");
    }

    #[test]
    #[serial_test::serial]
    fn dispatch_single_shot_local_arm_names_no_endpoint_and_so_meters_nothing() {
        let url_key = "DARKMUX_LMSTUDIO_URL";
        let prev_url = std::env::var(url_key).ok();
        unsafe {
            std::env::set_var(url_key, "http://127.0.0.1:1");
        }

        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "some-local-model", "user": "hi", "timeout_seconds": 1 }),
        );
        let err = DispatchSingleShotStepKind
            .run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("budget"),
            "a local step that names no endpoint has no limits to be gated by: {msg}"
        );
        assert!(
            msg.contains("dispatch.single_shot (local)"),
            "expected the local-arm error context, got: {msg}"
        );

        unsafe {
            match prev_url {
                Some(v) => std::env::set_var(url_key, v),
                None => std::env::remove_var(url_key),
            }
        }
    }

    // Pins the trait's default against the real kinds, so no later change gives one a port by accident.
    #[test]
    fn tier1_kinds_declare_no_ports_beyond_the_untyped_text_producers() {
        let kinds: Vec<Arc<dyn StepKind>> = vec![
            Arc::new(DispatchInternalStepKind),
            Arc::new(DispatchSingleShotStepKind),
            Arc::new(DispatchMapStepKind),
            Arc::new(ProceduralShellStepKind),
            Arc::new(ProceduralNoopStepKind),
        ];
        for kind in kinds {
            // (#2312) The untyped producers provide "text" and nothing else.
            let untyped = matches!(kind.id(), "dispatch.internal" | "procedural.shell");
            let provided: Vec<&str> = kind.provides().iter().map(|p| p.name).collect();
            assert_eq!(
                provided,
                if untyped { vec!["text"] } else { vec![] },
                "`{}` declares the wrong `provides` ports",
                kind.id()
            );
            assert!(
                kind.requires().is_empty(),
                "`{}` should declare no `requires` ports (Tier 1 backward-compat)",
                kind.id()
            );
        }
    }

    #[serial_test::serial]
    #[test]
    fn placement_honors_the_role_profiles_binding_exactly_like_the_dispatch() {
        let dir = tempfile::TempDir::new().unwrap();
        let reg = dir.path().join("profiles.json");
        std::fs::write(
            &reg,
            serde_json::json!({
                "default_profile": "p",
                "profiles": {
                    "p": {"models": [{"id": "m-default", "n_ctx": 4096, "role": "primary"}]},
                    "q": {"models": [{"id": "m-mapped", "n_ctx": 8192, "role": "primary"}]}
                }
            })
            .to_string(),
        )
        .unwrap();
        let cfg = reg.to_str().unwrap();
        let pick = |name: Option<&str>, mapped: Option<&str>| {
            resolve_local_placement_inner_with("coder", name, mapped.map(str::to_string), Some(cfg), "step:s")
                .map(|p| p.model_key)
                .map_err(|e| match e {
                    PlacementMiss::Unmanaged(_) => "unmanaged".to_string(),
                    PlacementMiss::ResolutionFailed(r) => r,
                })
        };
        assert_eq!(pick(None, None), Ok("m-default".into()), "unbound → default_profile");
        assert_eq!(pick(None, Some("q")), Ok("m-mapped".into()), "the role_profiles binding wins over the default");
        assert_eq!(pick(Some("p"), Some("q")), Ok("m-default".into()), "an explicit profile wins over the binding");
        let err = pick(None, Some("nope")).unwrap_err();
        assert!(err.contains("nope"), "a binding to an undefined profile is a loud error naming it, never a silent fallback: {err}");
    }

    #[serial_test::serial]
    #[test]
    fn placement_never_puts_a_step_on_the_machine_utility_model() {
        let dir = tempfile::TempDir::new().unwrap();
        let reg = dir.path().join("profiles.json");
        std::fs::write(
            &reg,
            serde_json::json!({
                "default_profile": "leftover",
                "internal": { "utility": { "id": "util-4b", "n_ctx": 120000 } },
                "profiles": {
                    "leftover": {
                        "default_model": "util-4b",
                        "models": [{"id": "util-4b", "n_ctx": 16000}, {"id": "worker-35b", "n_ctx": 65536}]
                    },
                    "utility-only": {"models": [{"id": "darkmux:util-4b", "n_ctx": 16000}]}
                }
            })
            .to_string(),
        )
        .unwrap();
        let cfg = reg.to_str().unwrap();
        let pick = |name: Option<&str>| {
            resolve_local_placement_inner_with("coder", name, None, Some(cfg), "step:s")
                .map(|p| p.model_key)
                .map_err(|e| match e {
                    PlacementMiss::Unmanaged(_) => "unmanaged".to_string(),
                    PlacementMiss::ResolutionFailed(r) => r,
                })
        };
        assert_eq!(pick(None), Ok("worker-35b".into()), "the declared default is the utility model; the work model places");
        let err = pick(Some("utility-only")).unwrap_err();
        assert!(err.contains("utility model") && err.contains("internal.utility"), "names the fix: {err}");
    }

    #[serial_test::serial]
    #[test]
    fn placement_classifies_through_the_one_resolver() {
        let dir = tempfile::TempDir::new().unwrap();
        let reg = dir.path().join("profiles.json");
        std::fs::write(
            &reg,
            serde_json::json!({
                "default_profile": "local",
                "endpoints": { "hosted": { "url": "https://h.example/v1" }, "tf": { "managed": "tensorfold", "port": 8091 },
                    "fl": { "managed": "flint", "port": 8092 } },
                "profiles": {
                    "local": {"models": [{"id": "m-local", "n_ctx": 4096}]},
                    "tf": {"models": [{"id": "TensorFold/m", "n_ctx": 4096, "endpoint": "tf"}]},
                    "fl": {"models": [{"id": "flint-int4", "n_ctx": 4096, "endpoint": "fl"}]},
                    "named": {"models": [{"id": "gpt", "endpoint": "hosted"}]},
                    "dangling": {"models": [{"id": "gpt", "endpoint": "nope"}]}
                }
            })
            .to_string(),
        )
        .unwrap();
        let cfg = reg.to_str().unwrap();
        let pick = |name: &str| {
            resolve_local_placement_inner_with("coder", Some(name), None, Some(cfg), "step:s")
                .map(|p| p.model_key)
                .map_err(|e| match e {
                    PlacementMiss::Unmanaged(_) => "unmanaged".to_string(),
                    PlacementMiss::ResolutionFailed(r) => r,
                })
        };
        assert_eq!(pick("local"), Ok("m-local".into()));
        assert_eq!(pick("named"), Err("unmanaged".into()));
        let err = pick("dangling").unwrap_err();
        assert!(err.contains("nope") && err != "unmanaged", "{err}");
        // (#3448) A Tensorfold model is not an LM Studio load: the dispatch starts its server.
        assert_eq!(pick("tf"), Err("unmanaged".into()));
        // (#3453) Nor is a Flint one.
        assert_eq!(pick("fl"), Err("unmanaged".into()));
    }

    // ─── (#2902 step 1a) usage conformance: one record per model call ──

    /// The reply's `model` differs from the request on purpose, so `reported_model` is provably the response's.
    fn usage_mock(server: &httpmock::MockServer, usage: bool) -> httpmock::Mock<'_> {
        use httpmock::prelude::*;
        let mut body = json!({
            "id": "mock-usage",
            "object": "chat.completion",
            "created": 0,
            "model": "served-by-mock",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
        });
        if usage {
            body["usage"] = json!({ "prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 12 });
        }
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).header("content-type", "application/json").json_body(body);
        })
    }

    fn as_values(recs: &[darkmux_flow::FlowRecord]) -> Vec<serde_json::Value> {
        recs.iter().map(|r| serde_json::to_value(r).unwrap()).collect()
    }

    fn with_lmstudio_url<T>(url: &str, f: impl FnOnce() -> T) -> T {
        let key = "DARKMUX_LMSTUDIO_URL";
        let prev = std::env::var(key).ok();
        unsafe { std::env::set_var(key, url) };
        let out = f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        out
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn usage_conformance_single_shot_step_local() {
        let server = httpmock::MockServer::start();
        let mock = usage_mock(&server, true);
        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi" }));
        let out = with_lmstudio_url(&server.base_url(), || {
            DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        })
        .expect("mock answers");
        mock.assert_hits(1);
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::SingleShot, "dispatch.single_shot (local)");
        let p = &rec["payload"];
        assert_eq!(p["requested_model"], "darkmux:qwen3-4b");
        assert_eq!(p["reported_model"], "served-by-mock");
        assert_eq!(p["endpoint"], format!("{}/v1", server.base_url()));
        assert_eq!(rec["model"], "darkmux:qwen3-4b", "{rec}");
        assert_eq!(p["token_source"], "provider");
        assert_eq!(p["total_tokens"], 12, "provider total wins over 7+3");
        assert_eq!(rec["session_id"], darkmux_types::session_id::SessionId::task(crate::test_run(), &s.task_id).wire());
        assert_eq!(rec["handle"], "s1");
    }

    #[test]
    fn usage_conformance_single_shot_step_hosted() {
        let server = httpmock::MockServer::start();
        let mock = usage_mock(&server, true);
        let s = step(
            "s1",
            "dispatch.single_shot",
            json!({ "model": "gpt-5.1", "user": "hi", "endpoint": { "url": format!("{}/v1", server.base_url()) } }),
        );
        let out = DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).expect("mock answers");
        mock.assert_hits(1);
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::SingleShot, "dispatch.single_shot (hosted)");
        let p = &rec["payload"];
        assert_eq!(p["requested_model"], "gpt-5.1");
        assert_eq!(p["reported_model"], "served-by-mock");
        let ep: darkmux_types::ModelEndpoint =
            serde_json::from_value(json!({ "url": format!("{}/v1", server.base_url()) })).unwrap();
        assert_eq!(
            p["endpoint"],
            crate::target::endpoint_route_label(&ep, "gpt-5.1"),
            "the same label the bookends carry"
        );
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn usage_conformance_single_shot_step_without_usage_is_absent() {
        let server = httpmock::MockServer::start();
        let _mock = usage_mock(&server, false);
        let s = step("s1", "dispatch.single_shot", json!({ "model": "qwen3-4b", "user": "hi" }));
        let out = with_lmstudio_url(&server.base_url(), || {
            DispatchSingleShotStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        })
        .expect("mock answers");
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::SingleShot, "dispatch.single_shot (no usage)");
        assert_eq!(rec["payload"]["token_source"], "absent");
        assert!(rec["payload"].get("total_tokens").is_none(), "no fabricated count: {rec}");
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn usage_conformance_map_item_local() {
        let server = httpmock::MockServer::start();
        let mock = usage_mock(&server, true);
        let s = map_step(json!({ "model": "qwen3-4b", "user_template": "check {item}", "collection": ["a"] }));
        let out = with_lmstudio_url(&server.base_url(), || {
            DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        })
        .expect("mock answers");
        mock.assert_hits(1);
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::MapItem, "dispatch.map item (local)");
        let p = &rec["payload"];
        assert_eq!(p["requested_model"], "darkmux:qwen3-4b");
        // The response's own `model`, local items included (#2902 review).
        assert_eq!(p["reported_model"], "served-by-mock");
        assert_eq!(p["endpoint"], format!("{}/v1", server.base_url()));
        assert_eq!(p["total_tokens"], 12);
        assert_eq!(p["index"], 0);
    }

    fn map_usage_via_override(
        config: serde_json::Value,
        ovr: MapDispatchOverride,
        hits: Arc<Mutex<usize>>,
    ) -> (usize, Vec<serde_json::Value>) {
        let s = map_step(config);
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = StepRunCtx::new(crate::test_run(), Some(tx), Some(ovr), Arc::new(crate::step_kinds::ArtifactBus::new()));
        let _ = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &ctx);
        drop(ctx);
        let recs: Vec<serde_json::Value> = rx
            .into_iter()
            .filter_map(|sig| match sig {
                crate::step_kinds::WaveSignal::Record(r) => Some(serde_json::to_value(r).unwrap()),
                _ => None,
            })
            .filter(|r| r["action"] == "telemetry.tokens")
            .collect();
        let n = *hits.lock().unwrap();
        (n, recs)
    }

    fn scripted_reply(content: &str, total: Option<u64>) -> crate::single_shot::SingleShotReply {
        crate::single_shot::SingleShotReply {
            content: content.to_string(),
            model: Some("served-by-script".to_string()),
            counts: darkmux_trajectory::UsageCounts { total, prompt: total.map(|t| t - 2), completion: total.map(|_| 2), ..Default::default() },
            finish_reason: None,
        }
    }

    #[test]
    fn usage_conformance_map_item_retries_emit_one_record_per_call() {
        let hits = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&hits);
        let ovr: MapDispatchOverride = Arc::new(move |_c: &OverrideDispatchCall<'_>| {
            *seen.lock().unwrap() += 1;
            Ok(scripted_reply("", Some(10))) // empty content: retry_on_empty fires
        });
        let (n, recs) = map_usage_via_override(
            json!({ "model": "qwen3-4b", "user_template": "x {item}", "collection": ["a"], "retry_on_empty": 2 }),
            ovr,
            hits,
        );
        assert_eq!(n, 3, "three attempts hit the transport");
        assert_eq!(recs.len(), 3, "one usage record per call: {recs:#?}");
        let sum: u64 = recs.iter().map(|r| r["payload"]["total_tokens"].as_u64().unwrap()).sum();
        assert_eq!(sum, 30);
        for r in &recs {
            assert_eq!(r["payload"]["call_kind"], "map_item");
            assert_eq!(r["payload"]["reported_model"], "served-by-script");
            assert_eq!(r["payload"]["index"], 0);
        }
    }

    #[test]
    fn usage_conformance_map_item_replied_then_errored_keeps_the_absent_record() {
        let hits = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&hits);
        let ovr: MapDispatchOverride = Arc::new(move |_c: &OverrideDispatchCall<'_>| {
            let mut h = seen.lock().unwrap();
            *h += 1;
            if *h == 1 {
                Ok(scripted_reply("", None))
            } else {
                anyhow::bail!("endpoint went away")
            }
        });
        let (n, recs) = map_usage_via_override(
            json!({ "model": "qwen3-4b", "user_template": "x {item}", "collection": ["a"], "retry_on_empty": 1 }),
            ovr,
            hits,
        );
        assert_eq!(n, 2);
        assert_eq!(recs.len(), 1, "{recs:#?}");
        assert_eq!(recs[0]["payload"]["token_source"], "absent");
    }

    #[test]
    fn usage_conformance_map_item_with_no_reply_emits_no_record() {
        let hits = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&hits);
        let ovr: MapDispatchOverride = Arc::new(move |_c: &OverrideDispatchCall<'_>| {
            *seen.lock().unwrap() += 1;
            anyhow::bail!("boom")
        });
        let (n, recs) = map_usage_via_override(
            json!({ "model": "qwen3-4b", "user_template": "x {item}", "collection": ["a"] }),
            ovr,
            hits,
        );
        assert_eq!(n, 1);
        assert!(recs.is_empty(), "{recs:#?}");
    }

    #[test]
    fn usage_conformance_map_item_hosted() {
        let server = httpmock::MockServer::start();
        let mock = usage_mock(&server, true);
        let ep_json = json!({ "url": format!("{}/v1", server.base_url()) });
        let s = map_step(json!({
            "model": "gpt-5.1", "user_template": "check {item}", "collection": ["a"], "endpoint": ep_json,
        }));
        let out = DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).expect("mock answers");
        mock.assert_hits(1);
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::MapItem, "dispatch.map item (hosted)");
        let p = &rec["payload"];
        assert_eq!(p["requested_model"], "gpt-5.1");
        assert_eq!(p["reported_model"], "served-by-mock");
        let ep: darkmux_types::ModelEndpoint = serde_json::from_value(ep_json).unwrap();
        assert_eq!(p["endpoint"], crate::target::endpoint_route_label(&ep, "gpt-5.1"));
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL
    fn usage_conformance_map_item_without_usage_is_absent() {
        let server = httpmock::MockServer::start();
        let _mock = usage_mock(&server, false);
        let s = map_step(json!({ "model": "qwen3-4b", "user_template": "check {item}", "collection": ["a"] }));
        let out = with_lmstudio_url(&server.base_url(), || {
            DispatchMapStepKind.run(&s, &empty_task(), &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test())
        })
        .expect("mock answers");
        let recs = as_values(&out.flow_records);
        let rec = crate::usage::assert_one_usage_record(&recs, crate::usage::CallKind::MapItem, "dispatch.map item (no usage)");
        assert_eq!(rec["payload"]["token_source"], "absent");
    }
}
