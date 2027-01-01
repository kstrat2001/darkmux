//! Dispatch a crew member (role) for one turn: the runtime-neutral pieces. Execution lives in `dispatch_internal.rs`.

use anyhow::Result;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use darkmux_types::execution_id::ExecutionId;
use darkmux_types::session_id::SessionId;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug)]
pub struct DispatchOpts {
    pub role_id: String,
    pub message: String,
    /// (#2295) The records `--finding`/`--mod` appended to `message`, recorded on `dispatch start`; a `mod` ref also
    /// decides which attachment directories are mounted.
    pub brief_refs: Vec<crate::brief_refs::BriefRef>,
    /// Required: it names the caller's run, so every record carries that run without a lookup.
    pub session: SessionId,
    /// (#2480) Bounds only the tool-less single-call paths; the container path is bounded by the inactivity budget
    /// (see `timeout_override_seconds`).
    pub timeout_seconds: u32,
    /// Skip the pre-flight checks. Use only when explicitly debugging.
    pub skip_preflight: bool,
    /// Plumbed through to `--json` on the container's CLI.
    pub json: bool,
    /// (#143) `None` allocates a fresh tempdir; an operator-named `--workdir` is never created or removed by darkmux.
    pub workdir: Option<PathBuf>,
    /// Provenance stamping only: the mission a record carries comes from `session`, never from this.
    pub phase_id: Option<String>,
    /// (#2916) A different machine submits the dispatch to its fleet listener, which runs or refuses it. Set from a
    /// `profile@machine` address by `darkmux_fleet::apply_profile_address`, never a flag.
    pub machine: Option<String>,
    /// (#246) For a remote dispatch: block on its `dispatch.complete`, or return at once. Ignored locally.
    pub wait: bool,
    /// (#368) From `profile.runtime.compaction.*`; the runtime reads no env vars for it.
    pub compaction: CompactionDispatchArgs,
    /// (#549) The `--profile` override when set, else `None` for the registry's `default_profile`.
    pub profile_name: Option<String>,
    /// (#984) The `--profiles-file` the dispatch's model and window resolution loads from, so lab and dispatch agree.
    pub config_path: Option<String>,
    /// (#1199) Force the container path for a tool-less remote role, so a bench compares the same substrate.
    pub force_container: bool,
    /// (#1199) `None` is 4096. Without it, length-axis bench tasks truncate on remote but not local.
    pub max_completion_tokens: Option<u32>,
    /// (#703) `None` is this version's runtime image (#2923). Any other Linux image gets the static runtime binary
    /// injected, so the coder can build in-sandbox; it needs `bash` and coreutils `timeout`.
    pub image: Option<String>,
    /// The caller's one read of `runtime.sandbox`, when it rendered sandbox-specific text into `message`. `None`: the
    /// dispatch reads it once itself.
    pub sandbox: Option<Result<darkmux_sandbox::Selection, String>>,
    /// Mock-model harness: replaces the container's `--base-url` with a scripted chat-completions server
    /// (`tools/darkmux-mock-model`); `None` uses `lmstudio_url` (#2904).
    pub model_base_url_override: Option<String>,
    /// (#1483) Stamped into every live per-turn/tool/token record so the graph viewer attributes them to the seat even
    /// when the session is the phase's.
    pub step_id: Option<String>,
    /// (#1698) Used verbatim as the system prompt, skipping the role loader and the specialist preamble. The RADIO
    /// answering seat needs it.
    pub system_prompt_override: Option<String>,
    /// (#2914) Lets selection pick the utility model; `true` only on the lab's providers, to benchmark a candidate.
    pub allow_utility_model: bool,
    /// (#2916) A remote-origin dispatch never mounts the shared toolchain cache: it is writable and every later local
    /// dispatch runs what it holds.
    pub remote_origin: Option<String>,
    /// (#1959) The filesystem-level layer behind the tool gate. (#3074) A resume's checkpoint gate checks this value
    /// in one place.
    pub workspace_read_only: bool,
    /// (#3461) By default `.git` is mounted read-only, so a run cannot change config and hooks the host's git honors.
    /// Recorded in `dispatch.start`; a resume may not grant it when the checkpoint's run lacked it.
    pub workdir_git_writable: bool,
    /// (#1959) Merged under `payload.context` on every record the dispatch emits, not one action, so hooks stay
    /// event-agnostic. `None` is a no-op.
    pub record_context: Option<darkmux_flow::payload::RecordContext>,
    /// (#2265) Kept out of `record_context`: a span list on every record costs the stream and audit chain for a fact
    /// only a finding needs.
    pub finding_sites: Option<serde_json::Value>,
    /// (#2928) `false` turns the live sampler and sender off; lab providers set it (contract 3).
    pub live_channel: bool,
    /// (#2114) A prior dispatch's host out dir to resume from; its checkpoint is validated before model selection,
    /// copied into a fresh out dir, and the old dir kept. Every other route refuses it (#2580, #2584, #2614).
    pub resume_from: Option<PathBuf>,
    /// (#2153) A caller-named out dir, so an interrupted dispatch still leaves a resumable path on record. Created
    /// with `create_dir` and 0o700; an existing one is refused (#2158).
    pub host_out: Option<PathBuf>,
    /// (#2193) A caller-derived fallback: an operator's `runtime.max_turns` always wins. Opposite precedence from
    /// `timeout_override_seconds` (#2480).
    pub max_turns_override: Option<u32>,
    /// (#2480) `--timeout` for the container path's inactivity budget: beats env and config for this dispatch only.
    /// Opposite precedence from `max_turns_override`.
    pub timeout_override_seconds: Option<u32>,
    /// (#3363) Set on every lab dispatch: the role and preamble come only from pinned inputs, never the home folder.
    pub lab_inputs: Option<LabInputs>,
    /// (#4056) The commit the role is read from, as the `workdir` repository's project role
    /// (`.darkmux/roles/<role_id>.*`); `None` is a role of this machine's.
    pub project_role_commit: Option<String>,
    /// (#3831) The workload's declared runtimes: pinned builds first on PATH in a host sandbox, or refused.
    pub declared_runtimes: crate::managed_toolchain::Declarations,
    /// (#3312) An eval run: where the sandbox can hold it, the run reaches its model endpoints and no other machine.
    pub model_endpoint_only: bool,
}

