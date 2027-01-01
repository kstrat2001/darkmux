//! Single-prompt workloads, checked by keywords and `verify.expect`. Why: #3350.

use darkmux_types::Profile;
use crate::lab::dispatch_end::{DispatchEnd, Dispatched};
use crate::lab::manifest::{ManifestVerify, ManifestVerifyReport, RunManifest};
use crate::providers::expect;
use crate::workloads::types::{
    InspectionReport, LoadedWorkload, ReplyRoom, RunResult, VerifyOutcome, VerifyReport, WorkloadProvider,
};
use anyhow::{anyhow, Context, Result};
use darkmux_types::session_id::{RunId, SessionId};
#[cfg(test)]
use std::env;
use std::fs;
use std::path::Path;

pub(crate) struct PromptProvider;

impl WorkloadProvider for PromptProvider {
    fn id(&self) -> &'static str {
        "prompt"
    }
    fn dispatch_role(&self, loaded: &LoadedWorkload) -> Option<String> {
        Some(pick_role(loaded))
    }

    fn setup(&self, _loaded: &LoadedWorkload, run_dir: &Path, _sandbox_dir: &Path) -> Result<()> {
        if !run_dir.exists() {
            fs::create_dir_all(run_dir)
                .with_context(|| format!("creating {}", run_dir.display()))?;
        }
        Ok(())
    }

    fn run(
        &self,
        loaded: &LoadedWorkload,
        run_dir: &Path,
        sandbox_dir: &Path,
        profile: &Profile,
        profile_name: &str,
        config_path: Option<&str>,
        // Unused: the loop lab targets coding-task workloads. Why: #986.
        _loop_override: Option<&crate::lab::loop_report::LoopCompactionOverride>,
        run: &RunId,
        on_session_id: &mut dyn FnMut(&SessionId),
    ) -> Result<RunResult> {
        let prompt = resolve_prompt_from(loaded, prompt_base(loaded, sandbox_dir))?;
        let role = pick_role(loaded);
        let session_id = SessionId::adhoc(run.clone(), &role, &loaded.manifest.workload.id);
        // Reported before the dispatch: this is the run's one mint. Why: #2511.
        on_session_id(&session_id);

        let started = std::time::Instant::now();
        // The run's one read of `runtime.sandbox`; a batch has one placement. Why: #3825, #3832.
        let sandbox = crate::providers::preflight_selection(loaded).unwrap_or_else(darkmux_sandbox::selection);
        let mut opts = run_dispatch_opts(loaded, &role, &prompt, &session_id, config_path, profile_name, &sandbox)?;
        // Armed before the dispatch, so one that returns `Err` still leaves its trajectory. Why: #3351.
        let guard = PromptDispatchGuard::arm(&role, &loaded.manifest.workload.id, run_dir, &mut opts);
        let route = one_call_route(&opts, &loaded.manifest.workload.id, loaded.manifest.workload.reply_room, &prompt)?;
        opts.max_completion_tokens = route.reply_cap;
        let (dispatched, out_dir) = dispatch_via_internal(opts)
            .map_err(|e| with_output_limit_fix(e, &route, profile, profile_name, config_path))?;
        // Disarmed before the one-call trajectory is written, or the guard would mark it interrupted. Why: #3351.
        let refused = guard.keep(out_dir.as_deref(), run_dir);
        // The one-call path mounts no out dir. Why: #3350.
        let one_call = out_dir.is_none();
        if one_call {
            write_one_call_trajectory(&dispatched.stdout, route.system_chars, prompt.chars().count(), run_dir, now_ms());
        }
        let rec = recorded(loaded, one_call, sandbox.map(|s| s.kind), &dispatched, &route);
        let inputs = FinishInputs {
            loaded,
            run_dir,
            profile,
            profile_name,
            session_id: &session_id,
            duration_ms: started.elapsed().as_millis(),
            reply_cap: rec.reply_cap,
            n_ctx: rec.n_ctx,
            prompt_tokens_counted: rec.prompt_tokens_counted,
            refused: &refused,
            isolation: Some(rec.isolation),
        };
        finish_recorded(&inputs, &dispatched, rec.image_note.as_deref(), rec.effort)
    }

    fn inspect(&self, loaded: &LoadedWorkload, run_dir: &Path) -> Result<InspectionReport> {
        let meta = RunManifest::read_or_default(run_dir)?;
        let reply_path = run_dir.join("qa-reply.json");
        let reply = if reply_path.exists() {
            extract_reply_text(&fs::read_to_string(&reply_path)?)
        } else {
            String::new()
        };
        let verify_outcome = run_verify_with(loaded, &reply, hit_length_limit(run_dir));
        let run_id = meta
            .run_id
            .clone()
            .or_else(|| {
                run_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "(unknown)".to_string());
        Ok(InspectionReport {
            run_id,
            workload_id: loaded.manifest.workload.id.clone(),
            walltime_ms: meta.duration_ms.unwrap_or(0) as u128,
            turns: 1,
            compactions: 0,
            // A single turn has nothing to rest between. Why: #2094.
            rest_ms: 0,
            mode: None,
            // `None` is nothing checked, never a pass. Why: #2494.
            verify: verify_outcome.as_ref().map(|v| crate::workloads::types::VerifyReport {
                passed: v.passed,
                details: v.details.clone(),
            }),
            notes: [format!("provider={}", self.id()), verify_note(verify_outcome.as_ref())]
                .into_iter()
                .chain(DispatchEnd::inspect_note(&meta))
                .collect(),
        })
    }
}

pub(crate) struct FinishInputs<'a> {
    pub loaded: &'a LoadedWorkload,
    pub run_dir: &'a Path,
    pub profile: &'a Profile,
    pub profile_name: &'a str,
    pub session_id: &'a SessionId,
    pub duration_ms: u128,
    /// What the dispatch sent; `None` unless `replyRoom` was asked for on the one-call path. Why: #3350.
    pub reply_cap: Option<u32>,
    pub n_ctx: Option<u32>,
    pub prompt_tokens_counted: Option<u32>,
    pub refused: &'a [crate::providers::coding_task::RefusedArtifact],
    pub isolation: Option<crate::lab::manifest::RunIsolation>,
}

/// How the dispatch ended is derived here, never passed in, so an escalation reaches the manifest and the result.
/// Why: #3953.
pub(crate) fn finish_run(f: &FinishInputs<'_>, d: &Dispatched) -> Result<RunResult> {
    let end = d.end();
    fs::write(f.run_dir.join("qa-reply.json"), &d.stdout)?;
    if !d.stderr.is_empty() {
        fs::write(f.run_dir.join("qa-reply.err"), &d.stderr)?;
    }
    let reply = extract_reply_text(&d.stdout);
    let hit_length = hit_length_limit(f.run_dir);
    let verify = run_verify_with(f.loaded, &reply, hit_length);
    let recorded_verify =
        verify.as_ref().map(|v| VerifyReport { passed: v.passed, details: v.details.clone() });
    let fields = expect_report_with(f.loaded, &reply, hit_length);
    write_manifest(
        f.run_dir,
        &ManifestInputs {
            workload_id: &f.loaded.manifest.workload.id,
            profile_name: f.profile_name,
            profile_description: f.profile.description.as_deref().unwrap_or_default(),
            duration_ms: f.duration_ms,
            session_id: f.session_id,
            verify: recorded_verify.as_ref(),
            end: &end,
            refused: f.refused,
        },
    )?;
    record_structured_output(f.run_dir, fields.as_ref(), f.reply_cap)?;
    record_window(f.run_dir, f.n_ctx, f.prompt_tokens_counted)?;
    record_isolation(f.run_dir, f.isolation.as_ref())?;
    d.record_ran_with(f.run_dir)?;
    Ok(RunResult {
        escalation: end.escalation().map(str::to_string),
        ok: end.ok(),
        duration_ms: f.duration_ms,
        verify,
        error: d.error(),
        placement: None,
        sandbox_changed: None,
    })
}

pub struct ManifestInputs<'a> {
    pub workload_id: &'a str,
    pub profile_name: &'a str,
    pub profile_description: &'a str,
    pub duration_ms: u128,
    pub session_id: &'a SessionId,
    pub verify: Option<&'a VerifyReport>,
    pub end: &'a DispatchEnd,
    pub refused: &'a [crate::providers::coding_task::RefusedArtifact],
}

pub fn write_manifest(run_dir: &Path, m: &ManifestInputs<'_>) -> Result<()> {
    let run_id = run_dir.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    let mut manifest = RunManifest {
        // v5 added `verify` (`null` is not checked); v6 may carry `escalation`. Why: #2494.
        schema_version: Some(6),
        manifest_schema_version: Some(darkmux_types::data_version::RUN_MANIFEST_SCHEMA_VERSION.to_string()),
        run_id: Some(run_id),
        workload: Some(m.workload_id.to_string()),
        provider: Some(PromptProvider.id().to_string()),
        profile: Some(m.profile_name.to_string()),
        profile_description: Some(m.profile_description.to_string()),
        duration_ms: Some(u64::try_from(m.duration_ms).unwrap_or(u64::MAX)),
        ok: Some(m.end.ok()),
        session_id: Some(m.session_id.to_string()),
        verify: Some(m.verify.map(|v| ManifestVerify::Report(Box::new(ManifestVerifyReport {
            passed: v.passed,
            details: v.details.clone(),
            work_gate: None,
            grade: None,
            extras: Default::default(),
        })))),
        ..RunManifest::default()
    };
    m.end.record_in(&mut manifest);
    manifest.refused_artifacts = crate::providers::coding_task::refused_records(m.refused);
    manifest.write(run_dir)?;
    // Announced only once the field is on disk. Why: #3351.
    crate::providers::coding_task::announce_recorded(m.refused);
    Ok(())
}

/// The same field names for every structured-output workload. Why: #3350.
fn record_structured_output(run_dir: &Path, fields: Option<&expect::FieldsReport>, reply_cap: Option<u32>) -> Result<()> {
    if fields.is_none() && reply_cap.is_none() {
        return Ok(());
    }
    let mut manifest = RunManifest::read(run_dir)?;
    if let (Some(f), Some(Some(ManifestVerify::Report(v)))) = (fields, manifest.verify.as_mut()) {
        v.extras.insert("fields_correct".into(), f.correct.into());
        v.extras.insert("fields_expected".into(), f.expected.into());
        v.extras.insert("fields_missed".into(), f.missed.clone().into());
    }
    if let Some(cap) = reply_cap {
        manifest.extras.insert("max_completion_tokens".into(), cap.into());
    }
    manifest.write(run_dir)?;
    Ok(())
}