/// (#3363) An eval owns its roles: a fixture's role files, else darkmux's compiled-in role.
#[derive(Debug, Clone, PartialEq)]
pub enum LabInputs {
    /// Read once before the run and carried as bytes, so a write into the sandbox cannot change it.
    Eval(Box<EvalRole>),
    /// A workload with no fixture, or a legacy eval (fixture schema below 1.2) with no `roles/<id>.*`.
    Builtin,
}

pub use crate::role_inputs::{role_file_paths, EvalRole};

pub use crate::role_inputs::RoleLayout;

impl LabInputs {
    pub fn for_fixture(fixture_dir: &std::path::Path, layout: &RoleLayout, role_id: &str) -> Result<Self> {
        crate::role_inputs::read_fixture_role(fixture_dir, layout, role_id)
    }

    pub fn source(&self) -> darkmux_flow::payload::RoleInputSource {
        match self {
            LabInputs::Eval(eval) => eval.source(),
            LabInputs::Builtin => darkmux_flow::payload::RoleInputSource::Builtin,
        }
    }

    /// The role files this run took from the eval, as `(path in the fixture, SHA-256)`. Why: #3775.
    pub fn role_files(&self, eval_dir: &str) -> Vec<(String, String)> {
        match self {
            LabInputs::Eval(eval) => eval.files(eval_dir),
            LabInputs::Builtin => Vec::new(),
        }
    }
}

/// (#3363) The dispatch's own refusal, given by the lab's preflight before any model loads.
pub fn check_lab_role(inputs: &LabInputs, role_id: &str) -> Result<()> {
    crate::role_inputs::check_lab_role(inputs, role_id)
}

/// (#3363) Loaded exactly as the dispatch would, so a lab check judges the same role.
pub fn lab_role(inputs: &LabInputs, role_id: &str) -> Result<crate::types::Role> {
    crate::role_inputs::lab_role(inputs, role_id)
}

/// (#368) Maps 1:1 to runtime CLI flags, whose names must match its parser (an unknown flag exits 2). `None`
/// omits the flag; a `default()` caller gets only `context_window` patched in (#2902).
#[derive(Debug, Clone, Default)]
pub struct CompactionDispatchArgs {
    pub threshold_tokens: Option<u32>,
    /// (#2571) Overlaid from `internal.utility`; still `None` means no compactor for this dispatch.
    pub compactor_model: Option<String>,
    /// (#2808) The compactor's own load window: an excerpt sized for the primary got HTTP 400 from a smaller compactor.
    pub compactor_context_window: Option<u32>,
    pub threshold_ratio: Option<f32>,
    /// Required for the formula trigger; absent disables it even with `threshold_ratio` set.
    pub context_window: Option<u32>,
    /// (#372) `None` is Narrative; `Some(StructuredSlot)` opts into tier-2.
    pub strategy: Option<darkmux_types::CompactionStrategy>,
    /// (#377) After this many compactions the runtime exits with `EscalationTriggered`. `None` is unbounded.
    pub bail_after_compactions: Option<u32>,
    /// (#383) Appended to the compactor's system prompt; read only from the typed field.
    pub custom_instructions: Option<String>,
    /// (#3207) The compactor's URL on an unmanaged endpoint; `None` uses LM Studio at `--base-url`.
    pub compactor_chat_url: Option<String>,
    /// (#3207) Set with `compactor_chat_url` and only then.
    pub compactor_dialect: Option<darkmux_types::Dialect>,
}

/// (#590, #1282) For a role-less caller; a dispatch uses the selected model's window instead (#2902).
pub fn profile_default_window(profile: &darkmux_types::Profile) -> Option<u32> {
    profile
        .default_model_id()
        .and_then(|id| profile.models.iter().find(|m| m.id == id))
        .and_then(|m| m.n_ctx)
}

impl CompactionDispatchArgs {
    /// Leaves `context_window` unset (#2902): `dispatch()` fills it with the selected model's window.
    pub fn from_profile(profile: &darkmux_types::Profile) -> Self {
        let comp = profile.runtime.as_ref().and_then(|r| r.compaction.as_ref());
        let threshold_tokens = comp
            .and_then(|c| c.threshold_tokens)
            .and_then(|v| u32::try_from(v).ok());
        // (#2571) Always `None` here; `apply_utility_model` overlays `internal.utility`.
        let compactor_model: Option<String> = None;
        let threshold_ratio = comp.and_then(|c| c.threshold_ratio).map(|f| f as f32);
        // (#2902) Not prefilled: the window belongs to the selected model, and a set window is never overwritten.
        let context_window = None;
        let strategy = comp.and_then(|c| c.strategy);
        // (#377) The profile's value is the fallback; `apply_role_override` overlays the role's pin.
        let bail_after_compactions = comp
            .and_then(|c| c.reserve.as_ref())
            .and_then(|r| r.bail_after_compactions);
        let custom_instructions = comp.and_then(|c| c.custom_instructions.clone());
        Self {
            threshold_tokens,
            compactor_model,
            // (#2808) Depends on which model `internal.utility` bound; `apply_compactor_residency` fills it.
            compactor_context_window: None,
            threshold_ratio,
            context_window,
            strategy,
            bail_after_compactions,
            custom_instructions,
            compactor_chat_url: None,
            compactor_dialect: None,
        }
    }