/// Both stay absent unless the run was one call. Why: #3367.
fn record_window(run_dir: &Path, n_ctx: Option<u32>, prompt_tokens_counted: Option<u32>) -> Result<()> {
    if n_ctx.is_none() && prompt_tokens_counted.is_none() {
        return Ok(());
    }
    let mut manifest = RunManifest::read(run_dir)?;
    manifest.n_ctx = n_ctx.filter(|n| *n > 0);
    manifest.prompt_tokens_counted = prompt_tokens_counted;
    manifest.write(run_dir)
}

fn record_isolation(run_dir: &Path, isolation: Option<&crate::lab::manifest::RunIsolation>) -> Result<()> {
    let Some(isolation) = isolation else { return Ok(()) };
    let mut manifest = RunManifest::read(run_dir)?;
    manifest.isolation = Some(isolation.clone());
    manifest.write(run_dir)
}

/// A one-call dispatch runs in no sandbox, so in no image. Why: #3832.
fn ran_in_an_image(one_call: bool, kind: &std::result::Result<darkmux_sandbox::BackendKind, String>) -> bool {
    !one_call && kind.as_ref().is_ok_and(|k| *k == darkmux_sandbox::BackendKind::Docker)
}

/// A one-call dispatch runs in no sandbox, so its pinned image is recorded as not used. Why: #3825.
fn prompt_isolation(
    declared: Option<&str>,
    one_call: bool,
    sandbox: std::result::Result<darkmux_sandbox::BackendKind, String>,
) -> crate::lab::manifest::RunIsolation {
    if one_call {
        return crate::lab::manifest::RunIsolation { image_not_used: declared.map(str::to_string), ..Default::default() };
    }
    crate::providers::coding_task::dispatch_isolation(declared, sandbox)
}

/// Silent for a one-call dispatch: it ran in no sandbox, so the note would be false. Why: #3825.
fn image_note(isolation: &crate::lab::manifest::RunIsolation, one_call: bool, sandbox: Option<darkmux_sandbox::BackendKind>) -> Option<String> {
    if one_call {
        return None;
    }
    let (image, kind) = isolation.image_not_used.as_deref().zip(sandbox)?;
    Some(darkmux_crew::contained_command::image_not_used_note(image, kind))
}

struct Recorded {
    isolation: crate::lab::manifest::RunIsolation,
    image_note: Option<String>,
    /// Only the one-call path can send a `reasoning_effort`, and only what it sent is recorded. Why: #3397.
    effort: Option<String>,
    /// Only the one-call path sends a cap; the container's runtime continues a reply in chunks. Why: #3350.
    reply_cap: Option<u32>,
    n_ctx: Option<u32>,
    prompt_tokens_counted: Option<u32>,
}

fn recorded(
    loaded: &LoadedWorkload,
    one_call: bool,
    kind: std::result::Result<darkmux_sandbox::BackendKind, String>,
    d: &Dispatched,
    route: &OneCallFacts,
) -> Recorded {
    let sandbox = kind.as_ref().ok().copied();
    let on_host = !one_call && kind.as_ref().is_ok_and(|k| k.on_host());
    let isolation = crate::lab::manifest::RunIsolation {
        runtimes: crate::lab::runtimes::supplied(&loaded.manifest.workload.runtimes, on_host),
        image_runtimes: crate::lab::runtimes::measured(loaded, ran_in_an_image(one_call, &kind)),
        default_runtimes: crate::lab::runtimes::undeclared_by_model(&loaded.manifest.workload.runtimes, &d.runtimes),
        network: crate::providers::coding_task::network_reached(loaded, sandbox.filter(|_| !one_call)),
        ..prompt_isolation(loaded.manifest.workload.image.as_deref(), one_call, kind)
    };
    Recorded {
        image_note: image_note(&isolation, one_call, sandbox),
        isolation,
        effort: effort_of(&d.stdout).filter(|_| one_call),
        reply_cap: route.reply_cap.filter(|_| one_call),
        n_ctx: route.n_ctx.filter(|_| one_call),
        prompt_tokens_counted: route.prompt_tokens_counted.filter(|_| one_call),
    }
}

fn finish_recorded(f: &FinishInputs<'_>, d: &Dispatched, image_note: Option<&str>, effort: Option<String>) -> Result<RunResult> {
    if let Some(note) = image_note {
        eprintln!("{note}");
    }
    let result = finish_run(f, d)?;
    record_effort(f.run_dir, effort)?;
    Ok(result)
}

/// Only a cap `replyRoom` chose follows the profile's `max_output_tokens`, so only then is it the fix.
/// The endpoint's own words come first. Why: #3994.
fn with_output_limit_fix(
    e: anyhow::Error,
    route: &OneCallFacts,
    profile: &Profile,
    profile_name: &str,
    config_path: Option<&str>,
) -> anyhow::Error {
    let Some(cap) = route.reply_cap.filter(|cap| darkmux_crew::dispatch::refused_reply_cap(&e, *cap)) else {
        return e;
    };
    let Some(index) = profile.models.iter().position(|m| Some(&m.id) == route.model.as_ref()) else {
        return e;
    };
    let file = darkmux_profiles::profiles::registry_path(config_path)
        .map_or_else(|| "profiles.json".to_string(), |p| p.display().to_string());
    anyhow!(
        "{e:#}. This run asked for a reply of up to {cap} tokens (replyRoom \"context\"). If that is above the \
         model's own output limit, set `profiles.{profile_name}.models[{index}].max_output_tokens` in {file} to \
         that limit (`\"max_output_tokens\": <limit>`) and run again"
    )
}

struct OneCallFacts {
    model: Option<String>,
    reply_cap: Option<u32>,
    system_chars: usize,
    n_ctx: Option<u32>,
    prompt_tokens_counted: Option<u32>,
}

/// A route that cannot be read is an error only for a workload that asks for `replyRoom`. Why: #3350.
fn one_call_route(
    opts: &darkmux_crew::dispatch::DispatchOpts,
    workload_id: &str,
    reply_room: Option<ReplyRoom>,
    prompt: &str,
) -> Result<OneCallFacts> {
    let asked = reply_room == Some(ReplyRoom::Context);
    let ctx = if asked {
        darkmux_crew::dispatch::one_call_context(opts)?
    } else {
        darkmux_crew::dispatch::one_call_context(opts).ok().flatten()
    };
    let reply_cap = if asked { reply_room_for(ctx.clone(), prompt, workload_id)? } else { None };
    let prompt_tokens_counted = ctx.as_ref().map(|c| counted_prompt_tokens(c.system_prompt_bytes + prompt.len()));
    Ok(OneCallFacts {
        model: ctx.as_ref().map(|c| c.model.clone()),
        reply_cap,
        system_chars: ctx.as_ref().map_or(0, |c| c.system_prompt_chars),
        n_ctx: ctx.and_then(|c| c.n_ctx),
        prompt_tokens_counted,
    })
}

/// A fixture-bound workload reads its own clone, so the input is what the recorded commit holds. Why: #3350.
fn prompt_base<'a>(loaded: &'a LoadedWorkload, sandbox_dir: &'a Path) -> &'a Path {
    match loaded.manifest.workload.requires_fixture {
        Some(_) => sandbox_dir,
        None => &loaded.base_dir,
    }
}

/// Chat-template tokens around the prompt, which the byte count cannot see. Why: #3350.
const REPLY_ROOM_OVERHEAD_TOKENS: u32 = 512;
const REPLY_ROOM_MIN_TOKENS: u32 = 256;

/// `None` when the dispatch is not one call: the container path sends no cap to lift. Why: #3350.
fn reply_room_for(ctx: Option<darkmux_crew::dispatch::OneCallContext>, prompt: &str, workload_id: &str) -> Result<Option<u32>> {
    let Some(ctx) = ctx else { return Ok(None) };
    let n_ctx = ctx.n_ctx.ok_or_else(|| {
        anyhow!(
            "workload \"{workload_id}\" asks for replyRoom \"context\", but its model `{}` declares no n_ctx in the profile",
            ctx.model
        )
    })?;
    let room = reply_room_from(n_ctx, ctx.system_prompt_bytes + prompt.len(), workload_id)?;
    match ctx.max_output_tokens {
        Some(max) if max < REPLY_ROOM_MIN_TOKENS => Err(anyhow!(
            "workload \"{workload_id}\": model `{}` declares max_output_tokens {max}, below the {REPLY_ROOM_MIN_TOKENS} a reply needs",
            ctx.model
        )),
        Some(max) => Ok(Some(room.min(max))),
        None => Ok(Some(room)),
    }
}

fn counted_prompt_tokens(prompt_bytes: usize) -> u32 {
    u32::try_from(prompt_bytes.div_ceil(2)).unwrap_or(u32::MAX).saturating_add(REPLY_ROOM_OVERHEAD_TOKENS)
}

/// An estimate, not a bound: dense CJK or emoji can exceed one token per two bytes and leave less room than
/// the cap asks for. One token per byte refuses prompts the window holds. Why: #3953.
fn reply_room_from(n_ctx: u32, prompt_bytes: usize, workload_id: &str) -> Result<u32> {
    let prompt_tokens = counted_prompt_tokens(prompt_bytes);
    let room = n_ctx.saturating_sub(prompt_tokens);
    if room < REPLY_ROOM_MIN_TOKENS {
        return Err(anyhow!(
            "workload \"{workload_id}\": the prompt (~{prompt_tokens} tokens counted) leaves {room} of the model's {n_ctx}-token window for the reply; raise the profile's n_ctx"
        ));
    }
    Ok(room)
}

fn dispatch_via_internal(
    opts: darkmux_crew::dispatch::DispatchOpts,
) -> Result<(Dispatched, Option<std::path::PathBuf>)> {
    let result = darkmux_crew::dispatch::dispatch(opts).context("internal-runtime dispatch via lab harness")?;
    Ok(Dispatched::of(result))
}

/// The dispatch's out dir is a temp dir; the run's numbers are read from this copy. Why: #364.
fn preserve_trajectory(out_dir: Option<&Path>, run_dir: &Path) -> Vec<crate::providers::coding_task::RefusedArtifact> {
    let Some(out) = out_dir else { return Vec::new() };
    crate::providers::coding_task::preserve_runtime_artifacts(out, run_dir, &["trajectory.jsonl", "findings.jsonl"]).refused
}

/// Drop is the only copy a dispatch that returns `Err` gets; [`Self::keep`] is the success path and disarms it.
/// Why: #3351.
struct PromptDispatchGuard {
    preserve: crate::providers::coding_task::TrajectoryPreserver,
    run_dir: std::path::PathBuf,
    workload_id: String,
}