    /// (#377) Role override > profile default > unbounded.
    pub fn apply_role_override(&mut self, role: &crate::types::Role) {
        if let Some(role_bail) = role.bail_after_compactions {
            self.bail_after_compactions = Some(role_bail);
        }
    }

    /// (#590) Overlays `internal.utility` unless the caller pinned one; no binding means no compactor (#2571).
    pub fn apply_utility_model(&mut self, utility_model_id: Option<&str>) {
        if self.compactor_model.is_none() {
            self.compactor_model = utility_model_id.map(str::to_string);
        }
    }

    /// (#2571) The host-side twin of the runtime's disclosure: fires when no compactor is set but either trigger
    /// (`context_window` or `threshold_tokens`) is, so a dispatch that would have compacted says it will not.
    pub fn unset_compactor_warning(&self) -> Option<String> {
        if self.compactor_model.is_some() {
            return None;
        }
        match (self.context_window, self.threshold_tokens) {
            (None, None) => None,
            (Some(window), _) => Some(format!(
                "darkmux dispatch: no compactor is bound for this dispatch (`internal.utility` \
                 is unset, and no `profile.runtime.compaction` compactor was pinned) — \
                 compaction is OFF. The primary model's context window is {window} tokens; a \
                 long-running dispatch will grow its transcript against that window with only \
                 the runtime's built-in trim between it and overflow. (#2571)"
            )),
            (None, Some(threshold)) => Some(format!(
                "darkmux dispatch: no compactor is bound for this dispatch (`internal.utility` \
                 is unset, and no `profile.runtime.compaction` compactor was pinned) — \
                 compaction is OFF. This dispatch has an absolute compaction threshold of \
                 {threshold} tokens configured (no context window is known); a long-running \
                 dispatch will grow its transcript toward that count with only the runtime's \
                 built-in trim between it and overflow. (#2571)"
            )),
        }
    }
}

#[derive(Debug)]
pub struct DispatchResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub session_id: SessionId,
    /// The id every record of this execution names. `None` only for a result routed to a peer.
    pub execution: Option<ExecutionId>,
    /// (#3861) The builds darkmux supplied to this execution's host sandbox. Empty with none, and through a mission or a peer.
    pub runtimes: crate::managed_toolchain::Supplied,
    /// The host dir mounted at `/darkmux-out`; `None` for paths with no bookkeeping (the single-shot path).
    pub out_dir: Option<PathBuf>,
    /// The live tailer's fold, the one reading of the trajectory: never re-read from `out_dir`, which the model can
    /// write to.
    pub trajectory: Option<darkmux_trajectory::TrajectoryFold>,
    /// What this execution ran with. `None` through a mission or a peer.
    pub recorded: Option<Box<crate::dispatch_record::DispatchRecord>>,
}

/// The counter keeps rapid calls unique when the micros collide.
static NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// (#88) Micros distinguish processes, the counter calls within one: a reused session pollutes another task.
pub fn fresh_nonce() -> String {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{micros}-{counter}")
}

/// (#2450) `ForceUser` through `paths::resolve`: honors `DARKMUX_HOME`, so a scoped install never sends the
/// operator's real identity to the model.
fn identity_path() -> Option<PathBuf> {
    // env(DARKMUX_IDENTITY_PATH) > config.dirs.identity > <darkmux root>/identity.md (#661). Always `Some` since #2450.
    darkmux_types::config_access::identity_path_override().or_else(|| {
        Some(
            darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser)
                .root
                .join("identity.md"),
        )
    })
}

/// (#147) Optional; meant only for stable identity primitives, never engagement or project context.
fn load_operator_identity() -> Option<String> {
    let path = identity_path()?;
    let content = fs::read_to_string(&path).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(content)
    }
}

/// (#147) Appends an `## About the operator` section when the identity file is present.
pub(crate) fn augment_prompt_with_identity(role_prompt: &str) -> String {
    match load_operator_identity() {
        Some(identity) => format!(
            "{role_prompt}\n\n---\n\n## About the operator\n\n{}\n",
            identity.trim_end()
        ),
        None => role_prompt.to_string(),
    }
}

/// Bound on stderr carried in the dispatch-error record (#1042).
pub(crate) const STDERR_EXCERPT_MAX: usize = 4000;

/// A tail, unlike [`cap_parent_output`]: a failing process's error lands at the end. `max == 0` is no cap (#1042).
pub(crate) fn tail_excerpt(content: &str, max: usize) -> String {
    let trimmed = content.trim_end();
    let n = trimmed.chars().count();
    if max == 0 || n <= max {
        return trimmed.to_string();
    }
    let tail: String = trimmed.chars().skip(n - max).collect();
    format!("[… stderr truncated, showing last {max} of {n} chars]\n{tail}")
}

/// What the runtime prints for a loop that errored.
const RUNTIME_ERROR_PREFIX: &str = "dispatch failed: ";

const FAILURE_LINE_MAX: usize = 400;

impl DispatchResult {
    /// The one line of a failed dispatch's output that says why. Why: #4033.
    pub fn failure_line(&self) -> Option<String> {
        failure_line(&self.stdout, &self.stderr)
    }
}

/// The watchdog's marker, the runtime's last error, the stop its envelope names, or else the last line.
fn failure_line(stdout: &str, stderr: &str) -> Option<String> {
    let starting = |prefix: &str| stderr.lines().rev().find(|l| l.starts_with(prefix)).map(str::to_string);
    starting(crate::dispatch_internal::INACTIVITY_TIMEOUT_MARKER)
        .or_else(|| starting(RUNTIME_ERROR_PREFIX))
        .or_else(|| stopped_by_the_runtime(stdout))
        .or_else(|| stderr.lines().rev().map(str::trim).find(|l| !l.is_empty()).map(str::to_string))
        .map(|line| cut_line(&line))
}