impl PromptDispatchGuard {
    fn arm(role: &str, workload_id: &str, run_dir: &Path, opts: &mut darkmux_crew::dispatch::DispatchOpts) -> Self {
        let out_dir = crate::providers::coding_task::named_out_dir(role);
        let preserve = crate::providers::coding_task::TrajectoryPreserver::new(out_dir.clone(), run_dir.to_path_buf());
        opts.host_out = Some(out_dir);
        Self { preserve, run_dir: run_dir.to_path_buf(), workload_id: workload_id.to_string() }
    }

    fn keep(mut self, dispatch_out: Option<&Path>, run_dir: &Path) -> Vec<crate::providers::coding_task::RefusedArtifact> {
        let refused = preserve_trajectory(dispatch_out, run_dir);
        self.preserve.disarm();
        refused
    }
}

impl Drop for PromptDispatchGuard {
    fn drop(&mut self) {
        let preserved = self.preserve.salvage();
        if let Err(e) = write_refusal_manifest(&self.run_dir, &self.workload_id, &preserved.refused) {
            eprintln!("darkmux: warn: could not record a refused runtime file on the run manifest: {e}");
        }
    }
}

/// The only manifest writer on the error path, where `finish_run` never runs. Why: #3351.
fn write_refusal_manifest(run_dir: &Path, workload_id: &str, refused: &[crate::providers::coding_task::RefusedArtifact]) -> Result<()> {
    if refused.is_empty() {
        return Ok(());
    }
    let mut manifest = RunManifest::read_or_default(run_dir)?;
    manifest.refused_artifacts = crate::providers::coding_task::refused_records(refused);
    fill_refusal_defaults(&mut manifest, run_dir, workload_id);
    manifest.write(run_dir)?;
    crate::providers::coding_task::announce_recorded(refused);
    Ok(())
}

fn fill_refusal_defaults(manifest: &mut RunManifest, run_dir: &Path, workload_id: &str) {
    if manifest.schema_version.is_none() {
        manifest.schema_version = Some(6);
    }
    if manifest.manifest_schema_version.is_none() {
        manifest.manifest_schema_version = Some(darkmux_types::data_version::RUN_MANIFEST_SCHEMA_VERSION.to_string());
    }
    // `lab inspect` cannot read a manifest with no workload. Why: #3356.
    if manifest.workload.is_none() {
        manifest.workload = Some(workload_id.to_string());
    }
    if manifest.provider.is_none() {
        manifest.provider = Some(PromptProvider.id().to_string());
    }
    if manifest.run_id.is_none() {
        manifest.run_id = run_dir.file_name().and_then(|n| n.to_str()).map(str::to_string);
    }
    if manifest.ok.is_none() {
        manifest.ok = Some(false);
    }
}

/// A one-call run has no runtime to write its trajectory. The finish reason is the envelope's, never guessed;
/// a reply that is not that envelope writes nothing. Why: #3350.
fn write_one_call_trajectory(stdout: &str, system_chars: usize, prompt_chars: usize, run_dir: &Path, end_ms: u64) {
    use darkmux_trajectory::event::{
        DispatchComplete, DispatchStart, Header, ModelCompleted, StreamingEnd, StreamingStart, TrajectoryEvent,
    };
    let Ok(envelope) = serde_json::from_str::<serde_json::Value>(stdout) else { return };
    let Some(metrics) = envelope.get("metrics") else { return };
    let (Some(model), Some(wall_ms)) = (metrics.get("model").and_then(|v| v.as_str()), metrics.get("wall_ms").and_then(|v| v.as_u64())) else {
        return;
    };
    let usage: darkmux_trajectory::usage::Usage = serde_json::from_value(metrics.clone()).unwrap_or_default();
    let start_ms = end_ms.saturating_sub(wall_ms);
    let reply_chars = envelope.get("final_assistant").and_then(|v| v.as_str()).map_or(0, |s| s.chars().count() as u64);
    let marks = output_marks(metrics, start_ms, end_ms);
    let partials = marks.len() as u64;
    let mut events = vec![
        TrajectoryEvent::Header(Header { schema_version: darkmux_trajectory::TRAJECTORY_SCHEMA_VERSION.to_string() }),
        TrajectoryEvent::DispatchStart(DispatchStart {
            ts: start_ms,
            model: model.to_string(),
            system_chars: system_chars as u64,
            prompt_chars: prompt_chars as u64,
            tools: Vec::new(),
            // The manifest's `ran_with` holds what the one call asked for.
            request: None,
        }),
        // One stream, request to reply: without it the run has no rate. Why: #3356.
        TrajectoryEvent::StreamingStart(StreamingStart {
            seq: 1,
            ts: start_ms,
            system_chars: system_chars as u64,
            prompt_chars: prompt_chars as u64,
        }),
    ];
    events.extend(marks);
    events.push(TrajectoryEvent::StreamingEnd(StreamingEnd {
        seq: 1,
        ts: end_ms,
        total_content_chars: reply_chars,
        partial_count: partials,
        ..Default::default()
    }));
    events.push(TrajectoryEvent::ModelCompleted(ModelCompleted {
        seq: 1,
        ts: end_ms,
        finish_reason: metrics.get("finish_reason").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
        usage: Some(usage),
        // For `lab submit`'s `servedModel`. Why: #3397.
        reported_model: metrics.get("reported_model").and_then(|v| v.as_str()).map(str::to_string),
        ..Default::default()
    }));
    events.push(TrajectoryEvent::DispatchComplete(DispatchComplete {
        ts: end_ms,
        result: "stop".to_string(),
        wall_ms,
        turn_delay_effective_ms: None,
    }));
    let lines: Vec<String> = events.iter().filter_map(|e| serde_json::to_string(e).ok()).collect();
    let _ = fs::write(run_dir.join(darkmux_trajectory::TRAJECTORY_FILE), lines.join("\n") + "\n");
}

/// What the call says it sent, byte for byte. Why: #3397.
fn effort_of(stdout: &str) -> Option<String> {
    let envelope = serde_json::from_str::<serde_json::Value>(stdout).ok()?;
    envelope.pointer("/metrics/reasoning_effort")?.as_str().map(str::to_string)
}

fn record_effort(run_dir: &Path, effort: Option<String>) -> Result<()> {
    let Some(effort) = effort else { return Ok(()) };
    let mut manifest = RunManifest::read(run_dir)?;
    manifest.effort = Some(effort);
    manifest.write(run_dir)
}

/// No mark when the call did not say, or said its first text arrived as it ended. A second mark, at the end,
/// only when more than one chunk carried text. Why: #3367.
fn output_marks(metrics: &serde_json::Value, start_ms: u64, end_ms: u64) -> Vec<darkmux_trajectory::event::TrajectoryEvent> {
    let Some(wait) = metrics.get("first_token_ms").and_then(|v| v.as_u64()) else {
        return Vec::new();
    };
    let ts = start_ms.saturating_add(wait);
    if ts == 0 || ts >= end_ms {
        return Vec::new();
    }
    let mut marks = vec![output_mark(1, ts, 1)];
    if metrics.get("output_chunks").and_then(|v| v.as_u64()).unwrap_or(0) >= 2 {
        marks.push(output_mark(2, end_ms, 2));
    }
    marks
}