fn stopped_by_the_runtime(stdout: &str) -> Option<String> {
    let result = serde_json::from_str::<darkmux_trajectory::RuntimeEnvelope>(stdout.trim()).ok()?.result?;
    (result != "error").then(|| format!("stopped by the runtime: {result}"))
}

fn cut_line(line: &str) -> String {
    match line.char_indices().nth(FAILURE_LINE_MAX) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

/// Local only: routing lives in `fleet::dispatch_routed` (#463), which user-facing callers go through.
pub fn dispatch(opts: DispatchOpts) -> Result<DispatchResult> {
    crate::dispatch_internal::dispatch(opts)
}

/// (#1698) A caller-injectable `local_dispatch` primitive for `fleet::dispatch_routed_via`.
pub fn dispatch_local_single_shot(opts: DispatchOpts) -> Result<DispatchResult> {
    crate::dispatch_internal::dispatch_local_single_shot(opts)
}

/// `None` when the dispatch is not one call (container path, tool grants, forced container). See
/// `dispatch_internal::one_call_context`.
pub fn one_call_context(opts: &DispatchOpts) -> Result<Option<OneCallContext>> {
    crate::dispatch_internal::one_call_context(opts)
}

/// Whether the endpoint refused the call because its reply `cap` is too high. Why: #3994.
pub fn refused_reply_cap(err: &anyhow::Error, cap: u32) -> bool {
    crate::dispatch_internal::refused_reply_cap(err, cap)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneCallContext {
    pub model: String,
    pub n_ctx: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub system_prompt_bytes: usize,
    pub system_prompt_chars: usize,
}

/// (#1698, #316) The data-boundary question a caller composing its own payload must answer first. Fails closed.
pub fn dispatch_leaves_this_machine(
    role_id: &str,
    profile_name: Option<&str>,
    config_path: Option<&str>,
) -> bool {
    crate::dispatch_internal::dispatch_leaves_this_machine(role_id, profile_name, config_path)
}

pub use crate::dispatch_internal::LocalTarget;

/// (#2917) `None` when it targets no local instance (remote endpoint, unresolvable).
pub fn dispatch_local_target(
    role_id: &str,
    profile_name: Option<&str>,
    config_path: Option<&str>,
) -> Option<LocalTarget> {
    crate::dispatch_internal::dispatch_local_target(role_id, profile_name, config_path)
}

pub fn utility_local_target(config_path: Option<&str>) -> Option<LocalTarget> {
    crate::dispatch_internal::utility_local_target(config_path)
}

pub fn utility_target(config_path: Option<&str>) -> anyhow::Result<Option<crate::target::UtilityTarget>> {
    crate::dispatch_internal::resolve_utility_target_internal(config_path)
}

/// A pure shape so the (machine, local id) matrix is unit-testable (#255).
#[derive(Debug, PartialEq)]
pub enum RoutingDecision {
    /// `matches_was_explicit`: `--machine` named the local id, rather than local being the default.
    Local { matches_was_explicit: bool },
    /// `local_unknown`: the local machine_id could not be resolved; warn before routing.
    Remote { target: String, local_unknown: bool },
}

/// Emitted under the dispatch's own session, so the topology UI pairs it with the dispatch's later records.
pub fn emit_route_record(opts: &DispatchOpts, target_machine: Option<&str>) {
    let payload = build_route_payload(target_machine, opts.profile_name.as_deref());
    let _ = darkmux_flow::record(build_session_record(
        darkmux_flow::Level::Info,
        &opts.role_id,
        &opts.session,
        opts.phase_id.as_deref(),
        darkmux_flow::Payload::DispatchRoute(payload),
    ));
}

/// (#247, #590) `target_machine` and `decision` (`pinned` or `local`), the minimum the topology UI needs. (#2916)
/// A routed dispatch adds `profile_address`; token counts stay with the machine that runs the model.
fn build_route_payload(target_machine: Option<&str>, profile: Option<&str>) -> darkmux_flow::payload::DispatchRoutePayload {
    darkmux_flow::payload::DispatchRoutePayload {
        target_machine: target_machine.map(str::to_string),
        decision: if target_machine.is_some() {
            darkmux_flow::payload::RouteDecision::Pinned
        } else {
            darkmux_flow::payload::RouteDecision::Local
        },
        profile_address: match (target_machine, profile) {
            (Some(t), Some(p)) => Some(format!("{p}@{t}")),
            _ => None,
        },
        step_id: None,
    }
}

/// An unknown local id with a target routes remotely with `local_unknown` set, for a visible warning.
pub fn routing_decision(machine: Option<&str>, local_machine_id: Option<&str>) -> RoutingDecision {
    match (machine, local_machine_id) {
        (None, _) => RoutingDecision::Local {
            matches_was_explicit: false,
        },
        // (#2916) Machine names are ASCII case-insensitive.
        (Some(t), Some(l)) if t.eq_ignore_ascii_case(l) => RoutingDecision::Local {
            matches_was_explicit: true,
        },
        (Some(t), Some(_)) => RoutingDecision::Remote {
            target: t.to_string(),
            local_unknown: false,
        },
        (Some(t), None) => RoutingDecision::Remote {
            target: t.to_string(),
            local_unknown: true,
        },
    }
}

/// (#1127) Caps the emitted prompt so a paste cannot bloat the day files and stream; `prompt_chars` carries the
/// full length, so the viewer detects truncation.
pub(crate) const MAX_PROMPT_PAYLOAD_CHARS: usize = 16_000;

pub(crate) fn capped_prompt(s: &str) -> String {
    s.chars().take(MAX_PROMPT_PAYLOAD_CHARS).collect()
}

/// A payload that already names its step keeps it; one with no `step_id`, or a non-step session, is unchanged.
fn crew_fields(
    base: darkmux_flow::FlowRecord,
    session: &SessionId,
    source: darkmux_flow::FlowSource,
    model: Option<&str>,
    phase_id: Option<&str>,
) -> darkmux_flow::FlowRecord {
    let mut record = darkmux_flow::FlowRecord {
        phase_id: phase_id.map(String::from),
        source: Some(source),
        model: model.map(String::from),
        ..base
    };
    if let (Some(step), Some(payload)) = (session.step_id(), record.payload.as_mut()) {
        payload.attribute_step(step);
    }
    record
}

/// (#204) The one builder of an execution's own records, stamped as `FlowRecord::for_execution` does.
pub fn build_dispatch_record(
    level: darkmux_flow::Level,
    role_id: &str,
    session: &SessionId,
    execution: &ExecutionId,
    model: Option<&str>,
    phase_id: Option<&str>,
    payload: darkmux_flow::Payload,
) -> darkmux_flow::FlowRecord {
    let base = darkmux_flow::FlowRecord::for_execution_with(
        session,
        execution,
        level,
        darkmux_flow::Category::Work,
        darkmux_flow::Stage::Dispatch,
        payload,
        role_id,
    );
    crate::step_stop::naming_abort(crew_fields(base, session, darkmux_flow::FlowSource::CrewDispatch, model, phase_id))
}

/// Not execution-grain, so it carries no execution id.
pub fn build_session_record(
    level: darkmux_flow::Level,
    handle: &str,
    session: &SessionId,
    phase_id: Option<&str>,
    payload: darkmux_flow::Payload,
) -> darkmux_flow::FlowRecord {
    let base = darkmux_flow::FlowRecord::for_session_with(
        session,
        level,
        darkmux_flow::Category::Work,
        darkmux_flow::Stage::Dispatch,
        payload,
        handle,
    );
    crew_fields(base, session, darkmux_flow::FlowSource::CrewDispatch, None, phase_id)
}

/// (#557) `source` is caller-supplied so the viewer can tell telemetry sub-streams apart.
#[allow(clippy::too_many_arguments)]
pub fn build_telemetry_record(
    level: darkmux_flow::Level,
    source: darkmux_flow::FlowSource,
    role_id: &str,
    session: &SessionId,
    execution: &ExecutionId,
    model: Option<&str>,
    phase_id: Option<&str>,
    payload: darkmux_flow::Payload,
) -> darkmux_flow::FlowRecord {
    let base = darkmux_flow::FlowRecord::for_execution_with(
        session,
        execution,
        level,
        darkmux_flow::Category::Telemetry,
        darkmux_flow::Stage::Dispatch,
        payload,
        role_id,
    );
    crew_fields(base, session, source, model, phase_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_flow::payload::{
        DetectorKind, DetectorSeverity, DispatchEndPayload, DispatchStartPayload, TelemetryDetectorPayload,
        TelemetryRuntimePayload,
    };

    fn cycle_finding(detail: &str) -> TelemetryDetectorPayload {
        TelemetryDetectorPayload::new(DetectorKind::Cycle, DetectorSeverity::Warn, detail.to_string())
    }

    fn start() -> darkmux_flow::Payload {
        darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default())
    }
    use tempfile::TempDir;

    #[test]
    fn tail_excerpt_keeps_the_tail_with_marker_when_truncated() {
        let s: String = ('a'..='z').cycle().take(100).collect(); // 100 ASCII chars
        let out = tail_excerpt(&s, 10);
        assert!(
            out.starts_with("[… stderr truncated, showing last 10 of 100 chars]\n"),
            "expected truncation marker, got: {out}"
        );
        assert!(out.ends_with(&s[s.len() - 10..]), "expected the last 10 chars");
    }

    #[test]
    fn tail_excerpt_returns_full_trimmed_when_under_cap() {
        assert_eq!(tail_excerpt("boom: exit 2\n\n", 4000), "boom: exit 2");
    }

    #[test]
    fn tail_excerpt_zero_means_no_cap() {
        assert_eq!(tail_excerpt("x\n", 0), "x");
    }

    #[test]
    fn tail_excerpt_is_char_safe_on_multibyte() {
        // "héllo wörld 日本語" is 15 chars; last 3 = 日本語.
        let out = tail_excerpt("héllo wörld 日本語", 3);
        assert!(out.starts_with("[… stderr truncated, showing last 3 of 15 chars]\n"));
        assert!(out.ends_with("日本語"));
    }

    #[test]
    fn tail_excerpt_no_marker_at_exact_cap() {
        assert_eq!(tail_excerpt("abcde", 5), "abcde"); // n == max → no truncation
    }


    /// Why: #4033.
    #[test]
    fn a_failed_dispatch_names_one_line_of_what_it_printed() {
        let line = |stdout: &str, stderr: &str| failure_line(stdout, stderr);
        let marker = crate::dispatch_internal::INACTIVITY_TIMEOUT_MARKER;
        let timed_out = format!("{marker} in 600s\ndispatching to model: m\n");
        assert_eq!(line("", &timed_out), Some(format!("{marker} in 600s")));
        let errored = "dispatch failed: first\nnote\ndispatch failed: HTTP 500\n{\"body\":1}\n";
        assert_eq!(line(r#"{"result":"error"}"#, errored).as_deref(), Some("dispatch failed: HTTP 500"));
        let escalated = r#"{"result":"compaction_limit_reached"}"#;
        assert_eq!(line(escalated, "a note\n").as_deref(), Some("stopped by the runtime: compaction_limit_reached"));
        assert_eq!(line(r#"{"result":"error"}"#, "one\n  two \n\n").as_deref(), Some("two"));
        assert_eq!(line("not json", "\n"), None);
        assert_eq!(line("", &"é".repeat(5000)).unwrap().chars().count(), FAILURE_LINE_MAX + 1, "cut, with an ellipsis");
    }

    #[test]
    fn apply_utility_model_sets_compactor_when_unset() {
        let mut c = CompactionDispatchArgs::default();
        assert!(c.compactor_model.is_none());
        c.apply_utility_model(Some("darkmux:util-4b"));
        assert_eq!(c.compactor_model.as_deref(), Some("darkmux:util-4b"));
    }

    #[test]
    fn apply_utility_model_does_not_override_a_pinned_compactor() {
        let mut c = CompactionDispatchArgs {
            compactor_model: Some("operator-pinned".into()),
            ..Default::default()
        };
        c.apply_utility_model(Some("darkmux:util-4b"));
        assert_eq!(c.compactor_model.as_deref(), Some("operator-pinned"));
    }

    #[test]
    fn apply_utility_model_none_leaves_compactor_unset() {
        let mut c = CompactionDispatchArgs::default();
        c.apply_utility_model(None);
        assert!(c.compactor_model.is_none());
    }


    #[test]
    fn unset_compactor_warning_fires_when_no_compactor_and_a_window_is_set() {
        let c = CompactionDispatchArgs {
            context_window: Some(101_000),
            ..Default::default()
        };
        let msg = c
            .unset_compactor_warning()
            .expect("no compactor + a real context window must warn");
        assert!(msg.contains("101000"), "warning must name the window: {msg}");
        assert!(
            msg.to_ascii_lowercase().contains("compaction is off"),
            "warning must say plainly that compaction is off: {msg}"
        );
    }

    #[test]
    fn unset_compactor_warning_silent_when_a_compactor_is_bound() {
        let mut c = CompactionDispatchArgs {
            context_window: Some(101_000),
            ..Default::default()
        };
        c.apply_utility_model(Some("darkmux:util-4b"));
        assert_eq!(c.unset_compactor_warning(), None);
    }

    #[test]
    fn unset_compactor_warning_silent_when_no_context_window() {
        let c = CompactionDispatchArgs::default();
        assert_eq!(c.unset_compactor_warning(), None);
    }

    #[test]
    fn unset_compactor_warning_fires_when_no_compactor_and_only_a_threshold_is_set() {
        let c = CompactionDispatchArgs {
            threshold_tokens: Some(30_000),
            ..Default::default()
        };
        let msg = c
            .unset_compactor_warning()
            .expect("no compactor + an absolute threshold must warn, even with no window");
        assert!(msg.contains("30000"), "warning must name the threshold: {msg}");
        assert!(
            msg.to_ascii_lowercase().contains("compaction is off"),
            "warning must say plainly that compaction is off: {msg}"
        );
    }


    #[test]
    fn build_telemetry_record_has_telemetry_category_and_caller_source() {
        let payload = cycle_finding("`read` called 3× in the last 10 tool calls");
        let rec = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Detector,
            "coder",
            &crate::test_session("sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6"),
            None,
            darkmux_flow::Payload::TelemetryDetector(payload.clone()),
        );

        assert!(matches!(rec.category, darkmux_flow::Category::Telemetry));
        assert_eq!(rec.source, Some(darkmux_flow::FlowSource::Detector));
        assert!(matches!(rec.tier, darkmux_flow::Tier::Darkmux));
        assert!(matches!(rec.stage, darkmux_flow::Stage::Dispatch));
        assert_eq!(rec.handle, "coder");
        assert_eq!(rec.session_id, Some(crate::test_session("sess-1").wire()));
        assert_eq!(rec.model.as_deref(), Some("darkmux:qwen3.6"));
        assert_eq!(rec.payload_json(), serde_json::to_value(&payload).unwrap());
    }

    #[test]
    fn telemetry_record_serializes_with_telemetry_category_and_detector_source() {
        let rec = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Detector,
            "coder",
            &crate::test_session("sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            darkmux_flow::Payload::TelemetryDetector(cycle_finding("x")),
        );
        let v = serde_json::to_value(&rec).unwrap();
        assert_eq!(v["category"], "telemetry");
        assert_eq!(v["source"], "detector");
        assert_eq!(v["payload"]["kind"], "cycle");
    }


    #[test]
    fn build_route_payload_no_target_has_local_decision() {
        let p = serde_json::to_value(build_route_payload(None, None)).unwrap();
        assert_eq!(p["target_machine"], serde_json::Value::Null);
        assert_eq!(p["decision"], "local");
        assert!(
            p.get("role_tier").is_none(),
            "role_tier dropped with tier routing (#590)"
        );
        assert!(
            p.get("local_tier").is_none(),
            "local_tier dropped with tier routing (#590)"
        );
    }

    #[test]
    fn build_route_payload_pinned_has_target_and_pinned_decision() {
        let p = serde_json::to_value(build_route_payload(Some("laptop"), None)).unwrap();
        assert_eq!(p["target_machine"], "laptop");
        assert_eq!(p["decision"], "pinned");
    }

    #[test]
    fn build_route_payload_minimum_shape_is_target_and_decision() {
        let p = serde_json::to_value(build_route_payload(Some("studio"), None)).unwrap();
        let obj = p.as_object().expect("route payload is a JSON object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["decision", "target_machine"]);
    }

    #[test]
    fn build_route_payload_records_the_profile_address_of_a_routed_dispatch() {
        let p = serde_json::to_value(build_route_payload(Some("studio"), Some("host"))).unwrap();
        assert_eq!(p["profile_address"], "host@studio");
        let mut keys: Vec<&str> = p.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["decision", "profile_address", "target_machine"], "no token fields on the sender's record");
        assert!(build_route_payload(None, Some("host")).profile_address.is_none(), "a local dispatch has no address");
    }


    #[test]
    fn routing_decision_compares_machine_names_case_insensitively() {
        assert_eq!(
            routing_decision(Some("MacBook-Pro"), Some("macbook-pro")),
            RoutingDecision::Local { matches_was_explicit: true }
        );
    }

    #[test]
    fn routing_decision_no_machine_is_local() {
        assert_eq!(
            routing_decision(None, Some("laptop")),
            RoutingDecision::Local {
                matches_was_explicit: false
            }
        );
        assert_eq!(
            routing_decision(None, None),
            RoutingDecision::Local {
                matches_was_explicit: false
            }
        );
    }

    #[test]
    fn routing_decision_machine_matches_local_is_local_explicit() {
        assert_eq!(
            routing_decision(Some("laptop"), Some("laptop")),
            RoutingDecision::Local {
                matches_was_explicit: true
            }
        );
    }

    #[test]
    fn routing_decision_machine_differs_is_remote_known_local() {
        assert_eq!(
            routing_decision(Some("studio"), Some("laptop")),
            RoutingDecision::Remote {
                target: "studio".to_string(),
                local_unknown: false,
            }
        );
    }

    #[test]
    fn routing_decision_machine_set_but_local_unknown_warns() {
        assert_eq!(
            routing_decision(Some("studio"), None),
            RoutingDecision::Remote {
                target: "studio".to_string(),
                local_unknown: true,
            }
        );
    }

    #[test]
    #[serial_test::serial]
    fn augment_prompt_with_identity_passes_through_when_file_absent() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_IDENTITY_PATH").ok();
        unsafe {
            std::env::set_var(
                "DARKMUX_IDENTITY_PATH",
                tmp.path().join("does-not-exist.md"),
            );
        }

        let augmented = augment_prompt_with_identity("# Role\n\nyou are X");
        assert_eq!(augmented, "# Role\n\nyou are X");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_IDENTITY_PATH", v),
                None => std::env::remove_var("DARKMUX_IDENTITY_PATH"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn augment_prompt_with_identity_appends_section_when_file_present() {
        let tmp = TempDir::new().unwrap();
        let identity_path = tmp.path().join("identity.md");
        fs::write(
            &identity_path,
            "Name: Kain.\nPronouns: He/Him.\nTimezone: Asia/Kuala_Lumpur.\n",
        )
        .unwrap();
        let prev = std::env::var("DARKMUX_IDENTITY_PATH").ok();
        unsafe {
            std::env::set_var("DARKMUX_IDENTITY_PATH", &identity_path);
        }

        let augmented = augment_prompt_with_identity("# Role\n\nyou are X");
        assert!(
            augmented.starts_with("# Role\n\nyou are X"),
            "got: {augmented}"
        );
        assert!(
            augmented.contains("## About the operator"),
            "got: {augmented}"
        );
        assert!(augmented.contains("Name: Kain"), "got: {augmented}");
        assert!(augmented.contains("Asia/Kuala_Lumpur"), "got: {augmented}");
        assert!(augmented.contains("\n\n---\n\n"), "got: {augmented}");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_IDENTITY_PATH", v),
                None => std::env::remove_var("DARKMUX_IDENTITY_PATH"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn augment_prompt_with_identity_treats_empty_file_as_absent() {
        let tmp = TempDir::new().unwrap();
        let identity_path = tmp.path().join("identity.md");
        fs::write(&identity_path, "   \n  \n").unwrap();
        let prev = std::env::var("DARKMUX_IDENTITY_PATH").ok();
        unsafe {
            std::env::set_var("DARKMUX_IDENTITY_PATH", &identity_path);
        }

        let augmented = augment_prompt_with_identity("# Role\n\nyou are X");
        assert_eq!(augmented, "# Role\n\nyou are X");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_IDENTITY_PATH", v),
                None => std::env::remove_var("DARKMUX_IDENTITY_PATH"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn identity_path_honors_darkmux_home() {
        let tmp = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_id = std::env::var("DARKMUX_IDENTITY_PATH").ok();
        unsafe {
            std::env::remove_var("DARKMUX_IDENTITY_PATH");
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let got = identity_path();
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_id {
                Some(v) => std::env::set_var("DARKMUX_IDENTITY_PATH", v),
                None => std::env::remove_var("DARKMUX_IDENTITY_PATH"),
            }
        }
        assert_eq!(
            got,
            Some(tmp.path().join("identity.md")),
            "must scope under DARKMUX_HOME, not the real user home"
        );
    }

    #[test]
    fn a_step_sessions_records_name_their_step() {
        let step = SessionId::step(crate::test_run(), "s1");
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &step, &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            start(),
        );
        assert_eq!(rec.payload_json()["step_id"], "s1");
        let usage = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Tokens,
            "coder",
            &step, &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            darkmux_flow::Payload::TelemetryTokens(darkmux_flow::payload::UsagePayload {
                step_id: Some("named".to_string()),
                ..Default::default()
            }),
        );
        assert_eq!(usage.payload_json()["step_id"], "named", "an explicit step is kept");
        let task = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &SessionId::task(crate::test_run(), "t1"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            start(),
        );
        assert!(task.payload_json().get("step_id").is_none(), "a task session names no step");
    }


    #[test]
    fn fresh_nonce_is_micros_and_counter() {
        let nonce = fresh_nonce();
        let parts: Vec<&str> = nonce.split('-').collect();
        assert_eq!(parts.len(), 2, "expected <micros>-<counter>, got {nonce:?}");
        let micros: u128 = parts[0].parse().expect("micros should parse as u128");
        let _counter: u64 = parts[1].parse().expect("counter should parse as u64");
        assert!(micros > 1_577_836_800_000_000, "after 2020-01-01 (micros), got {micros}");
    }

    #[test]
    fn fresh_nonce_never_repeats_under_rapid_calls() {
        // Micros alone collide in a tight loop; the counter keeps 50 back-to-back calls distinct (#88).
        let nonces: std::collections::HashSet<String> = (0..50).map(|_| fresh_nonce()).collect();
        assert_eq!(nonces.len(), 50, "50 rapid calls must produce 50 distinct nonces");
    }


    #[test]
    fn dispatch_record_carries_role_id_session_and_local_tier() {
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::test_session("crew-dispatch-coder-12345-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6-35b-a3b"),
            None,
            start(),
        );
        assert_eq!(rec.action, darkmux_flow::FlowAction::DispatchStart);
        assert_eq!(rec.handle, "coder");
        assert_eq!(
            rec.session_id,
            Some(crate::test_session("crew-dispatch-coder-12345-1").wire())
        );
        assert_eq!(rec.source, Some(darkmux_flow::FlowSource::CrewDispatch));
        assert_eq!(rec.model.as_deref(), Some("darkmux:qwen3.6-35b-a3b"));
        assert!(matches!(rec.tier, darkmux_flow::Tier::Darkmux));
        assert!(matches!(rec.stage, darkmux_flow::Stage::Dispatch));
        assert!(matches!(rec.category, darkmux_flow::Category::Work));
        assert!(rec.phase_id.is_none());
        assert!(!rec.ts.is_empty());
        assert!(rec.ts.ends_with('Z'), "ts should be UTC: {}", rec.ts);
    }

    #[test]
    fn the_execution_builders_stamp_the_execution_and_the_session_builder_stamps_none() {
        let session = crate::test_session("s-exec");
        let execution = ExecutionId::mint();
        let dispatch = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &session,
            &execution,
            None,
            None,
            start(),
        );
        let telemetry = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Tokens,
            "coder",
            &session,
            &execution,
            None,
            None,
            darkmux_flow::Payload::TelemetryTokens(Default::default()),
        );
        assert_eq!(dispatch.execution_id.as_ref(), Some(&execution));
        assert_eq!(telemetry.execution_id.as_ref(), Some(&execution));
        let route = build_session_record(
            darkmux_flow::Level::Info,
            "coder",
            &session,
            None,
            darkmux_flow::Payload::DispatchRoute(build_route_payload(None, None)),
        );
        assert!(route.execution_id.is_none(), "a route decision is not a record of an execution");
    }

    #[test]
    fn dispatch_record_omits_model_when_none() {
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::test_session("session-no-model"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            start(),
        );
        assert!(rec.model.is_none());
        let json = serde_json::to_string(&rec).unwrap();
        assert!(
            !json.contains("\"model\""),
            "absent field should serialize away: {json}"
        );
    }

    #[test]
    fn dispatch_record_with_payload_stamps_mission_and_phase() {
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::mission_test_session("pre-1.0-compat-sweep", "crew-dispatch-coder-99-internal"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6"),
            Some("s694-profiles-schema"),
            start(),
        );
        assert_eq!(rec.mission_id.as_deref(), Some("pre-1.0-compat-sweep"));
        assert_eq!(rec.phase_id.as_deref(), Some("s694-profiles-schema"));
    }

    #[test]
    fn dispatch_record_with_payload_omits_mission_when_not_phase_bound() {
        let rec = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::test_session("crew-dispatch-coder-99-internal"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6"),
            None,
            start(),
        );
        assert!(rec.mission_id.is_none());
        assert!(rec.phase_id.is_none());
        let json = serde_json::to_string(&rec).unwrap();
        assert!(
            !json.contains("mission_id") && !json.contains("phase_id"),
            "absent mission/phase should serialize away: {json}"
        );
    }

    #[test]
    fn telemetry_record_with_payload_stamps_mission_and_phase() {
        let rec = build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Runtime,
            "coder",
            &crate::mission_test_session("pre-1.0-compat-sweep", "sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:qwen3.6"),
            Some("s694-profiles-schema"),
            darkmux_flow::Payload::TelemetryRuntime(TelemetryRuntimePayload { turns: 9, step_id: None, context: None }),
        );
        assert_eq!(rec.mission_id.as_deref(), Some("pre-1.0-compat-sweep"));
        assert_eq!(rec.phase_id.as_deref(), Some("s694-profiles-schema"));
    }

    #[test]
    fn dispatch_record_error_level_serializes_distinctly() {
        let ok = build_dispatch_record(
            darkmux_flow::Level::Info,
            "coder",
            &crate::test_session("session-abc"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:foo"),
            None,
            darkmux_flow::Payload::DispatchComplete(DispatchEndPayload::new(0)),
        );
        let err = build_dispatch_record(
            darkmux_flow::Level::Error,
            "coder",
            &crate::test_session("session-abc"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("darkmux:foo"),
            None,
            darkmux_flow::Payload::DispatchError(DispatchEndPayload::new(0)),
        );
        assert!(matches!(ok.level, darkmux_flow::Level::Info));
        assert!(matches!(err.level, darkmux_flow::Level::Error));
        // Same session_id so the viewer pairs them, which `computeDispatchDurations()` relies on for failures too.
        assert_eq!(ok.session_id, err.session_id);
    }
}

#[cfg(test)]
mod action_vocabulary_conformance {
    //! (#1852) The dispatch bookends this crate emits carry the one wire spelling, read back through the shared reader.
    use super::*;

    #[test]
    fn a_dispatch_bookend_serializes_dotted_and_reads_back_as_itself() {
        use darkmux_flow::payload::{DispatchEndPayload, DispatchStartPayload};
        for (payload, wire) in [
            (darkmux_flow::Payload::DispatchStart(DispatchStartPayload::default()), "dispatch.start"),
            (darkmux_flow::Payload::DispatchComplete(DispatchEndPayload::new(0)), "dispatch.complete"),
            (darkmux_flow::Payload::DispatchError(DispatchEndPayload::new(0)), "dispatch.error"),
        ] {
            let action = payload.action();
            let rec = build_dispatch_record(
                darkmux_flow::Level::Info, "coder", &crate::test_session("sess-1"), &darkmux_types::execution_id::ExecutionId::mint(), Some("m"), None, payload,
            );
            let line = serde_json::to_string(&rec).unwrap();
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["action"], wire);
            assert_eq!(darkmux_flow::reader::parse_record(&line).unwrap().action, action);
        }
    }
}