fn output_mark(index: u64, ts: u64, generated: u64) -> darkmux_trajectory::event::TrajectoryEvent {
    use darkmux_trajectory::event::{Partial, TrajectoryEvent};
    TrajectoryEvent::Partial(Partial {
        seq: 1,
        ts,
        partial_index: index,
        delta_chars: 1,
        cumulative_chars: generated,
        generated_chars: Some(generated),
        ..Partial::default()
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn run_dispatch_opts(
    loaded: &LoadedWorkload,
    role_id: &str,
    prompt: &str,
    session_id: &SessionId,
    config_path: Option<&str>,
    profile_name: &str,
    sandbox: &std::result::Result<darkmux_sandbox::Selection, String>,
) -> Result<darkmux_crew::dispatch::DispatchOpts> {
    let mut opts = dispatch_opts(
        role_id,
        prompt,
        session_id,
        loaded.manifest.workload.image.as_deref(),
        config_path,
        profile_name,
        crate::providers::lab_inputs(loaded)?,
        loaded.manifest.workload.runtimes.clone(),
        sandbox,
    );
    opts.model_endpoint_only = loaded.eval_document.is_some();
    Ok(opts)
}

#[allow(clippy::too_many_arguments)]
fn dispatch_opts(
    role_id: &str,
    prompt: &str,
    session_id: &SessionId,
    image: Option<&str>,
    config_path: Option<&str>,
    profile_name: &str,
    lab_inputs: darkmux_crew::dispatch::LabInputs,
    runtimes: darkmux_crew::managed_toolchain::Declarations,
    sandbox: &std::result::Result<darkmux_sandbox::Selection, String>,
) -> darkmux_crew::dispatch::DispatchOpts {
    darkmux_crew::dispatch::DispatchOpts {
        declared_runtimes: runtimes,
        model_endpoint_only: false,
        workdir_git_writable: false,
        finding_sites: None,
        // The lab benchmarks candidate utility models. Why: #2914.
        allow_utility_model: true,
        remote_origin: None,
        // A lab run is a measurement: no sampling cost is charged to it. Why: #2928.
        live_channel: false,
        brief_refs: Vec::new(),
        workspace_read_only: false,
        record_context: None,
        resume_from: None,
        host_out: None,
        max_turns_override: None,
        timeout_override_seconds: None, // (#2480)
        role_id: role_id.to_string(),
        message: prompt.to_string(),
        session: session_id.clone(),
        timeout_seconds: 3600,
        skip_preflight: false,
        json: true,
        workdir: None,
        phase_id: None,
        machine: None,
        wait: true,
        // A single-shot prompt builds up no context to compact.
        compaction: darkmux_crew::dispatch::CompactionDispatchArgs::default(),
        // The resolved name: the profile is part of the run's reproducibility key. Why: #549, #1199.
        profile_name: Some(profile_name.to_string()),
        // The dispatch resolves its model from the lab's `--profiles-file` too. Why: #984.
        config_path: config_path.map(str::to_string),
        force_container: false,
        // Read only by the one-call path; `None` keeps that path's default. Why: #3350.
        max_completion_tokens: None,
        image: crate::providers::dispatch_image(image, Some(sandbox)),
        sandbox: Some(sandbox.clone()),
        model_base_url_override: None,
        step_id: None, // (#1483) set on the graph-step path only
        project_role_commit: None,
        system_prompt_override: None,
        lab_inputs: Some(lab_inputs),
    }
}

#[cfg(test)]
fn resolve_prompt(loaded: &LoadedWorkload) -> Result<String> {
    resolve_prompt_from(loaded, &loaded.base_dir)
}

fn resolve_prompt_from(loaded: &LoadedWorkload, base: &Path) -> Result<String> {
    if let Some(p) = loaded.manifest.workload.prompt.as_ref() {
        return Ok(p.clone());
    }
    if let Some(rel) = loaded.manifest.workload.prompt_file.as_ref() {
        let path = base.join(rel);
        return fs::read_to_string(&path)
            .with_context(|| format!("reading promptFile at {}", path.display()));
    }
    Err(anyhow!(
        "workload \"{}\" must define prompt or promptFile",
        loaded.manifest.workload.id
    ))
}

fn pick_role(loaded: &LoadedWorkload) -> String {
    if let Some(r) = loaded.manifest.workload.role.as_deref() {
        return r.to_string();
    }
    darkmux_types::config_access::default_role().unwrap_or_else(|| "code-reviewer".to_string())
}

pub(crate) fn extract_reply_text(stdout: &str) -> String {
    if stdout.trim().is_empty() {
        return String::new();
    }
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return stdout.to_string();
    };
    if let Some(final_assistant) = parsed.get("final_assistant").and_then(|v| v.as_str()) {
        return final_assistant.to_string();
    }
    if let Some(reply) = parsed.get("reply").and_then(|v| v.as_str()) {
        return reply.to_string();
    }
    String::new()
}

/// `None` is nothing checked: neither a pass nor a fail. Why: #2982.
pub(crate) fn run_verify(loaded: &LoadedWorkload, text: &str) -> Option<VerifyOutcome> {
    run_verify_with(loaded, text, false)
}

pub(crate) fn run_verify_with(loaded: &LoadedWorkload, text: &str, hit_length: bool) -> Option<VerifyOutcome> {
    let v = loaded.manifest.workload.verify.as_ref()?;
    let Some(fields) = expect_report_with(loaded, text, hit_length) else { return Some(keyword_verify(v, text)) };
    let keywords = (!v.must_contain.is_empty() || !v.must_not_contain.is_empty()).then(|| keyword_verify(v, text));
    let passed = fields.passed() && keywords.as_ref().is_none_or(|k| k.passed);
    let details = [Some(fields.details()), keywords.map(|k| k.details)].into_iter().flatten().collect::<Vec<_>>().join("; ");
    Some(VerifyOutcome { passed, details })
}

#[cfg(test)]
pub(crate) fn expect_report(loaded: &LoadedWorkload, text: &str) -> Option<expect::FieldsReport> {
    expect_report_with(loaded, text, false)
}

pub(crate) fn expect_report_with(loaded: &LoadedWorkload, text: &str, hit_length: bool) -> Option<expect::FieldsReport> {
    // Only a prompt run applies it, so another provider's inspect must not show its verdict. Why: #3350.
    if loaded.manifest.workload.provider != PromptProvider.id() {
        return None;
    }
    let want = loaded.manifest.workload.verify.as_ref()?.expect.as_ref()?;
    Some(expect::grade_with(want, text, hit_length))
}

/// A container run continues a reply cut at `length`, so it ends on one only when its window ran out.
/// No trajectory, or no finish reason, is not a hit. Why: #3351.
fn hit_length_limit(run_dir: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(run_dir.join(darkmux_trajectory::TRAJECTORY_FILE)) else { return false };
    raw.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .rfind(|e| e.get("type").and_then(|t| t.as_str()) == Some("model.completed"))
        .and_then(|e| e.get("finish_reason").and_then(|f| f.as_str()).map(|f| f == "length" || f == "max_tokens"))
        .unwrap_or(false)
}

fn keyword_verify(v: &crate::workloads::types::VerifySpec, text: &str) -> VerifyOutcome {
    // With a `command` the keyword quotes a test runner's fixed-case output, so case counts; without one it
    // matches free prose, where case means nothing. Why: #2493, #2616.
    let case_sensitive = v.command.is_some();
    let matches = |haystack: &str, needle: &str| -> bool {
        if case_sensitive {
            haystack.contains(needle)
        } else {
            haystack.to_lowercase().contains(&needle.to_lowercase())
        }
    };
    let missing: Vec<&String> = v
        .must_contain
        .iter()
        .filter(|s| !matches(text, s))
        .collect();
    let present: Vec<&String> = v
        .must_not_contain
        .iter()
        .filter(|s| matches(text, s))
        .collect();
    if missing.is_empty() && present.is_empty() {
        return VerifyOutcome {
            passed: true,
            details: "all keyword checks passed".into(),
        };
    }
    let mut bits = Vec::new();
    if !missing.is_empty() {
        bits.push(format!(
            "missing keywords: {}",
            missing
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !present.is_empty() {
        bits.push(format!(
            "disallowed keywords found: {}",
            present
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    VerifyOutcome {
        passed: false,
        details: bits.join("; "),
    }
}

pub(crate) fn verify_note(verify: Option<&VerifyOutcome>) -> String {
    match verify {
        Some(v) if v.passed => format!("verify: ok: {}", v.details),
        Some(v) => format!("verify: fail: {}", v.details),
        None => "verify: not checked: no verify spec".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3832.
    #[test]
    fn a_prompt_dispatch_ran_in_an_image_only_in_docker_and_never_as_one_call() {
        use darkmux_sandbox::BackendKind;
        assert!(ran_in_an_image(false, &Ok(BackendKind::Docker)));
        assert!(!ran_in_an_image(true, &Ok(BackendKind::Docker)), "a one-call dispatch runs in no image");
        assert!(!ran_in_an_image(false, &Ok(BackendKind::Seatbelt)));
        assert!(!ran_in_an_image(false, &Err("refused".into())));
    }
    use crate::workloads::types::{VerifySpec, WorkloadManifest, WorkloadSource, WorkloadSpec};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn make_loaded(spec: WorkloadSpec, base_dir: PathBuf) -> LoadedWorkload {
        LoadedWorkload {
            manifest: WorkloadManifest { schema_version: None, workload: spec },
            base_dir,
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        }
    }

    fn spec_with_prompt(prompt: &str) -> WorkloadSpec {
        WorkloadSpec {
            runtimes: Default::default(),
            id: "t".into(),
            provider: "prompt".into(),
            description: None,
            role: None,
            prompt: Some(prompt.into()),
            prompt_file: None,
            sandbox_seed: None,
            setup_content: BTreeMap::new(),
            requires_external_sandbox: false,
            requires_fixture: None,
            verify: None,
            expected: None,
            image: None,
            trials: None,
            task_timeout_seconds: None,
            chain_depths: None,
            reply_room: None,
            seed: None,
            extras: BTreeMap::new(),
        }
    }

    #[test]
    fn finish_run_records_how_the_dispatch_ended_from_the_dispatch_itself() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(spec_with_prompt("hi"), tmp.path().to_path_buf());
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let cases = [
            (1, r#"{"result":"escalation_compaction_reread_loop"}"#, false, Some("escalation_compaction_reread_loop"), false),
            (1, r#"{"result":"error"}"#, false, None, true),
            (0, r#"{"result":"stop"}"#, true, None, false),
        ];
        for (i, (exit_code, stdout, ok, escalation, errored)) in cases.into_iter().enumerate() {
            let run_dir = tmp.path().join(format!("run{i}"));
            fs::create_dir_all(&run_dir).unwrap();
            let d = Dispatched { exit_code, stdout: stdout.into(), stderr: "boom".into(), runtimes: Default::default(), recorded: crate::lab::ran_with::tests::recorded_killed() };
            let r = finish_run(&FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, reply_cap: None, n_ctx: None, prompt_tokens_counted: None, refused: &[], isolation: None }, &d).unwrap();
            assert_eq!(r.ok, ok, "case {i}");
            assert_eq!(r.escalation.as_deref(), escalation, "case {i}");
            assert_eq!(r.error.is_some(), errored, "case {i}: an escalation is not an error");
            let manifest: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
            assert_eq!(manifest["ok"], ok, "case {i}");
            assert_eq!(manifest["manifest_schema_version"], darkmux_types::data_version::RUN_MANIFEST_SCHEMA_VERSION, "case {i}");
            assert_eq!(manifest.get("escalation").and_then(|e| e.as_str()), escalation, "case {i}");
            assert_eq!(manifest["ran_with"]["models"][0]["n_ctx"], 131072, "case {i}");
            assert_eq!(manifest["killed_by"], "memory_limit", "case {i}");
        }
    }

    #[test]
    fn inspect_names_the_escalation_the_providers_own_manifest_recorded() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run1");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(spec_with_prompt("hi"), tmp.path().to_path_buf());
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        for (end, want) in [
            (
                DispatchEnd::Escalated { reason: "escalation_compaction_reread_loop".into() },
                Some("outcome=escalated (escalation_compaction_reread_loop)"),
            ),
            (DispatchEnd::Failed, None),
        ] {
            write_manifest(
                &run_dir,
                &ManifestInputs {
                    workload_id: "w",
                    profile_name: "p",
                    profile_description: "",
                    duration_ms: 1,
                    session_id: &session,
                    verify: None,
                    end: &end,
                    refused: &[],
                },
            )
            .unwrap();
            let notes = PromptProvider.inspect(&loaded, &run_dir).unwrap().notes;
            let found = notes.iter().find(|n| n.starts_with("outcome=")).map(String::as_str);
            assert_eq!(found, want, "{notes:?}");
        }
    }

    fn spec_expecting(expect: serde_json::Value) -> WorkloadSpec {
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec { expect: Some(expect.as_object().unwrap().clone()), ..Default::default() });
        spec
    }

    #[test]
    fn run_verify_grades_the_reply_against_verify_expect() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(spec_expecting(serde_json::json!({"a": "1", "b": "2"})), tmp.path().to_path_buf());
        let pass = run_verify(&loaded, r#"{"a": "1", "b": "2"}"#).unwrap();
        assert_eq!((pass.passed, pass.details.as_str()), (true, "fields 2/2: all match"));
        let fail = run_verify(&loaded, r#"{"a": "1", "b": "B"}"#).unwrap();
        assert_eq!((fail.passed, fail.details.as_str()), (false, "fields 1/2: missed b"));
    }

    #[test]
    fn run_verify_with_expect_and_keywords_needs_both() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_expecting(serde_json::json!({"a": "1"}));
        spec.verify.as_mut().unwrap().must_not_contain = vec!["sorry".into()];
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert!(run_verify(&loaded, r#"{"a": "1"}"#).unwrap().passed);
        let v = run_verify(&loaded, r#"sorry {"a": "1"}"#).unwrap();
        assert!(!v.passed);
        assert_eq!(v.details, "fields 1/1: all match; disallowed keywords found: sorry");
    }

    #[test]
    fn run_verify_without_expect_is_the_keyword_check_unchanged() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec::default());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let v = run_verify(&loaded, "anything").unwrap();
        assert_eq!((v.passed, v.details.as_str()), (true, "all keyword checks passed"));
        assert!(expect_report(&loaded, "anything").is_none());
    }

    #[test]
    fn finish_run_records_the_fields_count_and_the_reply_cap() {
        let tmp = TempDir::new().unwrap();
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let envelope = |reply: &str| serde_json::json!({"result": "stop", "final_assistant": reply}).to_string();
        let manifest_of = |dir: &Path| -> serde_json::Value {
            serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).unwrap()).unwrap()
        };

        let loaded = make_loaded(spec_expecting(serde_json::json!({"a": "1", "b": "2", "c": "3"})), tmp.path().to_path_buf());
        let run_dir = tmp.path().join("structured");
        fs::create_dir_all(&run_dir).unwrap();
        let d = Dispatched { exit_code: 0, stdout: envelope(r#"{"a": "1", "b": "x", "c": "3"}"#), stderr: String::new(), runtimes: Default::default(), recorded: None };
        let inputs = FinishInputs {
            loaded: &loaded,
            run_dir: &run_dir,
            profile: &profile,
            profile_name: "p",
            session_id: &session,
            duration_ms: 1,
            reply_cap: Some(30_000),
            n_ctx: Some(16_384),
            prompt_tokens_counted: Some(6_148),
            refused: &[],
            isolation: None,
        };
        let r = finish_run(&inputs, &d).unwrap();
        assert!(!r.verify.unwrap().passed);
        let m = manifest_of(&run_dir);
        assert_eq!(m["verify"]["passed"], false);
        assert_eq!(m["verify"]["fields_correct"], 2);
        assert_eq!(m["verify"]["fields_expected"], 3);
        assert_eq!(m["verify"]["fields_missed"], serde_json::json!(["b"]));
        assert_eq!(m["max_completion_tokens"], 30_000);
        assert_eq!(m["n_ctx"], 16_384, "the window the dispatch selected");
        assert_eq!(m["prompt_tokens_counted"], 6_148, "the tokens counted against that window");

        let plain = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        let run_dir = tmp.path().join("plain");
        fs::create_dir_all(&run_dir).unwrap();
        let d = Dispatched { exit_code: 0, stdout: envelope("hi"), stderr: String::new(), runtimes: Default::default(), recorded: None };
        let inputs = FinishInputs { loaded: &plain, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, reply_cap: None, n_ctx: None, prompt_tokens_counted: None, refused: &[], isolation: None };
        finish_run(&inputs, &d).unwrap();
        let m = manifest_of(&run_dir);
        assert!(m.get("max_completion_tokens").is_none());
        assert!(m.get("n_ctx").is_none() && m.get("prompt_tokens_counted").is_none());
        assert!(m["verify"].is_null(), "no verify spec: not checked, as before");
    }

    /// Why: #3351.
    #[test]
    fn finish_run_names_the_length_limit_only_when_the_reply_hit_it() {
        let tmp = TempDir::new().unwrap();
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let loaded = make_loaded(spec_expecting(serde_json::json!({"a": "1"})), tmp.path().to_path_buf());
        let stdout = serde_json::json!({"result": "stop", "final_assistant": r#"{"a": "#}).to_string();
        for (finish, want) in [
            ("length", "fields 0/1: the reply's JSON object is cut off: the reply hit its length limit"),
            ("stop", "fields 0/1: the reply's JSON object ends before it closes"),
            ("", "fields 0/1: the reply's JSON object ends before it closes"),
        ] {
            let run_dir = tmp.path().join(format!("run-{finish}"));
            fs::create_dir_all(&run_dir).unwrap();
            fs::write(
                run_dir.join("trajectory.jsonl"),
                format!("{{\"type\":\"model.completed\",\"seq\":1,\"ts\":1,\"finish_reason\":\"{finish}\"}}\n"),
            )
            .unwrap();
            let d = Dispatched { exit_code: 0, stdout: stdout.clone(), stderr: String::new(), runtimes: Default::default(), recorded: None };
            let inputs = FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, reply_cap: None, n_ctx: None, prompt_tokens_counted: None, refused: &[], isolation: None };
            let r = finish_run(&inputs, &d).unwrap();
            assert_eq!(r.verify.unwrap().details, want, "finish_reason {finish:?}");
            let inspected = PromptProvider.inspect(&loaded, &run_dir).unwrap();
            assert_eq!(inspected.verify.unwrap().details, want, "inspect, finish_reason {finish:?}");
        }
    }

    #[test]
    fn reply_room_is_the_window_minus_one_token_per_two_bytes() {
        assert_eq!(reply_room_from(32_768, 3_000, "w").unwrap(), 32_768 - 1_500 - REPLY_ROOM_OVERHEAD_TOKENS);
        assert_eq!(reply_room_from(8_192, 1, "w").unwrap(), 8_192 - 1 - REPLY_ROOM_OVERHEAD_TOKENS);
        // Measured: a ~23 KB extraction prompt was 6,144 tokens on a 1.7B model. Why: #3953.
        assert!(reply_room_from(16_384, 22_890, "w").unwrap() >= 4_000);
        let err = reply_room_from(4_096, 11_000, "w").unwrap_err().to_string();
        assert!(err.contains("raise the profile's n_ctx"), "{err}");
    }

    #[test]
    fn reply_room_follows_the_dispatchs_own_route() {
        use darkmux_crew::dispatch::OneCallContext;
        assert_eq!(reply_room_for(None, "x", "w").unwrap(), None, "the container path sends no cap");
        let ctx = |n_ctx| Some(OneCallContext { model: "m".into(), n_ctx, max_output_tokens: None, system_prompt_bytes: 5_700, system_prompt_chars: 5_700 });
        let err = reply_room_for(ctx(None), "x", "w").unwrap_err().to_string();
        assert!(err.contains("`m` declares no n_ctx"), "{err}");
        // "日本" is six bytes, on top of the system prompt's 5,700.
        assert_eq!(reply_room_for(ctx(Some(16_384)), "日本", "w").unwrap(), Some(16_384 - 2_853 - REPLY_ROOM_OVERHEAD_TOKENS));
    }

    #[test]
    fn reply_room_stops_at_the_models_output_limit() {
        use darkmux_crew::dispatch::OneCallContext;
        let ctx = |max| Some(OneCallContext { model: "m".into(), n_ctx: Some(200_000), max_output_tokens: max, system_prompt_bytes: 5_700, system_prompt_chars: 5_700 });
        assert_eq!(reply_room_for(ctx(Some(128_000)), "x", "w").unwrap(), Some(128_000));
        let room = 200_000 - 2_851 - REPLY_ROOM_OVERHEAD_TOKENS;
        assert_eq!(reply_room_for(ctx(Some(250_000)), "x", "w").unwrap(), Some(room));
        assert_eq!(reply_room_for(ctx(None), "x", "w").unwrap(), Some(room));
        let err = reply_room_for(ctx(Some(0)), "x", "w").unwrap_err().to_string();
        assert!(err.contains("declares max_output_tokens 0"), "{err}");
    }

    /// Why: #3397.
    #[test]
    fn a_run_records_only_the_effort_its_call_sent() {
        let sent = serde_json::json!({"result": "stop", "final_assistant": "{}", "metrics": {
            "model": "m", "endpoint": "e", "wall_ms": 1, "turns": 1, "reasoning_effort": " high "}}).to_string();
        assert_eq!(effort_of(&sent).as_deref(), Some(" high "), "never trimmed");
        let unsent = serde_json::json!({"result": "stop", "final_assistant": "{}", "metrics": {"model": "m"}}).to_string();
        assert_eq!(effort_of(&unsent), None);
        assert_eq!(effort_of("plain text"), None);
        let tmp = TempDir::new().unwrap();
        RunManifest { ok: Some(true), ..RunManifest::default() }.write(tmp.path()).unwrap();
        record_effort(tmp.path(), None).unwrap();
        assert_eq!(RunManifest::read(tmp.path()).unwrap().effort, None);
        record_effort(tmp.path(), Some("low".into())).unwrap();
        let m = RunManifest::read(tmp.path()).unwrap();
        assert_eq!((m.effort.as_deref(), m.ok), (Some("low"), Some(true)), "the rest of the manifest is kept");
    }

    #[test]
    fn a_one_call_run_writes_the_trajectory_of_its_one_call() {
        let tmp = TempDir::new().unwrap();
        let stdout = serde_json::json!({"result": "stop", "final_assistant": "{}", "metrics": {
            "model": "m", "endpoint": "e", "wall_ms": 13_100, "turns": 1,
            "prompt_tokens": 6_000, "completion_tokens": 900, "total_tokens": 6_900}})
        .to_string();
        write_one_call_trajectory(&stdout, 5_700, 21_000, tmp.path(), 1_000_000);
        let fold = crate::lab::inspect::checked_run_trajectory(tmp.path()).unwrap();
        assert_eq!(fold.events, 5, "the header is a marker, not an event");
        assert_eq!(fold.schema_version.as_deref(), Some(darkmux_trajectory::TRAJECTORY_SCHEMA_VERSION));
        assert_eq!(fold.model_calls, 1);
        assert_eq!(fold.frames, vec![Some(900)]);
        let start = fold.start.as_ref().unwrap();
        assert_eq!((start.model.as_str(), start.system_chars, start.prompt_chars, start.ts), ("m", 5_700, 21_000, 1_000_000 - 13_100));
        let complete = fold.complete.as_ref().unwrap();
        assert_eq!((complete.result.as_str(), complete.wall_ms), ("stop", 13_100));
        let text = fs::read_to_string(tmp.path().join(darkmux_trajectory::TRAJECTORY_FILE)).unwrap();
        assert_eq!(crate::lab::manifest::served_model_in(&text), None, "the envelope named no answering model");
        let served = TempDir::new().unwrap();
        let named = serde_json::json!({"result": "stop", "final_assistant": "{}", "metrics": {
            "model": "claude-haiku", "endpoint": "e", "wall_ms": 100, "turns": 1, "reported_model": "claude-haiku-4-5-20251001",
            "prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30}})
        .to_string();
        write_one_call_trajectory(&named, 1, 1, served.path(), 1_000_000);
        let text = fs::read_to_string(served.path().join(darkmux_trajectory::TRAJECTORY_FILE)).unwrap();
        assert_eq!(crate::lab::manifest::served_model_in(&text).as_deref(), Some("claude-haiku-4-5-20251001"), "(#3397) the reply's model");
        let stats = crate::lab::stats::compute_from_dir(tmp.path(), &tmp.path().join("flows")).expect("the run's numbers can be read");
        // With no rate, `lab submit` uploads tokensPerSecond null. Why: #3356.
        assert_eq!(fold.streams.len(), 1);
        assert_eq!(fold.streams[0].ms(), 13_100);
        assert_eq!(stats.tok_per_s, Some(68.7));
        assert!(stats.checks.frames_match_streams && stats.checks.all_streams_billed);
        assert!(!stats.unreconciled().iter().any(|w| w.contains("streams")), "{:?}", stats.unreconciled());
        let cut = TempDir::new().unwrap();
        let stdout = serde_json::json!({"result": "stop", "final_assistant": "{", "metrics": {
            "model": "m", "endpoint": "e", "wall_ms": 100, "turns": 1, "finish_reason": "length",
            "prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30}})
        .to_string();
        write_one_call_trajectory(&stdout, 1, 1, cut.path(), 1_000_000);
        assert!(hit_length_limit(cut.path()));
        let fold = crate::lab::inspect::checked_run_trajectory(cut.path()).unwrap();
        assert_eq!(fold.model_calls, 1);
        crate::lab::stats::compute_from_dir(cut.path(), &cut.path().join("flows")).expect("a cut call's numbers read too");
        assert!(!hit_length_limit(tmp.path()), "no finish reason is not a hit");
        let other = TempDir::new().unwrap();
        write_one_call_trajectory("plain text", 1, 1, other.path(), 1_000_000);
        assert!(!other.path().join("trajectory.jsonl").exists());
    }

    /// Why: #3367.
    #[test]
    fn a_one_call_run_marks_time_to_first_token_when_the_stream_reported_it() {
        let tmp = TempDir::new().unwrap();
        let stdout = serde_json::json!({"result": "stop", "final_assistant": "hello", "metrics": {
            "model": "m", "endpoint": "e", "wall_ms": 13_100, "turns": 1,
            "prompt_tokens": 6_000, "completion_tokens": 900, "total_tokens": 6_900,
            "first_token_ms": 2_000, "output_chunks": 4}})
        .to_string();
        write_one_call_trajectory(&stdout, 100, 100, tmp.path(), 1_000_000);
        let fold = crate::lab::inspect::checked_run_trajectory(tmp.path()).unwrap();
        assert_eq!(fold.streams[0].output_chunks, 2, "two observations: the first text, and the rest");
        assert_eq!(fold.streams[0].first_output_after_ms(), Some(2_000));
        let stats = crate::lab::stats::compute_from_dir(tmp.path(), &tmp.path().join("flows")).expect("numbers");
        assert_eq!(stats.first_token_ms_median, Some(2_000));
        assert_eq!(stats.first_token_ms_max, Some(2_000));
        // 900 completion tokens over the 11.1 s after the first token.
        assert_eq!(stats.decode_tok_per_s, Some(81.1));

        let one = TempDir::new().unwrap();
        let stdout = serde_json::json!({"result": "stop", "final_assistant": "hello", "metrics": {
            "model": "m", "endpoint": "e", "wall_ms": 13_100, "turns": 1,
            "prompt_tokens": 6_000, "completion_tokens": 900, "total_tokens": 6_900,
            "first_token_ms": 2_000, "output_chunks": 1}})
        .to_string();
        write_one_call_trajectory(&stdout, 100, 100, one.path(), 1_000_000);
        let stats = crate::lab::stats::compute_from_dir(one.path(), &one.path().join("flows")).expect("numbers");
        assert_eq!(stats.first_token_ms_median, Some(2_000), "one chunk still has a wait");
        assert_eq!(stats.decode_tok_per_s, None, "one chunk has no decode interval");

        let late = TempDir::new().unwrap();
        let stdout = serde_json::json!({"result": "stop", "final_assistant": "hello", "metrics": {
            "model": "m", "endpoint": "e", "wall_ms": 13_100, "turns": 1,
            "prompt_tokens": 6_000, "completion_tokens": 900, "total_tokens": 6_900,
            "first_token_ms": 13_100, "output_chunks": 4}})
        .to_string();
        write_one_call_trajectory(&stdout, 100, 100, late.path(), 1_000_000);
        let stats = crate::lab::stats::compute_from_dir(late.path(), &late.path().join("flows")).expect("numbers");
        assert_eq!(stats.first_token_ms_median, None, "text that arrives as the call ends is not a measured wait");
        assert_eq!(stats.decode_tok_per_s, None);
    }

    #[test]
    fn the_runtime_trajectory_is_kept_in_the_run_dir() {
        let tmp = TempDir::new().unwrap();
        let (out, run_dir) = (tmp.path().join("out"), tmp.path().join("run"));
        fs::create_dir_all(out.join(".darkmux-runtime")).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), "{\"event\":\"x\"}\n").unwrap();
        preserve_trajectory(None, &run_dir);
        assert!(!run_dir.join("trajectory.jsonl").exists());
        preserve_trajectory(Some(&out), &run_dir);
        assert_eq!(fs::read_to_string(run_dir.join("trajectory.jsonl")).unwrap(), "{\"event\":\"x\"}\n");
    }

    /// The out dir is in the process temp directory, named by role and microseconds: each test arms its own role,
    /// or two parallel tests could share one.
    struct RemoveOut(std::path::PathBuf);
    impl Drop for RemoveOut {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Why: #3351.
    #[test]
    fn an_interrupted_prompt_dispatch_keeps_and_closes_its_trajectory() {
        let tmp = TempDir::new().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir_all(&run).unwrap();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "reviewer", "w");
        let mut opts = dispatch_opts("reviewer", "hi", &session, None, None, "p", darkmux_crew::dispatch::LabInputs::Builtin, Default::default(), &Err("no read".into()));
        let guard = PromptDispatchGuard::arm("reviewer-a", "w", &run, &mut opts);
        let out = opts.host_out.clone().expect("the out dir is named before dispatch");
        let _remove_out = RemoveOut(out.clone());
        fs::create_dir_all(out.join(".darkmux-runtime")).unwrap();
        fs::write(
            out.join(".darkmux-runtime/trajectory.jsonl"),
            "{\"type\":\"dispatch.start\",\"ts\":1000,\"model\":\"m\"}\n\
             {\"type\":\"model.completed\",\"seq\":1,\"ts\":2000,\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}\n",
        )
        .unwrap();
        drop(guard);
        let fold = darkmux_trajectory::TrajectoryFold::from_path(&run.join("trajectory.jsonl"));
        assert_eq!(fold.turns(), 1, "what completed is in the run dir");
        assert_eq!(fold.complete.expect("a terminal record").result, darkmux_trajectory::RESULT_INTERRUPTED);
        assert!(!run.join("manifest.json").exists(), "a clean copy writes no refusal manifest");
    }

    /// Why: #3351.
    #[test]
    fn a_dropped_prompt_guard_records_a_refused_copy_on_the_manifest() {
        let tmp = TempDir::new().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir_all(&run).unwrap();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "reviewer", "w");
        let mut opts = dispatch_opts("reviewer", "hi", &session, None, None, "p", darkmux_crew::dispatch::LabInputs::Builtin, Default::default(), &Err("no read".into()));
        let guard = PromptDispatchGuard::arm("reviewer-b", "w", &run, &mut opts);
        let out = opts.host_out.clone().unwrap();
        let _remove_out = RemoveOut(out.clone());
        fs::create_dir_all(out.join(".darkmux-runtime")).unwrap();
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), "{\"type\":\"dispatch.start\",\"ts\":1,\"model\":\"m\"}\n").unwrap();
        let secret = tmp.path().join("host-secret.txt");
        fs::write(&secret, "HOST-SECRET-2869").unwrap();
        std::os::unix::fs::symlink(&secret, out.join(".darkmux-runtime/findings.jsonl")).unwrap();

        drop(guard);

        assert!(!run.join("findings.jsonl").exists(), "a refused symlink must not be copied");
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(run.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["provider"], "prompt");
        // Why: #3356.
        assert_eq!(manifest["workload"], "w");
        assert_eq!(manifest["ok"], false, "the dispatch did not complete");
        assert_eq!(manifest["schema_version"], 6);
        assert_eq!(manifest["refused_artifacts"][0]["file"], "findings.jsonl");
        assert!(manifest["refused_artifacts"][0]["reason"].as_str().unwrap().contains("symlink"));
        let copied = fs::read_to_string(run.join("trajectory.jsonl")).unwrap();
        assert!(copied.contains("interrupted"), "the error path still closes the trajectory");
        assert!(!copied.contains("HOST-SECRET-2869"));
    }

    /// Why: #3351.
    #[test]
    fn a_kept_prompt_dispatch_records_a_refusal_and_does_not_close_the_trajectory() {
        let tmp = TempDir::new().unwrap();
        let run = tmp.path().join("run");
        fs::create_dir_all(&run).unwrap();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "reviewer", "w");
        let mut opts = dispatch_opts("reviewer", "hi", &session, None, None, "p", darkmux_crew::dispatch::LabInputs::Builtin, Default::default(), &Err("no read".into()));
        let guard = PromptDispatchGuard::arm("reviewer-c", "w", &run, &mut opts);
        let out = opts.host_out.clone().unwrap();
        let _remove_out = RemoveOut(out.clone());
        fs::create_dir_all(out.join(".darkmux-runtime")).unwrap();
        // Open on purpose: only the error path closes a trajectory.
        let body = "{\"type\":\"dispatch.start\",\"ts\":1,\"model\":\"m\"}\n";
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), body).unwrap();
        let secret = tmp.path().join("host-secret.txt");
        fs::write(&secret, "HOST-SECRET-2869").unwrap();
        std::os::unix::fs::symlink(&secret, out.join(".darkmux-runtime/findings.jsonl")).unwrap();

        let refused = guard.keep(Some(&out), &run);
        let copied = fs::read_to_string(run.join("trajectory.jsonl")).unwrap();
        assert_eq!(copied, body, "a disarmed guard must not append interrupted");
        assert!(!copied.contains("interrupted"));
        assert!(!run.join("findings.jsonl").exists(), "a refused symlink must not be copied");
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].file, "findings.jsonl");
        assert!(refused[0].reason.contains("symlink"), "{}", refused[0].reason);

        let loaded = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        let profile = darkmux_types::Profile::default();
        let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop","final_assistant":"hi"}"#.into(), stderr: String::new(), runtimes: Default::default(), recorded: None };
        finish_run(
            &FinishInputs {
                loaded: &loaded,
                run_dir: &run,
                profile: &profile,
                profile_name: "p",
                session_id: &session,
                duration_ms: 1,
                reply_cap: None,
                n_ctx: None,
                prompt_tokens_counted: None,
                refused: &refused,
                isolation: None,
            },
            &d,
        )
        .unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(run.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["refused_artifacts"][0]["file"], "findings.jsonl");
        assert!(manifest["refused_artifacts"][0]["reason"].as_str().unwrap().contains("symlink"));
        assert_eq!(fs::read_to_string(run.join("trajectory.jsonl")).unwrap(), body);
    }

    /// Why: #3350.
    #[test]
    fn prompt_file_resolves_in_the_fixture_copy_when_the_workload_binds_one() {
        let tmp = TempDir::new().unwrap();
        let (doc_dir, sandbox) = (tmp.path().join("doc"), tmp.path().join("sandbox"));
        fs::create_dir_all(&doc_dir).unwrap();
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(doc_dir.join("in.txt"), "beside the document").unwrap();
        fs::write(sandbox.join("in.txt"), "from the fixture").unwrap();
        let mut spec = spec_with_prompt("");
        spec.prompt = None;
        spec.prompt_file = Some("in.txt".into());
        let unbound = make_loaded(spec.clone(), doc_dir.clone());
        assert_eq!(resolve_prompt_from(&unbound, prompt_base(&unbound, &sandbox)).unwrap(), "beside the document");
        spec.requires_fixture = Some("biz@1.0".into());
        let bound = make_loaded(spec, doc_dir);
        assert_eq!(resolve_prompt_from(&bound, prompt_base(&bound, &sandbox)).unwrap(), "from the fixture");
    }

    /// Why: #3363.
    #[test]
    #[serial_test::serial]
    fn a_fixture_bound_prompt_run_dispatches_the_role_read_from_the_eval() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let (doc_dir, sandbox, run_dir, eval) = (state.join("doc"), state.join("sandbox"), state.join("run"), state.join("eval"));
        for d in [&doc_dir, &sandbox, &run_dir, &eval.join("roles")] {
            fs::create_dir_all(d).unwrap();
        }
        let role = serde_json::json!({"id": "probe-3363", "description": "d", "tool_palette": {"allow": [], "deny": []},
            "escalation_contract": "bail-with-explanation"});
        fs::write(eval.join("roles/probe-3363.json"), role.to_string()).unwrap();
        fs::write(eval.join("roles/probe-3363.md"), "# probe\n").unwrap();
        let mut spec = spec_with_prompt("hi");
        spec.role = Some("probe-3363".into());
        spec.requires_fixture = Some("biz@1.0".into());
        let mut loaded = make_loaded(spec, doc_dir);
        let registry = state.join("no-such-profiles-3363.json");
        let err = PromptProvider
            .run(&loaded, &run_dir, &sandbox, &darkmux_types::Profile::default(), "p", registry.to_str(), None,
                &RunId::lab("r3363").unwrap(), &mut |_: &SessionId| {})
            .unwrap_err();
        assert!(format!("{err:#}").contains("its eval's role was not read"), "{err:#}");
        let inputs = darkmux_crew::dispatch::LabInputs::for_fixture(&eval, &darkmux_crew::dispatch::RoleLayout::Legacy { eval_dir: None }, "probe-3363").unwrap();
        loaded.lab_inputs = Some(inputs.clone());
        let session = SessionId::adhoc(RunId::lab("r3363").unwrap(), "probe-3363", "t");
        let opts = run_dispatch_opts(&loaded, "probe-3363", "hi", &session, registry.to_str(), "p", &Err("no read".into())).unwrap();
        assert_eq!(opts.lab_inputs.as_ref(), Some(&inputs), "the eval's exact role bytes");
        assert!(!opts.model_endpoint_only, "no eval's own workload");
        loaded.eval_document = Some(crate::workloads::types::EvalDocument { eval_dir: "eval".into(), workload_path: "eval/workloads/w.json".into(), workload_sha256: String::new(), inputs: Default::default() });
        let evals = run_dispatch_opts(&loaded, "probe-3363", "hi", &session, registry.to_str(), "p", &Err("no read".into())).unwrap();
        assert!(evals.model_endpoint_only, "an eval's run (#3312)");
        let carried = darkmux_crew::dispatch::lab_role(opts.lab_inputs.as_ref().unwrap(), "probe-3363").unwrap();
        assert_eq!(carried.id, "probe-3363", "a role darkmux does not compile in, so not the Builtin inputs");
    }

    /// Why: #3825.
    #[test]
    fn a_pinned_image_reaches_the_prompt_dispatch_only_under_docker() {
        use darkmux_sandbox::{BackendKind, Selection};
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("hi");
        spec.image = Some("node:24-slim".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let opts_for = |read: std::result::Result<Selection, String>| {
            run_dispatch_opts(&loaded, "coder", "hi", &session, None, "p", &read).expect("opts")
        };
        let sel = |kind| Ok(Selection { kind, source: darkmux_types::config_access::Source::BuiltIn });
        let docker = opts_for(sel(BackendKind::Docker));
        assert_eq!(docker.image.as_deref(), Some("node:24-slim"), "Docker runs the pinned image");
        assert_eq!(docker.sandbox, Some(sel(BackendKind::Docker)), "the run's own read");
        let seatbelt = opts_for(sel(BackendKind::Seatbelt));
        assert_eq!(seatbelt.image, None, "Seatbelt runs this Mac's own programs");
        assert_eq!(seatbelt.sandbox, Some(sel(BackendKind::Seatbelt)));
        assert_eq!(opts_for(sel(BackendKind::Landlock)).image, None, "Landlock runs this host's own programs");
        let refused = opts_for(Err("refused here".into()));
        assert_eq!(refused.image.as_deref(), Some("node:24-slim"));
        assert_eq!(refused.sandbox, Some(Err("refused here".to_string())), "a refusal is carried, not read again");
    }

    /// Why: #3825.
    #[test]
    fn a_prompt_runs_isolation_is_recorded_in_its_manifest() {
        use crate::lab::manifest::RunIsolation;
        use darkmux_sandbox::BackendKind;
        let iso = |sandbox: Option<&str>, image_not_used: Option<&str>| RunIsolation {
            extras: Default::default(),
            runtimes: Default::default(),
            image_runtimes: Default::default(),
            default_runtimes: Default::default(),
            tests_never_started: false,
            network: None,
            sandbox: sandbox.map(str::to_string),
            tests: None,
            image_not_used: image_not_used.map(str::to_string),
        };
        assert_eq!(prompt_isolation(Some("node:22"), false, Ok(BackendKind::Seatbelt)), iso(Some("seatbelt"), Some("node:22")));
        assert_eq!(prompt_isolation(Some("node:22"), false, Ok(BackendKind::Docker)), iso(Some("docker"), None));
        assert_eq!(prompt_isolation(None, false, Ok(BackendKind::Landlock)), iso(Some("landlock"), None));
        assert_eq!(prompt_isolation(Some("node:22"), true, Ok(BackendKind::Docker)), iso(None, Some("node:22")), "one call: no sandbox, no image");
        assert_eq!(prompt_isolation(None, true, Ok(BackendKind::Seatbelt)), iso(None, None));

        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run1");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop","final_assistant":"hi"}"#.into(), stderr: String::new(), runtimes: Default::default(), recorded: None };
        let inputs = FinishInputs {
            loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1,
            reply_cap: None, n_ctx: None, prompt_tokens_counted: None, refused: &[],
            isolation: Some(iso(Some("seatbelt"), Some("node:22"))),
        };
        finish_run(&inputs, &d).unwrap();
        let written: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(written["isolation"], serde_json::json!({"sandbox": "seatbelt", "image_not_used": "node:22"}));
    }

    /// Why: #3825.
    #[test]
    fn only_a_sandboxed_prompt_dispatch_announces_an_unused_image() {
        use darkmux_sandbox::BackendKind;
        for kind in [BackendKind::Seatbelt, BackendKind::Landlock] {
            let note = darkmux_crew::contained_command::image_not_used_note("node:22", kind);
            assert_eq!(image_note(&prompt_isolation(Some("node:22"), false, Ok(kind)), false, Some(kind)), Some(note));
        }
        let one_call = prompt_isolation(Some("node:22"), true, Ok(BackendKind::Seatbelt));
        assert_eq!(image_note(&one_call, true, Some(BackendKind::Seatbelt)), None, "one call: no sandbox to speak of");
        let docker = prompt_isolation(Some("node:22"), false, Ok(BackendKind::Docker));
        assert_eq!(image_note(&docker, false, Some(BackendKind::Docker)), None, "Docker used the image");
    }

    /// Why: #3397, #3825, #3832.
    #[test]
    fn a_prompt_run_records_what_its_dispatch_actually_did() {
        use darkmux_sandbox::BackendKind;
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.image = Some("node:22".into());
        spec.runtimes = [("node".to_string(), "24".to_string())].into();
        let mut loaded = make_loaded(spec, tmp.path().to_path_buf());
        loaded.image_runtimes = [("node".to_string(), "24.1.0".to_string())].into();
        let route = OneCallFacts { model: None, reply_cap: Some(700), system_chars: 9, n_ctx: Some(4096), prompt_tokens_counted: Some(600) };
        let stdout = serde_json::json!({"result": "stop", "metrics": {"reasoning_effort": "high"}}).to_string();
        let mut d = Dispatched { exit_code: 0, stdout, stderr: String::new(), runtimes: Default::default(), recorded: None };
        let here = crate::lab::runtimes::supplied(&loaded.manifest.workload.runtimes, true);
        let platform = darkmux_platform::current().node_release_platform();
        assert_eq!(here.is_empty(), platform.is_none(), "darkmux supplies Node 24 on {platform:?}");

        let one = recorded(&loaded, true, Ok(BackendKind::Seatbelt), &d, &route);
        assert_eq!(one.effort.as_deref(), Some("high"));
        assert_eq!((one.reply_cap, one.n_ctx, one.prompt_tokens_counted), (Some(700), Some(4096), Some(600)));
        assert_eq!(one.isolation, prompt_isolation(Some("node:22"), true, Ok(BackendKind::Seatbelt)), "no runtimes either");
        assert_eq!(one.image_note, None);

        let seatbelt = recorded(&loaded, false, Ok(BackendKind::Seatbelt), &d, &route);
        assert_eq!(seatbelt.effort, None, "a container's runtime sends no effort");
        assert_eq!((seatbelt.reply_cap, seatbelt.n_ctx, seatbelt.prompt_tokens_counted), (None, None, None));
        assert_eq!(seatbelt.isolation.runtimes, here, "darkmux supplied them on the host");
        assert!(seatbelt.isolation.image_runtimes.is_empty(), "no image ran");
        assert_eq!(seatbelt.isolation.sandbox.as_deref(), Some("seatbelt"));
        assert_eq!(seatbelt.image_note, Some(darkmux_crew::contained_command::image_not_used_note("node:22", BackendKind::Seatbelt)));

        let docker = recorded(&loaded, false, Ok(BackendKind::Docker), &d, &route);
        assert!(docker.isolation.runtimes.is_empty(), "the image supplied them");
        assert_eq!(docker.isolation.image_runtimes, loaded.image_runtimes);
        assert_eq!(docker.image_note, None);

        let refused = recorded(&loaded, false, Err("refused".into()), &d, &route);
        assert!(refused.isolation.runtimes.is_empty() && refused.isolation.image_runtimes.is_empty());

        d.runtimes = [("node".to_string(), "26.13.1".to_string())].into();
        let declared = recorded(&loaded, false, Ok(BackendKind::Seatbelt), &d, &route);
        assert!(declared.isolation.default_runtimes.is_empty(), "a declared runtime is in `runtimes`");
        loaded.manifest.workload.runtimes.clear();
        let undeclared = recorded(&loaded, false, Ok(BackendKind::Seatbelt), &d, &route);
        assert_eq!(serde_json::json!(undeclared.isolation.default_runtimes), serde_json::json!({"model": {"node": ["26.13.1"]}}));
    }

    #[test]
    fn finishing_a_prompt_run_records_its_effort() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run1");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop","final_assistant":"hi"}"#.into(), stderr: String::new(), runtimes: Default::default(), recorded: None };
        let inputs = FinishInputs {
            loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1,
            reply_cap: None, n_ctx: None, prompt_tokens_counted: None, refused: &[], isolation: None,
        };
        let r = finish_recorded(&inputs, &d, Some("a note"), Some("low".into())).unwrap();
        assert!(r.ok);
        assert_eq!(RunManifest::read(&run_dir).unwrap().effort.as_deref(), Some("low"));
    }

    #[test]
    fn provider_metadata() {
        let p = PromptProvider;
        assert_eq!(p.id(), "prompt");
    }

    #[test]
    fn resolve_prompt_inline() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(spec_with_prompt("hi there"), tmp.path().to_path_buf());
        assert_eq!(resolve_prompt(&loaded).unwrap(), "hi there");
    }

    #[test]
    fn resolve_prompt_from_file() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("p.txt"), "from-file").unwrap();
        let mut spec = spec_with_prompt("");
        spec.prompt = None;
        spec.prompt_file = Some("p.txt".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(resolve_prompt(&loaded).unwrap(), "from-file");
    }

    #[test]
    fn resolve_prompt_missing_errors() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("");
        spec.prompt = None;
        spec.prompt_file = None;
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = resolve_prompt(&loaded).unwrap_err();
        assert!(err.to_string().contains("must define prompt"));
    }

    #[test]
    fn pick_role_from_manifest() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.role = Some("analyst".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(pick_role(&loaded), "analyst");
    }

    #[serial_test::serial]
    #[test]
    fn pick_role_default_code_reviewer() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        unsafe { env::remove_var("DARKMUX_DEFAULT_ROLE") };
        assert_eq!(pick_role(&loaded), "code-reviewer");
    }

    #[test]
    fn extract_reply_handles_internal_runtime_envelope() {
        let json = r#"{"result":"stop","final_assistant":"hello from internal runtime","metrics":{"wall_ms":2135}}"#;
        assert_eq!(extract_reply_text(json), "hello from internal runtime");
    }

    #[test]
    fn extract_reply_handles_top_level_reply() {
        let json = r#"{"reply":"plain reply"}"#;
        assert_eq!(extract_reply_text(json), "plain reply");
    }

    #[test]
    fn extract_reply_returns_raw_when_unparseable() {
        assert_eq!(extract_reply_text("not json"), "not json");
    }

    #[test]
    fn extract_reply_empty_input() {
        assert_eq!(extract_reply_text(""), "");
        assert_eq!(extract_reply_text("   "), "");
    }

    #[test]
    fn extract_reply_unknown_shape_returns_empty() {
        let json = r#"{"unrelated":"value"}"#;
        assert_eq!(extract_reply_text(json), "");
    }

    #[test]
    fn run_verify_checks_nothing_without_a_spec() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        assert!(run_verify(&loaded, "anything").is_none());
    }

    /// Why: #2982.
    #[test]
    fn verify_note_names_each_state() {
        let v = |passed| VerifyOutcome { passed, details: "d".into() };
        assert_eq!(verify_note(Some(&v(true))), "verify: ok: d");
        assert_eq!(verify_note(Some(&v(false))), "verify: fail: d");
        assert_eq!(verify_note(None), "verify: not checked: no verify spec");
    }

    #[test]
    fn run_verify_passes_when_keywords_present() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            must_contain: vec!["alpha".into(), "beta".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let v = run_verify(&loaded, "we have alpha and beta here").unwrap();
        assert!(v.passed);
    }

    /// A characterization, not a guard: every reply is lowercase, so any matcher passes it. Why: #2616.
    #[test]
    fn run_verify_stem_matching_still_works_for_a_spec_that_chooses_one() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            must_contain: vec!["activ".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        for reply in [
            "it activates a small fraction of its parameters",
            "the activated subset stays small",
            "this is a form of sparse activation",
            "only a few parameters are active per forward pass",
        ] {
            let v = run_verify(&loaded, reply).unwrap();
            assert!(v.passed, "expected {reply:?} to pass a stemmed \"activ\" check, got {v:?}");
        }
    }

    /// Why: #2616.
    #[test]
    fn run_verify_bare_keyword_rejects_wrong_answers_using_other_inflections() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            must_contain: vec!["active".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let wrong_answers = [
            "The difference comes from weight quantization, not parameter activation.",
            "The dense model activates fewer parameters per token than the MoE model.",
            "There is no observable difference between the two on Apple Silicon; both architectures activate the same number of parameters.",
        ];
        for reply in wrong_answers {
            let v = run_verify(&loaded, reply).unwrap();
            assert!(!v.passed, "expected a wrong answer to be REJECTED: {reply:?}, got {v:?}");
        }
    }

    /// Why: #2493.
    #[test]
    fn run_verify_keyword_match_is_case_insensitive_without_a_command() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            must_contain: vec!["active".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let v = run_verify(&loaded, "Active parameters differ between the two.").unwrap();
        assert!(v.passed, "expected a capitalized match to pass, got {v:?}");
    }

    /// Why: #2616.
    #[test]
    fn run_verify_command_spec_keyword_match_stays_case_sensitive() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            command: Some("true".into()),
            must_contain: vec!["OK".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let v = run_verify(&loaded, "I looked at the test file but never ran the suite.").unwrap();
        assert!(
            !v.passed,
            "a lowercase 'ok' inside 'looked' must not satisfy a command-spec's must_contain: {v:?}"
        );
    }

    /// Why: #2616.
    #[test]
    fn run_verify_command_spec_negative_keyword_does_not_false_fail_on_past_tense_prose() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            command: Some("true".into()),
            must_not_contain: vec!["FAILED".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let v = run_verify(&loaded, "The suite failed before my fix; it passes now.").unwrap();
        assert!(
            v.passed,
            "lowercase 'failed' narrating past tense must not trip a command-spec's must_not_contain: {v:?}"
        );
    }

    #[test]
    fn run_verify_fails_when_required_missing() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            must_contain: vec!["alpha".into(), "missing".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let v = run_verify(&loaded, "alpha here only").unwrap();
        assert!(!v.passed);
        assert!(v.details.contains("missing"));
    }

    #[test]
    fn run_verify_fails_when_disallowed_present() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            must_not_contain: vec!["forbidden".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let v = run_verify(&loaded, "this contains forbidden text").unwrap();
        assert!(!v.passed);
        assert!(v.details.contains("disallowed"));
    }

    #[test]
    fn run_verify_fails_with_both_classes_of_error() {
        let tmp = TempDir::new().unwrap();
        let mut spec = spec_with_prompt("x");
        spec.verify = Some(VerifySpec {
            must_contain: vec!["alpha".into()],
            must_not_contain: vec!["bad".into()],
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let v = run_verify(&loaded, "this has bad words but no required marker").unwrap();
        assert!(!v.passed);
        assert!(v.details.contains("missing"));
        assert!(v.details.contains("disallowed"));
    }

    #[test]
    fn setup_creates_run_dir() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let loaded = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        PromptProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap();
        assert!(run_dir.exists());
    }

    #[test]
    fn inspect_handles_missing_files_gracefully() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("empty-run");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        let report = PromptProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.workload_id, "t");
        assert_eq!(report.run_id, "empty-run");
        assert_eq!(report.turns, 1);
        assert_eq!(report.compactions, 0);
    }

    #[test]
    fn inspect_uses_run_id_from_manifest() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("dir-name-differs");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version":2,"run_id":"the-canonical-id","workload":"t","provider":"prompt","profile":"deep","duration_ms":42,"ok":true,"session_id":"darkmux-prompt-t-1"}"#,
        )
        .unwrap();
        let loaded = make_loaded(spec_with_prompt("x"), tmp.path().to_path_buf());
        let report = PromptProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.run_id, "the-canonical-id");
        assert_eq!(report.workload_id, "t");
        assert_eq!(report.walltime_ms, 42);
    }

    /// Why: #3351.
    #[test]
    fn a_refusal_manifest_fills_only_what_is_missing() {
        let tmp = TempDir::new().unwrap();
        let refused = [crate::providers::coding_task::RefusedArtifact { file: "trajectory.jsonl".into(), reason: "a symlink".into() }];
        let fresh = tmp.path().join("run-7");
        std::fs::create_dir_all(&fresh).unwrap();
        write_refusal_manifest(&fresh, "w", &[]).unwrap();
        assert!(!fresh.join("manifest.json").exists());
        write_refusal_manifest(&fresh, "w", &refused).unwrap();
        let m = RunManifest::read(&fresh).unwrap();
        assert_eq!((m.workload.as_deref(), m.provider.as_deref(), m.run_id.as_deref(), m.ok), (Some("w"), Some("prompt"), Some("run-7"), Some(false)));
        assert_eq!(m.schema_version, Some(6));
        assert_eq!(m.refused_artifacts.as_ref().map(Vec::len), Some(1));

        let kept = tmp.path().join("run-8");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("manifest.json"), r#"{"workload": "x", "provider": "p", "run_id": "r", "ok": true, "schema_version": 8, "manifest_schema_version": "1.0"}"#).unwrap();
        write_refusal_manifest(&kept, "w", &refused).unwrap();
        let m = RunManifest::read(&kept).unwrap();
        assert_eq!((m.workload.as_deref(), m.provider.as_deref(), m.run_id.as_deref(), m.ok), (Some("x"), Some("p"), Some("r"), Some(true)));
        assert_eq!((m.schema_version, m.manifest_schema_version.as_deref()), (Some(8), Some("1.0")));
    }
}
