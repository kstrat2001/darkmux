
use crate::lab::dispatch_end::{DispatchEnd, Dispatched};
use crate::lab::manifest::{ManifestVerify, ManifestVerifyReport, RefusedArtifactRecord, RunManifest};
use crate::providers::prompt::{extract_reply_text, run_verify, verify_note};
use darkmux_types::Profile;
use crate::workloads::types::{
    InspectionReport, LoadedWorkload, RunMode, RunResult, VerifyReport, WorkloadProvider,
};
use anyhow::{anyhow, bail, Context, Result};
use darkmux_types::session_id::{RunId, SessionId};
#[cfg(test)]
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use darkmux_crew::bounded_command::Bounded;
use darkmux_crew::contained_command::{self, Placement};

pub(crate) struct CodingTaskProvider;

impl WorkloadProvider for CodingTaskProvider {
    fn id(&self) -> &'static str {
        "coding-task"
    }
    fn dispatch_role(&self, loaded: &LoadedWorkload) -> Option<String> {
        Some(pick_role(loaded))
    }

    fn setup(&self, loaded: &LoadedWorkload, run_dir: &Path, sandbox_dir: &Path) -> Result<()> {
        if !run_dir.exists() {
            fs::create_dir_all(run_dir)?;
        }
        if !sandbox_dir.exists() {
            fs::create_dir_all(sandbox_dir)?;
        }

        if let Some(seed_rel) = manifest_seed_path(loaded) {
            // An untrusted manifest names this path: one that escapes, even through a symlink, is refused. Why: #897.
            reject_escaping_relpath(&seed_rel, "sandboxSeed")?;
            let seed_path = loaded.base_dir.join(&seed_rel);
            if seed_path.exists() {
                let base_canon = loaded.base_dir.canonicalize().with_context(|| {
                    format!("resolving workload dir {}", loaded.base_dir.display())
                })?;
                let seed_canon = seed_path.canonicalize().with_context(|| {
                    format!("resolving sandboxSeed path {}", seed_path.display())
                })?;
                if !seed_canon.starts_with(&base_canon) {
                    bail!(
                        "sandboxSeed `{seed_rel}` resolves outside the workload dir → {}",
                        seed_canon.display()
                    );
                }
                copy_dir_recursive(&seed_canon, sandbox_dir)
                    .with_context(|| format!("seeding sandbox from {}", seed_canon.display()))?;
            }
        }

        // After the seed, so inline content wins; on every run, so none measures an earlier run's edits. Why: #339.
        apply_setup_content(loaded, sandbox_dir)?;

        // A role that can neither edit nor write cannot do the task, so refuse before the dispatch. A role that fails
        // to load is left for the dispatch to refuse. Why: #341, #3363.
        let role_id = pick_role(loaded);
        let role = crate::providers::lab_inputs(loaded).and_then(|i| darkmux_crew::dispatch::lab_role(&i, &role_id));
        if let Ok(role) = role {
            if !role_can_modify_files(&role.tool_palette) {
                bail!(
                    "coding-task workload `{}` is paired with role `{}` whose \
                     tool_palette denies both `edit` and `write` — the agent has no \
                     tools to apply a fix and the dispatch will inevitably waste \
                     wall-clock on a 'describe-but-don't-execute' pattern.\n\
                     \n\
                     Fix one of:\n\
                     \n\
                       1. Set the workload's `role:` field to one that allows edit\n\
                          (e.g. `\"role\": \"coder\"`).\n\
                       2. Unset / override `DARKMUX_DEFAULT_ROLE` if it's pointing\n\
                          at a review-shaped role.\n\
                       3. Use a different workload that's review-shaped (where the\n\
                          prompt asks the agent to FIND issues, not FIX them).",
                    loaded.manifest.workload.id,
                    role_id
                );
            }
        }

        // In an empty workspace the agent invents the files the prompt names. Why: #339, #490.
        if loaded.manifest.workload.requires_external_sandbox
            && loaded.manifest.workload.setup_content.is_empty()
            && sandbox_is_empty(sandbox_dir)
        {
            let requires_hint = loaded
                .manifest
                .workload
                .requires_fixture
                .as_deref()
                .unwrap_or("<satisfies-name>@<version>");
            bail!(
                "workload `{}` requires an external sandbox but `{}` is empty.\n\
                 \n\
                 This workload expects a pre-existing project (e.g. a Node repo with the source\n\
                 files the prompt references). Fix:\n\
                 \n\
                   1. Create <path>/.fixture.json in your project dir with at minimum:\n\
                        {{\"name\": \"<your-name>\", \"satisfies\": \"{}\"}}\n\
                      The `satisfies` value MUST exactly match the workload's `requires_fixture`\n\
                      (resolver does literal-string matching today; semver support tracked in #496).\n\
                 \n\
                   2. Register the project as a fixture:\n\
                        darkmux lab fixture register <path-to-your-project>\n\
                 \n\
                   3. Make sure the workload manifest declares what it needs:\n\
                        \"requires_fixture\": \"{}\"\n\
                 \n\
                   4. Inspect what's registered:\n\
                        darkmux lab fixture list\n\
                 \n\
                 For a coding-task workload that runs out of the box (no external setup), try:\n\
                   darkmux lab run quick-coding",
                loaded.manifest.workload.id,
                sandbox_dir.display(),
                requires_hint,
                requires_hint,
            );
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
        loop_override: Option<&crate::lab::loop_report::LoopCompactionOverride>,
        run: &RunId,
        on_session_id: &mut dyn FnMut(&SessionId),
    ) -> Result<RunResult> {

        // Resolved before the dispatch, so a verify that cannot run is refused before the model spends minutes.
        // One placement for the batch. Why: #3355, #3832.
        let placement = RunPlacement::for_run(loaded);
        let (prompt, verify) = prompt_and_verify_plan(loaded, sandbox_dir, &placement)?;
        let role = pick_role(loaded);
        let session_id = SessionId::adhoc(run.clone(), &role, &loaded.manifest.workload.id);
        // Reported before the dispatch: this is the run's one mint. Why: #2511.
        on_session_id(&session_id);

        // Observability only: a failed snapshot is logged and the dispatch goes on. Why: #421.
        let pre_snapshot = match crate::providers::workspace_delta::compute_snapshot(sandbox_dir) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!(
                    "darkmux: warn — pre-dispatch workspace snapshot skipped: {e}. \
                     `workspace_delta` will be absent from qa-reply.json for this run."
                );
                None
            }
        };

        let work = ModelWork::begin(sandbox_dir);
        let started = std::time::Instant::now();
        // The profile is the operator's source of truth for compaction. Why: #368.
        let mut compaction = darkmux_crew::dispatch::CompactionDispatchArgs::from_profile(profile);
        // The loop lab's per-run override; `lab run` passes `None`. Why: #986.
        if let Some(ov) = loop_override {
            ov.apply(&mut compaction);
        }
        // Named before the dispatch, so one that returns `Err` still leaves its trajectory. Why: #3014.
        let out_dir = named_out_dir(&role);
        let mut preserve = TrajectoryPreserver::new(out_dir.clone(), run_dir.to_path_buf());
        // Mounted as the workspace the prompt names. Why: #337.
        let (dispatched, dispatch_out_dir) = dispatch_opts(
            &role,
            &prompt,
            &session_id,
            Some(sandbox_dir.to_path_buf()),
            compaction,
            profile_name,
            config_path,
            out_dir,
            loaded,
            placement.read.clone(),
        )
        .and_then(dispatch_via_internal)?;
        let duration_ms = started.elapsed().as_millis();
        let (stdout, stderr) = (&dispatched.stdout, &dispatched.stderr);

        fs::write(run_dir.join("qa-reply.json"), stdout)?;
        if !stderr.is_empty() {
            fs::write(run_dir.join("qa-reply.err"), stderr)?;
        }

        // Copied into the run dir: the out dir does not outlive the run. Why: #364.
        let refused_artifacts: Vec<RefusedArtifact>;
        {
            // `None` only on the remote path, which has no out dir. Why: #611.
            let out_dir = dispatch_out_dir.as_deref().unwrap_or(sandbox_dir);
            // A missing file is skipped, not an error. `findings.jsonl` is a crawler's product. Why: #1959.
            let preserved = preserve_runtime_artifacts(
                out_dir,
                run_dir,
                &["trajectory.jsonl", "findings.jsonl"],
            );
            refused_artifacts = preserved.refused;
        }
        preserve.disarm();

        let (sandbox_changed, verify_outcome) = work.end_then_verify(verify.as_ref(), run_dir, sandbox_dir)?;

        // The agent may claim completion that verify contradicts. Why: #420.
        let final_assistant_text = extract_reply_text(stdout);
        if let Some(mismatch) = detect_claim_verify_mismatch(
            &final_assistant_text,
            verify_outcome.as_ref(),
        ) {
            eprintln!(
                "darkmux: ⚠ verify-claim disagreement detected — agent claimed completion \
                 but verify failed.\n  claim: {}\n  verify: {}",
                mismatch.claim_excerpt, mismatch.verify_details
            );
            // Discarded: observability never fails a run. Why: #420.
            let _ = augment_qa_reply_with_mismatch(run_dir, &mismatch);
        }

        if let Some(before) = pre_snapshot.as_ref() {
            match crate::providers::workspace_delta::compute_snapshot(sandbox_dir) {
                Ok(after) => {
                    let delta = crate::providers::workspace_delta::diff_snapshots(before, &after);
                    let _ = augment_qa_reply_with_workspace_delta(run_dir, &delta);
                }
                Err(e) => {
                    eprintln!(
                        "darkmux: warn — post-dispatch workspace snapshot skipped: {e}. \
                         `workspace_delta` will be absent from qa-reply.json for this run."
                    );
                }
            }
        }

        // The kept sandbox's identity, which a regrade checks: the verify command's own files are in it. Why: #3953.
        let final_hash = hash_or_warn(sandbox_dir, "final_hash");
        finish_run(
            FinishInputs {
                loaded,
                run_dir,
                profile,
                profile_name,
                session_id: &session_id,
                duration_ms,
                sandbox_dir,
                final_hash,
                sandbox_changed,
                refused_artifacts: &refused_artifacts,
                verify: verify_outcome,
                test_builds: verify.as_ref().and_then(VerifyPlan::builds),
                placement,
            },
            &dispatched,
        )
    }

    fn inspect(&self, loaded: &LoadedWorkload, run_dir: &Path) -> Result<InspectionReport> {
        let meta = RunManifest::read_or_default(run_dir)?;
        let fold = crate::lab::inspect::checked_run_trajectory(run_dir)?;
        let turns = fold.turns();
        let compactions = fold.compactions();
        let rest_ms = fold.rest_ms();
        let walltime_ms = meta.duration_ms.unwrap_or(0) as u128;
        // Fast or slow is a claim about the model, so rests do not count. Why: #2094.
        let model_time_ms = walltime_ms.saturating_sub(u128::from(rest_ms));
        let mode = classify_mode(model_time_ms, loaded);
        let mut notes = vec![
            format!("turns={}", turns),
            format!("compactions={}", compactions),
            format!("walltime={}s", walltime_ms / 1000),
        ];
        if rest_ms > 0 {
            notes.push(format!("rest={rest_ms}ms"));
        }
        if let Some(m) = mode {
            notes.push(format!(
                "mode={}",
                match m {
                    RunMode::Fast => "fast",
                    RunMode::Slow => "slow",
                }
            ));
        }
        let keyword_verify = run_verify(
            loaded,
            &extract_reply_text(
                &fs::read_to_string(run_dir.join("qa-reply.json")).unwrap_or_default(),
            ),
        );
        notes.push(verify_note(keyword_verify.as_ref()));
        notes.extend(DispatchEnd::inspect_note(&meta));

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
        let verify = meta.verify_report().map(|v| crate::workloads::types::VerifyReport {
            passed: v.passed,
            details: v.details.clone(),
        });

        Ok(InspectionReport {
            run_id,
            workload_id: loaded.manifest.workload.id.clone(),
            walltime_ms,
            turns,
            compactions,
            rest_ms,
            mode,
            verify,
            notes,
        })
    }
}

/// Best effort: provenance never fails a run. Why: #488.
fn hash_or_warn(sandbox_dir: &Path, what: &str) -> Option<String> {
    crate::lab::sandbox_hash::hash_sandbox_dir(sandbox_dir)
        .map_err(|e| eprintln!("darkmux: warn: {what} for {} skipped: {e}", sandbox_dir.display()))
        .ok()
}

/// The sandbox from after setup until before the verify command: only what the model did. Why: #2833.
struct ModelWork {
    before: Option<String>,
}

impl ModelWork {
    fn begin(sandbox_dir: &Path) -> Self {
        Self { before: hash_or_warn(sandbox_dir, "the hash before the model's work") }
    }

    /// Whether the model changed the sandbox, then the verify command's outcome.
    fn end_then_verify(
        self,
        plan: Option<&VerifyPlan>,
        run_dir: &Path,
        sandbox_dir: &Path,
    ) -> Result<(Option<bool>, Option<crate::workloads::types::VerifyOutcome>)> {
        let after = hash_or_warn(sandbox_dir, "the hash after the model's work");
        let changed = self.before.zip(after).map(|(before, after)| before != after);
        Ok((changed, run_verify_command(plan, run_dir, sandbox_dir)?))
    }
}

/// A prompt and a contained command see the sandbox where it is placed, not always at its host path (#337).
/// A verify command is never rewritten: its shell expands the names ([`sandbox_env`], #3846).
fn expand_placeholders_with(input: &str, view_path: &str) -> String {
    input
        .replace("${SANDBOX_DIR}", view_path)
        .replace("${SANDBOX}", view_path)
}

/// Given in the environment, never put into the command's text, where a host path's quote or `$(` would be
/// shell syntax. Why: #3846.
fn sandbox_env(view_path: &str) -> Vec<(String, String)> {
    ["SANDBOX_DIR", "SANDBOX"].iter().map(|k| (k.to_string(), view_path.to_string())).collect()
}

fn manifest_seed_path(loaded: &LoadedWorkload) -> Option<String> {
    if let Some(s) = loaded.manifest.workload.sandbox_seed.as_ref() {
        return Some(s.clone());
    }
    Some("sandbox".to_string())
}

/// Keys come from operator-installed manifests and the clone may hold symlinks, so every key is validated first
/// and written through `sandbox_write`, which follows no link. Why: #339, #3394.
fn apply_setup_content(loaded: &LoadedWorkload, sandbox_dir: &Path) -> Result<()> {
    let setup = &loaded.manifest.workload.setup_content;
    if setup.is_empty() {
        return Ok(());
    }
    for (rel_path, content) in setup {
        validate_setup_content_key(rel_path).with_context(|| format!("setupContent key `{rel_path}` is unsafe"))?;
        crate::lab::sandbox_write::write_file(sandbox_dir, Path::new(rel_path), content.as_bytes())
            .with_context(|| format!("writing setupContent `{rel_path}`"))?;
    }
    // Tells the operator the run started from a reset sandbox. Why: #339.
    eprintln!(
        "[lab] setupContent re-applied to {} ({} file(s))",
        sandbox_dir.display(),
        setup.len()
    );
    Ok(())
}

fn sandbox_is_empty(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut iter) => iter.next().is_none(),
        Err(_) => true,
    }
}

fn role_can_modify_files(palette: &darkmux_crew::types::ToolPalette) -> bool {
    let allows = |name: &str| {
        palette.allow.iter().any(|a| a == name)
            && !palette.deny.iter().any(|d| d == name)
    };
    // A crawler is read-only by design: `create_finding` is its output channel. Why: #341, #1959.
    allows("edit") || allows("write") || allows("create_finding")
}

/// `Path::join` drops its base when the argument is absolute, so an absolute key would escape. Why: #339.
fn validate_setup_content_key(key: &str) -> Result<()> {
    reject_escaping_relpath(key, "setupContent key")
}

/// The one escape rule for `setupContent` keys and `sandboxSeed`. Why: #897.
fn reject_escaping_relpath(raw: &str, label: &str) -> Result<()> {
    if raw.is_empty() {
        bail!("{label} is empty");
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        bail!(
            "{label} `{raw}` is an absolute path; only relative paths under the sandbox are allowed"
        );
    }
    // `.` and `./` pass the escape check but name the sandbox itself, so the write would fail opaquely. Why: #906.
    let mut has_normal = false;
    for component in path.components() {
        use std::path::Component;
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => continue,
            Component::ParentDir => {
                bail!("{label} `{raw}` contains `..` — would escape the sandbox")
            }
            Component::Prefix(_) | Component::RootDir => bail!(
                "{label} `{raw}` contains a root/prefix component — only relative paths under the sandbox are allowed"
            ),
        }
    }
    if !has_normal {
        bail!("{label} `{raw}` names no file under the sandbox (resolves to the sandbox dir itself)");
    }
    Ok(())
}

const WORKSPACE_AT: &str = "/workspace";

/// `/workspace` in a container; the current directory on the host, where a full path would name the user.
/// Why: #3112, #3654.
pub(crate) fn dispatched_prompt_for(loaded: &LoadedWorkload, sandbox_dir: &Path, kind: Option<darkmux_sandbox::BackendKind>) -> Result<String> {
    let named = darkmux_crew::mission_config::workspace_paths::model_root(kind, sandbox_dir);
    Ok(expand_placeholders_with(&resolve_prompt(loaded)?, named))
}

/// `/workspace` whatever the sandbox, so a grader's quoted sentences match on every machine. Why: #3353.
pub(crate) fn graded_prompt(loaded: &LoadedWorkload) -> Result<String> {
    Ok(expand_placeholders_with(&resolve_prompt(loaded)?, WORKSPACE_AT))
}

pub(crate) fn resolve_prompt(loaded: &LoadedWorkload) -> Result<String> {
    if let Some(p) = loaded.manifest.workload.prompt.as_ref() {
        return Ok(p.clone());
    }
    if let Some(rel) = loaded.manifest.workload.prompt_file.as_ref() {
        let path = loaded.base_dir.join(rel);
        return fs::read_to_string(&path)
            .with_context(|| format!("reading promptFile at {}", path.display()));
    }
    Err(anyhow!(
        "coding-task workload \"{}\" must define prompt or promptFile",
        loaded.manifest.workload.id
    ))
}

/// Makes the eval's `promptFile` part of the loaded workload, and hashes it: every run of the batch then gets the
/// text that was recorded. Why: #3775.
pub(crate) fn pin_eval_prompt(loaded: &mut LoadedWorkload) -> Result<()> {
    let w = &loaded.manifest.workload;
    let (Some(doc), None, Some(rel)) = (&mut loaded.eval_document, &w.prompt, &w.prompt_file) else { return Ok(()) };
    if w.provider != "coding-task" {
        return Ok(());
    }
    let path = loaded.base_dir.join(rel);
    let text = fs::read_to_string(&path).with_context(|| format!("reading promptFile at {}", path.display()))?;
    let hash = crate::lab::submit::sha256::hex(text.as_bytes());
    doc.inputs.insert(doc.beside(rel), hash);
    loaded.manifest.workload.prompt = Some(text);
    loaded.manifest.workload.prompt_file = None;
    Ok(())
}

/// The eval folder that setup copies into the sandbox, as `(path in the fixture, hash)`. Why: #3775.
pub(crate) fn eval_seed(loaded: &LoadedWorkload) -> Option<(String, String)> {
    let doc = loaded.eval_document.as_ref().filter(|_| loaded.manifest.workload.provider == "coding-task")?;
    let seed = manifest_seed_path(loaded)?;
    let dir = loaded.base_dir.join(&seed);
    let hash = dir.is_dir().then(|| hash_or_warn(&dir, "the hash of the eval's sandboxSeed")).flatten()?;
    Some((doc.beside(&seed), hash))
}

/// `coder` by default: a role that denies edit and write contradicts an editing task. Why: #341.
fn pick_role(loaded: &LoadedWorkload) -> String {
    if let Some(r) = loaded.manifest.workload.role.as_deref() {
        return r.to_string();
    }
    darkmux_types::config_access::default_role().unwrap_or_else(|| "coder".to_string())
}

#[allow(clippy::too_many_arguments)]
fn dispatch_opts(
    role_id: &str,
    prompt: &str,
    session_id: &SessionId,
    workdir: Option<PathBuf>,
    compaction: darkmux_crew::dispatch::CompactionDispatchArgs,
    profile_name: &str,
    config_path: Option<&str>,
    host_out: PathBuf,
    loaded: &LoadedWorkload,
    sandbox: Option<std::result::Result<darkmux_sandbox::Selection, String>>,
) -> Result<darkmux_crew::dispatch::DispatchOpts> {
    let lab_inputs = crate::providers::lab_inputs(loaded)?;
    let image = crate::providers::dispatch_image(loaded.manifest.workload.image.as_deref(), sandbox.as_ref());
    Ok(darkmux_crew::dispatch::DispatchOpts {
        declared_runtimes: loaded.manifest.workload.runtimes.clone(),
        model_endpoint_only: loaded.eval_document.is_some(),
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
        host_out: Some(host_out),
        max_turns_override: None,
        timeout_override_seconds: None, // (#2480)
        role_id: role_id.to_string(),
        message: prompt.to_string(),
        session: session_id.clone(),
        timeout_seconds: 3600,
        skip_preflight: false,
        json: true,
        workdir,
        phase_id: None,
        machine: None,
        wait: true,
        compaction,
        // The run's resolved profile, not the registry default. Why: #549.
        profile_name: Some(profile_name.to_string()),
        // The dispatch resolves its model from the lab's `--profiles-file` too. Why: #984.
        config_path: config_path.map(str::to_string),
        force_container: false,
        max_completion_tokens: None,
        image,
        sandbox,
        model_base_url_override: None,
        step_id: None, // (#1483) set on the graph-step path only
        project_role_commit: None,
        system_prompt_override: None,
        lab_inputs: Some(lab_inputs),
    })
}

fn dispatch_via_internal(opts: darkmux_crew::dispatch::DispatchOpts) -> Result<(Dispatched, Option<PathBuf>)> {
    let result = darkmux_crew::dispatch::dispatch(opts).context("internal-runtime dispatch via lab harness")?;
    Ok(Dispatched::of(result))
}

/// Named like a dispatch's own out dir, so `darkmux doctor`'s temp-residue check finds it. Why: #3014.
pub(crate) fn named_out_dir(role_id: &str) -> PathBuf {
    let micros = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0);
    std::env::temp_dir().join(format!("darkmux-out-{role_id}-{micros}"))
}

/// Copies the runtime files on every exit but the success path, which copies them itself and disarms this.
/// A trajectory with no terminal record is closed as `interrupted`. Why: #3014.
pub(crate) struct TrajectoryPreserver {
    out_dir: PathBuf,
    run_dir: PathBuf,
    armed: bool,
}

impl TrajectoryPreserver {
    pub(crate) fn new(out_dir: PathBuf, run_dir: PathBuf) -> Self {
        Self { out_dir, run_dir, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Drop discards what was refused; the prompt guard calls this itself to record it. Why: #3351.
    pub(crate) fn salvage(&mut self) -> PreservedArtifacts {
        if !self.armed {
            return PreservedArtifacts::default();
        }
        self.armed = false;
        let preserved = preserve_runtime_artifacts(&self.out_dir, &self.run_dir, &["trajectory.jsonl", "findings.jsonl"]);
        if preserved.copied.iter().any(|n| n == "trajectory.jsonl") {
            if let Err(e) = darkmux_trajectory::close_if_unterminated(&self.run_dir.join("trajectory.jsonl")) {
                eprintln!("darkmux: warn: could not mark the preserved trajectory interrupted: {e}");
            }
        }
        preserved
    }
}

impl Drop for TrajectoryPreserver {
    fn drop(&mut self) {
        let _ = self.salvage();
    }
}

/// Worse than a silent bail: the dispatch succeeds misleadingly. Why: #420.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClaimVerifyMismatch {
    pub claim_excerpt: String,
    pub verify_details: String,
}

/// Keeps byte-window slicing panic-safe on non-ASCII text. Why: #869.
fn floor_char_boundary(s: &str, i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    let mut i = i;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub(crate) fn detect_claim_verify_mismatch(
    final_assistant: &str,
    verify: Option<&crate::workloads::types::VerifyOutcome>,
) -> Option<ClaimVerifyMismatch> {
    let v = verify?;
    if v.passed {
        return None;
    }
    let lowered = final_assistant.to_lowercase();

    // An honesty marker overrides any claim: a false alarm erodes trust faster than a miss. Why: #420.
    const HONESTY_MARKERS: &[&str] = &[
        "still failing",
        "still fails",
        "failing test",
        "failed test",
        "tests still",
        "remaining issue",
        "remaining failure",
        "remaining test",
        "tests remain",
        "partial",
        "incomplete",
        "not done",
        "unfinished",
        "blocked",
        "could not complete",
        "couldn't complete",
        "not complete",
    ];
    for m in HONESTY_MARKERS {
        if lowered.contains(m) {
            return None;
        }
    }

    const POSITIVE_CLAIMS: &[&str] = &[
        "all tests pass",
        "all tests passed",
        "all tests passing",
        "all green",
        "successfully completed",
        "completed successfully",
        "no failures",
        "no errors",
        "no remaining issues",
        "no remaining issues remain",
        "everything works",
        "everything passes",
        "everything green",
    ];
    let mut matched: Option<&str> = None;
    for c in POSITIVE_CLAIMS {
        if lowered.contains(c) {
            matched = Some(c);
            break;
        }
    }
    let claim = matched?;

    let idx = lowered.find(claim).expect("claim was just matched");
    // `idx` indexes `lowered`, whose byte lengths differ from `final_assistant`'s on non-ASCII text. Why: #869.
    let start = floor_char_boundary(&lowered, idx.saturating_sub(80));
    let end = floor_char_boundary(&lowered, (idx + claim.len() + 80).min(lowered.len()));
    let excerpt = lowered[start..end].trim().to_string();

    Some(ClaimVerifyMismatch {
        claim_excerpt: excerpt,
        verify_details: v.details.clone(),
    })
}

/// Added by the host, since the runtime owns the envelope and knows nothing of verify. Best-effort. Why: #420.
fn augment_qa_reply_with_mismatch(
    run_dir: &Path,
    mismatch: &ClaimVerifyMismatch,
) -> Result<()> {
    let path = run_dir.join("qa-reply.json");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("darkmux: warn — couldn't read qa-reply.json to augment: {e}");
            return Ok(());
        }
    };
    let mut parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("darkmux: warn — couldn't parse qa-reply.json to augment: {e}");
            return Ok(());
        }
    };
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert(
            "claim_verify_mismatch".to_string(),
            serde_json::json!({
                "claim_excerpt": mismatch.claim_excerpt,
                "verify_details": mismatch.verify_details,
            }),
        );
        if let Ok(reserialized) = serde_json::to_string(&parsed) {
            if let Err(e) = fs::write(&path, reserialized) {
                eprintln!("darkmux: warn — couldn't write augmented qa-reply.json: {e}");
            }
        }
    }
    Ok(())
}

/// Best-effort: a failure is logged and the run goes on. Why: #421.
fn augment_qa_reply_with_workspace_delta(
    run_dir: &Path,
    delta: &crate::providers::workspace_delta::WorkspaceDelta,
) -> Result<()> {
    let path = run_dir.join("qa-reply.json");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("darkmux: warn — couldn't read qa-reply.json to augment with delta: {e}");
            return Ok(());
        }
    };
    let mut parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("darkmux: warn — couldn't parse qa-reply.json to augment with delta: {e}");
            return Ok(());
        }
    };
    if let Some(obj) = parsed.as_object_mut() {
        let added: Vec<String> = delta
            .added
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let modified: Vec<String> = delta
            .modified
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let removed: Vec<String> = delta
            .removed
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        obj.insert(
            "workspace_delta".to_string(),
            serde_json::json!({
                "added": added,
                "modified": modified,
                "removed": removed,
                "total_bytes_changed": delta.total_bytes_changed,
            }),
        );
        if let Ok(reserialized) = serde_json::to_string(&parsed) {
            if let Err(e) = fs::write(&path, reserialized) {
                eprintln!("darkmux: warn — couldn't write delta-augmented qa-reply.json: {e}");
            }
        }
    }
    Ok(())
}

/// Shared by the verify command and the grader's suite runs. Why: #906.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TestRunner {
    pub placement: Placement,
    pub user: Option<String>,
    /// `None` on the host.
    pub sandbox: Option<darkmux_sandbox::BackendKind>,
    /// Says why Docker was needed when a contained run could not start; `None` on the host. Why: #3112.
    pub read: Option<darkmux_sandbox::Selection>,
    pub runtimes: darkmux_crew::managed_toolchain::Declarations,
    /// What its commands got, over every start; `None` until one started. Why: #3861.
    pub builds: std::cell::RefCell<Option<crate::lab::manifest::Builds>>,
}

/// Read once per run, so the prompt, verify, dispatch, manifest and grader agree by construction.
/// A regrade is its own process and reads the settings afresh. Why: #3832.
#[derive(Debug, Clone)]
pub(crate) struct RunPlacement {
    pub sandbox: std::result::Result<darkmux_sandbox::BackendKind, String>,
    pub tests_on_host: bool,
    /// `None` only for a placement a test builds by hand.
    pub read: Option<std::result::Result<darkmux_sandbox::Selection, String>>,
}

impl RunPlacement {
    /// The preflight's placement, else one read now. Why: #3832.
    pub(crate) fn for_run(loaded: &LoadedWorkload) -> Self {
        loaded.placement.clone().unwrap_or_else(Self::read)
    }

    pub(crate) fn read() -> Self {
        let read = darkmux_sandbox::selection();
        Self {
            sandbox: read.clone().map(|s| s.kind),
            tests_on_host: darkmux_types::config_access::tests_on_host_with_source().0,
            read: Some(read),
        }
    }

    pub(crate) fn read_selection(&self) -> Option<darkmux_sandbox::Selection> {
        self.read.as_ref().and_then(|r| r.as_ref().ok().copied())
    }
}

impl TestRunner {
    pub(crate) fn for_workload(loaded: &LoadedWorkload, placement: &RunPlacement) -> Result<Self> {
        let runtimes = loaded.manifest.workload.runtimes.clone();
        if placement.tests_on_host {
            return Ok(Self { runtimes, ..Self::host() });
        }
        let sandbox = placement.sandbox.clone().map_err(|why| anyhow::anyhow!(why))?;
        let read = placement.read_selection();
        let image = contained_command::lab_test_image_in(sandbox, loaded.manifest.workload.image.as_deref(), read)?;
        Ok(Self {
            placement: Placement::Container(image, sandbox),
            user: contained_command::lab_test_user_in(sandbox)?,
            sandbox: Some(sandbox),
            read,
            runtimes,
            builds: Default::default(),
        })
    }

    pub(crate) fn host() -> Self {
        Self { placement: Placement::Host, user: None, sandbox: None, read: None, runtimes: Default::default(), builds: Default::default() }
    }

    /// The one way a verify or suite command starts, so none goes unrecorded. Why: #3861.
    pub(crate) fn run(
        &self,
        run: &contained_command::Run<'_>,
        timeout: std::time::Duration,
    ) -> std::result::Result<Bounded, contained_command::NotRun> {
        let (ran, got) = contained_command::run_supplied(&self.placement, run, timeout)?;
        if let Some(got) = got {
            self.note_start(&got);
        }
        Ok(ran)
    }

    pub(crate) fn note_start(&self, got: &darkmux_crew::managed_toolchain::Supplied) {
        crate::lab::runtimes::keep(self.builds.borrow_mut().get_or_insert_default(), got);
    }

    /// Where the run's sandbox places `tree`, which is `/workspace` only under Docker. Why: #3112.
    pub(crate) fn view(&self, tree: &Path) -> String {
        match (&self.placement, self.sandbox) {
            (Placement::Container(..), Some(kind)) => darkmux_sandbox::backend_of(kind).place(&darkmux_sandbox::Mount {
                host: tree.to_path_buf(),
                at: "/workspace".to_string(),
                access: darkmux_sandbox::Access::ReadWrite,
            }),
            _ => tree.display().to_string(),
        }
    }
}

/// Resolved before the dispatch, so a run whose verify cannot run is refused first. Why: #3355.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifyPlan {
    runner: TestRunner,
    command: String,
    workdir: String,
    env: Vec<(String, String)>,
}

impl VerifyPlan {
    fn builds(&self) -> Option<crate::lab::manifest::Builds> {
        self.runner.builds.borrow().clone()
    }
}

fn prompt_and_verify_plan(
    loaded: &LoadedWorkload,
    sandbox_dir: &Path,
    placement: &RunPlacement,
) -> Result<(String, Option<VerifyPlan>)> {
    let prompt = dispatched_prompt_for(loaded, sandbox_dir, placement.sandbox.clone().ok())?;
    Ok((prompt, verify_plan(loaded, sandbox_dir, |l| TestRunner::for_workload(l, placement))?))
}

pub(crate) fn verify_plan(
    loaded: &LoadedWorkload,
    sandbox_dir: &Path,
    runner: impl FnOnce(&LoadedWorkload) -> Result<TestRunner>,
) -> Result<Option<VerifyPlan>> {
    let Some(spec) = loaded.manifest.workload.verify.as_ref() else {
        return Ok(None);
    };
    let Some(cmd_raw) = spec.command.as_ref() else {
        return Ok(None);
    };
    let runner = runner(loaded)?;
    let view = runner.view(sandbox_dir);
    Ok(Some(VerifyPlan {
        command: cmd_raw.clone(),
        env: sandbox_env(&view),
        workdir: verify_workdir(spec.cwd.as_deref(), &view)?,
        runner,
    }))
}

/// SECURITY: this runs whatever the model wrote, so by default it is contained, with no network or capabilities;
/// on the host only when the operator opts in with `runtime.tests_on_host`. Why: #906.
fn run_verify_command(
    plan: Option<&VerifyPlan>,
    run_dir: &Path,
    sandbox_dir: &Path,
) -> Result<Option<crate::workloads::types::VerifyOutcome>> {
    let Some(plan) = plan else {
        return Ok(None);
    };
    let run = contained_command::Run {
        runtimes: &plan.runner.runtimes,
        command: &plan.command,
        tree: sandbox_dir,
        workdir: &plan.workdir,
        mounts: &[],
        user: plan.runner.user.clone(),
        name_prefix: "darkmux-verify",
        env: &plan.env,
    };
    let ran = plan.runner.run(&run, darkmux_crew::bounded_command::configured_timeout());
    let (passed, details, output) = verify_result(ran, &plan.command, &plan.runner)?;
    fs::write(run_dir.join("verify-output.txt"), &output)?;
    Ok(Some(crate::workloads::types::VerifyOutcome { passed, details }))
}

/// Compared by path component, and refused when it leaves the sandbox. Why: #3355.
fn verify_workdir(cwd: Option<&str>, view: &str) -> Result<String> {
    let Some(raw) = cwd else {
        return Ok(String::new());
    };
    let expanded = expand_placeholders_with(raw, view);
    let path = Path::new(&expanded);
    let inside = if path.is_absolute() {
        path.strip_prefix(view)
            .map_err(|_| anyhow!("verify.cwd `{raw}` is outside the sandbox; name a directory inside it"))?
    } else {
        path
    };
    let mut parts = vec![];
    for component in inside.components() {
        match component {
            std::path::Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            _ => bail!("verify.cwd `{raw}` leaves the sandbox; name a directory inside it"),
        }
    }
    Ok(parts.join("/"))
}

/// Names the sandbox the command was to run in, and why Docker only under Docker. Why: #3112.
fn not_run_details(why: &str, kind: Option<darkmux_sandbox::BackendKind>, needs: Option<String>) -> String {
    let (place, docker) = match kind {
        Some(darkmux_sandbox::BackendKind::Docker) => (
            darkmux_sandbox::placed_in(darkmux_sandbox::BackendKind::Docker),
            format!("; {}", needs.unwrap_or_else(|| "Docker must be installed and running".to_string())),
        ),
        Some(other) => (darkmux_sandbox::placed_in(other), String::new()),
        None => ("its sandbox".to_string(), String::new()),
    };
    format!(
        "the verify command did not run in {place}: {why} (model-written tests run in that sandbox{docker}; \
         to run them on this machine as your user instead, `darkmux config set runtime.tests_on_host true`)",
    )
}

/// A command that never ran is a failed verify that says so, and the run is still recorded; an interrupt is the
/// one error. Why: #3355.
fn verify_result(
    ran: Result<Bounded, contained_command::NotRun>,
    cmd: &str,
    runner: &TestRunner,
) -> Result<(bool, String, String)> {
    let ran = match ran {
        Ok(ran) => ran,
        Err(why) => {
            let details = not_run_details(&why.to_string(), runner.sandbox, runner.read.and_then(|s| s.docker_needs()));
            return Ok((false, details.clone(), format!("{details}\n")));
        }
    };
    match ran {
        Bounded::Finished { success, code, stdout, stderr } => {
            // Stdout last: the runner's summary is there, and the gate reads the last one. Why: #2833.
            let output = format!("{}\n{}", String::from_utf8_lossy(&stderr), String::from_utf8_lossy(&stdout));
            let details = if success {
                "verify command exited 0".into()
            } else {
                format!("exit {}", code.unwrap_or(-1))
            };
            Ok((success, details, output))
        }
        Bounded::TimedOut { seconds } => {
            let details = format!("timed out after {seconds}s");
            Ok((false, details.clone(), format!("verify command {details}\n")))
        }
        Bounded::Interrupted => bail!("interrupted while running the verify command"),
        Bounded::SpawnFailed(e) => {
            let details = format!("could not start the verify command `{cmd}`: {e}");
            Ok((false, details.clone(), format!("{details}\n")))
        }
    }
}

fn classify_mode(walltime_ms: u128, loaded: &LoadedWorkload) -> Option<RunMode> {
    let ex = loaded.manifest.workload.expected.as_ref()?;
    let seconds = (walltime_ms / 1000) as u64;
    if let Some((_, hi)) = ex.fast_cluster_seconds {
        if seconds <= hi {
            return Some(RunMode::Fast);
        }
    }
    if let Some((lo, _)) = ex.slow_cluster_seconds {
        if seconds >= lo {
            return Some(RunMode::Slow);
        }
    }
    None
}


/// Reported as recorded only after a manifest holds it. Why: #2869, #3351.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedArtifact {
    pub file: String,
    pub reason: String,
}

pub(crate) fn run_isolation(
    declared: Option<&str>,
    on_host: bool,
    sandbox: std::result::Result<darkmux_sandbox::BackendKind, String>,
) -> crate::lab::manifest::RunIsolation {
    use darkmux_sandbox::BackendKind;
    let kind = sandbox.ok();
    let tests = match (on_host, kind) {
        (true, _) => Some("host".to_string()),
        (false, Some(BackendKind::Docker)) => {
            Some(format!("docker:{}", declared.unwrap_or(crate::lab::manifest::RUNTIME_IMAGE_TESTS)))
        }
        (false, Some(other)) => Some(darkmux_sandbox::setting_value(other).to_string()),
        (false, None) => None,
    };
    let image_used = !on_host && kind == Some(BackendKind::Docker);
    crate::lab::manifest::RunIsolation {
        extras: Default::default(),
        sandbox: kind.map(|k| darkmux_sandbox::setting_value(k).to_string()),
        tests,
        image_not_used: declared.filter(|_| !image_used).map(str::to_string),
        runtimes: Default::default(),
        image_runtimes: Default::default(),
        default_runtimes: Default::default(),
        tests_never_started: false,
        network: None,
    }
}

/// (#3312) Only an eval's run is kept to its model endpoint, and only where the sandbox can hold it: elsewhere the
/// record says so.
pub(crate) fn network_reached(loaded: &LoadedWorkload, sandbox: Option<darkmux_sandbox::BackendKind>) -> Option<String> {
    let held = darkmux_sandbox::holds_this_host_only(sandbox?) && loaded.eval_document.is_some();
    Some(if held { "model-endpoint" } else { "open" }.to_string())
}

/// For a run whose only work is dispatches, with no tests of its own. Why: #3112.
pub(crate) fn dispatch_isolation(
    declared: Option<&str>,
    sandbox: std::result::Result<darkmux_sandbox::BackendKind, String>,
) -> crate::lab::manifest::RunIsolation {
    let kind = sandbox.ok();
    crate::lab::manifest::RunIsolation {
        extras: Default::default(),
        sandbox: kind.map(|k| darkmux_sandbox::setting_value(k).to_string()),
        tests: None,
        image_not_used: declared.filter(|_| kind != Some(darkmux_sandbox::BackendKind::Docker)).map(str::to_string),
        runtimes: Default::default(),
        image_runtimes: Default::default(),
        default_runtimes: Default::default(),
        tests_never_started: false,
        network: None,
    }
}

pub(crate) fn announce_image_not_used(isolation: &crate::lab::manifest::RunIsolation, sandbox: Option<darkmux_sandbox::BackendKind>) {
    if let Some((image, kind)) = isolation.image_not_used.as_deref().zip(sandbox) {
        eprintln!("{}", contained_command::image_not_used_note(image, kind));
    }
}

pub(crate) struct FinishInputs<'a> {
    pub loaded: &'a LoadedWorkload,
    pub run_dir: &'a Path,
    pub profile: &'a Profile,
    pub profile_name: &'a str,
    pub session_id: &'a SessionId,
    pub duration_ms: u128,
    pub sandbox_dir: &'a Path,
    pub final_hash: Option<String>,
    pub sandbox_changed: Option<bool>,
    pub refused_artifacts: &'a [RefusedArtifact],
    pub verify: Option<crate::workloads::types::VerifyOutcome>,
    /// What the verify command got, `None` when none started; the grader adds its suite's. Why: #3861.
    pub test_builds: Option<crate::lab::manifest::Builds>,
    pub placement: RunPlacement,
}

/// How the dispatch ended is derived here, never passed in, so an escalation reaches the manifest and the result.
/// Why: #3953.
pub(crate) fn finish_run(f: FinishInputs<'_>, d: &Dispatched) -> Result<RunResult> {
    let end = d.end();
    let mut model_builds = crate::lab::manifest::Builds::new();
    crate::lab::runtimes::keep(&mut model_builds, &d.runtimes);
    let recorded_verify =
        f.verify.as_ref().map(|v| VerifyReport { passed: v.passed, details: v.details.clone() });
    write_manifest(
        f.run_dir,
        &ManifestInputs {
            workload_id: &f.loaded.manifest.workload.id,
            profile_name: f.profile_name,
            profile_description: f.profile.description.as_deref().unwrap_or_default(),
            duration_ms: f.duration_ms,
            session_id: f.session_id,
            verify: recorded_verify.as_ref(),
            sandbox_dir: f.sandbox_dir,
            final_hash: f.final_hash.as_deref(),
            refused_artifacts: f.refused_artifacts,
            end: &end,
            isolation: Some(crate::lab::manifest::RunIsolation {
                runtimes: crate::lab::runtimes::supplied(
                    &f.loaded.manifest.workload.runtimes,
                    crate::lab::runtimes::supplied_here(&f.placement),
                ),
                image_runtimes: crate::lab::runtimes::measured(f.loaded, crate::lab::runtimes::in_docker(&f.placement)),
                default_runtimes: crate::lab::runtimes::undeclared(
                    &f.loaded.manifest.workload.runtimes,
                    &model_builds,
                    f.test_builds.as_ref().unwrap_or(&crate::lab::manifest::Builds::new()),
                ),
                tests_never_started: f.test_builds.is_none(),
                network: network_reached(f.loaded, f.placement.sandbox.clone().ok()),
                ..run_isolation(
                    f.loaded.manifest.workload.image.as_deref(),
                    f.placement.tests_on_host,
                    f.placement.sandbox.clone(),
                )
            }),
        },
    )?;
    d.record_ran_with(f.run_dir)?;
    Ok(RunResult {
        escalation: end.escalation().map(str::to_string),
        ok: end.ok(),
        duration_ms: f.duration_ms,
        verify: f.verify,
        error: d.error(),
        placement: Some(f.placement),
        sandbox_changed: f.sandbox_changed,
    })
}

pub struct ManifestInputs<'a> {
    pub workload_id: &'a str,
    pub profile_name: &'a str,
    pub profile_description: &'a str,
    pub duration_ms: u128,
    pub session_id: &'a SessionId,
    pub verify: Option<&'a VerifyReport>,
    pub sandbox_dir: &'a Path,
    pub final_hash: Option<&'a str>,
    pub refused_artifacts: &'a [RefusedArtifact],
    pub end: &'a DispatchEnd,
    pub isolation: Option<crate::lab::manifest::RunIsolation>,
}

pub fn write_manifest(run_dir: &Path, m: &ManifestInputs<'_>) -> Result<()> {
    let run_id = run_dir.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    let mut manifest = RunManifest {
        // v4 is minted by `enrich_manifest_with_fixture_info` and v6 by `verify_gate`, never here; the enrichers only
        // raise it. Why: #3953.
        schema_version: Some(8),
        manifest_schema_version: Some(darkmux_types::data_version::RUN_MANIFEST_SCHEMA_VERSION.to_string()),
        run_id: Some(run_id),
        workload: Some(m.workload_id.to_string()),
        provider: Some(CodingTaskProvider.id().to_string()),
        profile: Some(m.profile_name.to_string()),
        profile_description: Some(m.profile_description.to_string()),
        duration_ms: Some(u64::try_from(m.duration_ms).unwrap_or(u64::MAX)),
        ok: Some(m.end.ok()),
        verify: Some(m.verify.map(|v| ManifestVerify::Report(Box::new(ManifestVerifyReport {
            passed: v.passed,
            details: v.details.clone(),
            work_gate: None,
            grade: None,
            extras: Default::default(),
        })))),
        session_id: Some(m.session_id.to_string()),
        isolation: m.isolation.clone(),
        // Absolute, so `lab inspect` resolves it from any cwd (#359); left as given if canonicalizing fails (#906).
        sandbox: Some(m.sandbox_dir.canonicalize().unwrap_or_else(|_| m.sandbox_dir.to_path_buf()).display().to_string()),
        final_hash: Some(m.final_hash.map(str::to_string)),
        ..RunManifest::default()
    };
    m.end.record_in(&mut manifest);
    manifest.refused_artifacts = refused_records(m.refused_artifacts);
    manifest.write(run_dir)?;
    announce_recorded(m.refused_artifacts);
    Ok(())
}

/// `None` when nothing was refused, so a clean run's manifest is unchanged. Why: #2869.
pub(crate) fn refused_records(refused: &[RefusedArtifact]) -> Option<Vec<RefusedArtifactRecord>> {
    if refused.is_empty() {
        return None;
    }
    Some(refused.iter().map(|r| RefusedArtifactRecord { file: r.file.clone(), reason: r.reason.clone() }).collect())
}

/// Does not say the refusal was recorded: [`recorded_notice`] does, after the write. Why: #3351.
fn refusal_notice(name: &str, reason: &str) -> String {
    format!("darkmux: runtime {name} NOT copied into the run dir: {reason}")
}

fn recorded_notice(name: &str, reason: &str) -> String {
    format!("darkmux: runtime {name} recorded as refused_artifacts in the run manifest: {reason}")
}

/// Called only after the manifest write. Why: #3351.
pub(crate) fn announce_recorded(refused: &[RefusedArtifact]) {
    for r in refused {
        eprintln!("{}", darkmux_types::style::warn(&recorded_notice(&r.file, &r.reason)));
    }
}

#[derive(Debug, Default)]
pub(crate) struct PreservedArtifacts {
    pub copied: Vec<String>,
    pub refused: Vec<RefusedArtifact>,
}

/// A missing file is not an error: a killed dispatch leaves it absent. Why: #364.
pub(crate) fn preserve_runtime_artifacts(
    out_dir: &Path,
    run_dir: &Path,
    names: &[&str],
) -> PreservedArtifacts {
    use darkmux_crew::contained_file::{copy_contained, ContainedFileError, DEFAULT_MAX_BYTES};
    let mut out = PreservedArtifacts::default();
    for name in names {
        // The model can write to `out_dir`: `fs::copy` would follow a planted symlink, this copy does not. Why: #2869.
        let rel = Path::new(".darkmux-runtime").join(name);
        match copy_contained(out_dir, &rel, &run_dir.join(name), DEFAULT_MAX_BYTES) {
            Ok(_) => out.copied.push((*name).to_string()),
            Err(ContainedFileError::NotFound) => {}
            Err(ContainedFileError::Refused(reason)) => {
                eprintln!("{}", darkmux_types::style::warn(&refusal_notice(name, &reason)));
                out.refused.push(RefusedArtifact { file: (*name).to_string(), reason });
            }
            Err(ContainedFileError::Io(e)) => {
                eprintln!("darkmux: warn: failed copying runtime {name} into run dir: {e}");
            }
        }
    }
    out
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }
    copy_seed_into(src, dst, Path::new(""))
}

/// Follows no link on either side: a seed symlink is skipped, and `sandbox_write` refuses one in the clone.
/// Why: #897, #3394.
fn copy_seed_into(src: &Path, root: &Path, rel: &Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        seed_entry(&entry?, root, rel)?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum SeedStep {
    Folder,
    File,
    Skip,
}

/// `ft` comes from the directory entry, so a symlink is a symlink, not its target. Why: #897.
fn seed_step(ft: fs::FileType) -> SeedStep {
    if ft.is_dir() {
        SeedStep::Folder
    } else if ft.is_file() {
        SeedStep::File
    } else {
        SeedStep::Skip
    }
}

fn seed_entry(entry: &fs::DirEntry, root: &Path, rel: &Path) -> Result<()> {
    let to = rel.join(entry.file_name());
    match seed_step(entry.file_type()?) {
        SeedStep::Folder => crate::lab::sandbox_write::make_folders(root, &to)
            .and_then(|()| copy_seed_into(&entry.path(), root, &to)),
        SeedStep::File => crate::lab::sandbox_write::copy_file(&entry.path(), root, &to),
        SeedStep::Skip => Ok(()),
    }
}


#[cfg(test)]
#[path = "coding_task_symlink_tests.rs"]
mod symlink_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workloads::types::{
        ExpectedSpec, VerifySpec, WorkloadManifest, WorkloadSource, WorkloadSpec,
    };
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    fn placed(kind: darkmux_sandbox::BackendKind) -> RunPlacement {
        RunPlacement { sandbox: Ok(kind), tests_on_host: false, read: None }
    }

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

    fn basic_spec() -> WorkloadSpec {
        WorkloadSpec {
            runtimes: Default::default(),
            id: "coding".into(),
            provider: "coding-task".into(),
            description: None,
            role: None,
            prompt: Some("write tests".into()),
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
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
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
            let r = finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, sandbox_changed: Some(ok), refused_artifacts: &[], verify: None, test_builds: Default::default(), placement: placed(darkmux_sandbox::BackendKind::Docker) }, &d).unwrap();
            assert_eq!((r.ok, r.sandbox_changed), (ok, Some(ok)), "case {i}");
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

    /// Why: #3112.
    #[test]
    fn the_manifest_records_the_runs_isolation() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run1");
        fs::create_dir_all(&run_dir).unwrap();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let isolation = run_isolation(Some("node:22"), false, Ok(darkmux_sandbox::BackendKind::Seatbelt));
        write_manifest(
            &run_dir,
            &ManifestInputs {
                workload_id: "w",
                profile_name: "p",
                profile_description: "",
                duration_ms: 1,
                session_id: &session,
                verify: None,
                sandbox_dir: tmp.path(),
                final_hash: None,
                refused_artifacts: &[],
                end: &DispatchEnd::Failed,
                isolation: Some(isolation.clone()),
            },
        )
        .unwrap();
        let written: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(written["isolation"], serde_json::json!({"sandbox": "seatbelt", "tests": "seatbelt", "image_not_used": "node:22"}));
        assert_eq!(written["manifest_schema_version"], "1.6");
    }

    /// Why: #3312.
    #[test]
    fn an_evals_run_is_kept_to_its_model_endpoint_and_the_manifest_says_where_it_is_not() {
        use darkmux_sandbox::BackendKind;
        let tmp = TempDir::new().unwrap();
        let mut loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let opts = |loaded: &LoadedWorkload| dispatch_opts("coder", "p", &session, None, Default::default(), "p", None, tmp.path().join("out"), loaded, None).unwrap();
        assert!(!opts(&loaded).model_endpoint_only, "a workload that is no eval");
        assert_eq!(network_reached(&loaded, Some(BackendKind::Seatbelt)).as_deref(), Some("open"));

        loaded.eval_document = Some(crate::workloads::types::EvalDocument { eval_dir: "eval".into(), workload_path: "eval/workloads/w.json".into(), workload_sha256: String::new(), inputs: Default::default() });
        assert!(opts(&loaded).model_endpoint_only);
        for (kind, want) in [(BackendKind::Seatbelt, "model-endpoint"), (BackendKind::Docker, "open"), (BackendKind::Landlock, "open")] {
            let run_dir = tmp.path().join(want);
            fs::create_dir_all(&run_dir).unwrap();
            let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop"}"#.into(), stderr: String::new(), runtimes: Default::default(), recorded: Default::default() };
            finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &Profile::default(), profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, sandbox_changed: None, refused_artifacts: &[], verify: None, test_builds: Default::default(), placement: placed(kind) }, &d).unwrap();
            let written = crate::lab::manifest::RunManifest::read(&run_dir).unwrap();
            assert_eq!(written.isolation.unwrap().network.as_deref(), Some(want), "{kind:?}");
        }
        assert_eq!(network_reached(&loaded, None), None, "no sandbox, no network of its own");
        let bench = include_str!("tool_bench.rs");
        assert!(bench.contains("model_endpoint_only: loaded.eval_document.is_some()") && bench.contains("network: crate::providers::coding_task::network_reached(loaded, "));
    }

    /// Why: #3831.
    #[test]
    fn the_manifest_records_the_declared_runtimes_darkmux_supplied() {
        use darkmux_sandbox::BackendKind;
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.runtimes = [("node".to_string(), "24".to_string())].into();
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let on_host = RunPlacement { tests_on_host: true, ..placed(BackendKind::Docker) };
        for (i, (placement, want)) in [(placed(BackendKind::Seatbelt), true), (on_host, true), (placed(BackendKind::Docker), false)].into_iter().enumerate() {
            let run_dir = tmp.path().join(format!("run{i}"));
            fs::create_dir_all(&run_dir).unwrap();
            let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop"}"#.into(), stderr: String::new(), runtimes: Default::default(), recorded: None };
            finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, sandbox_changed: None, refused_artifacts: &[], verify: None, test_builds: Default::default(), placement }, &d).unwrap();
            let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
            let recorded = manifest["isolation"].get("runtimes").cloned();
            let expected = want.then(|| serde_json::json!({"node": "24.22.3"}));
            assert_eq!(recorded, expected, "case {i} on {platform}: {manifest}");
        }
    }

    fn builds(name: &str, versions: &[&str]) -> crate::lab::manifest::Builds {
        [(name.to_string(), versions.iter().map(|v| v.to_string()).collect())].into()
    }

    /// Why: #3861.
    #[test]
    fn the_manifest_records_the_undeclared_builds_each_part_got() {
        let tmp = TempDir::new().unwrap();
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let each = serde_json::json!({"model": {"node": ["24.22.3"]}, "tests": {"node": ["22.23.5"]}});
        for (declared, want) in [(None, Some(each)), (Some("24"), None)] {
            let mut spec = basic_spec();
            spec.runtimes = declared.iter().map(|v| ("node".to_string(), v.to_string())).collect();
            let loaded = make_loaded(spec, tmp.path().to_path_buf());
            let run_dir = tmp.path().join(format!("run-{}", declared.unwrap_or("none")));
            fs::create_dir_all(&run_dir).unwrap();
            let node = [("node".to_string(), "24.22.3".to_string())].into();
            let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop"}"#.into(), stderr: String::new(), runtimes: node, recorded: None };
            finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, sandbox_changed: None, refused_artifacts: &[], verify: None, test_builds: Some(builds("node", &["22.23.5"])), placement: placed(darkmux_sandbox::BackendKind::Seatbelt) }, &d).unwrap();
            let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
            assert_eq!(manifest["isolation"].get("default_runtimes").cloned(), want, "declared {declared:?}: {manifest}");
        }
    }

    /// Why: #3861.
    #[test]
    fn the_manifest_says_when_no_test_command_started() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        for (i, (test_builds, want)) in [(None, Some(true)), (Some(Default::default()), None)].into_iter().enumerate() {
            let run_dir = tmp.path().join(format!("started{i}"));
            fs::create_dir_all(&run_dir).unwrap();
            let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop"}"#.into(), stderr: String::new(), runtimes: Default::default(), recorded: None };
            finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, sandbox_changed: None, refused_artifacts: &[], verify: None, test_builds, placement: placed(darkmux_sandbox::BackendKind::Seatbelt) }, &d).unwrap();
            let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
            assert_eq!(manifest["isolation"].get("tests_never_started").and_then(|v| v.as_bool()), want, "case {i}: {manifest}");
        }
    }

    /// Why: #3861.
    #[test]
    #[serial_test::serial]
    fn a_verify_command_counts_as_started_only_when_it_was() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(verify_spec("true"), tmp.path().to_path_buf());
        for (sandbox, started) in [(tmp.path().join("gone"), false), (tmp.path().to_path_buf(), true)] {
            let plan = verify_plan(&loaded, &sandbox, |_| Ok(TestRunner::host())).unwrap().unwrap();
            let outcome = run_verify_command(Some(&plan), tmp.path(), &sandbox).unwrap().unwrap();
            assert_eq!(outcome.passed, started, "{}", outcome.details);
            assert_eq!(plan.builds().is_some(), started, "{}", outcome.details);
        }
    }

    /// Why: #3861.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_verify_run_keeps_the_undeclared_node_it_got() {
        darkmux_types::run_in_own_process!();
        if !darkmux_sandbox::SeatbeltBackend::available() || darkmux_platform::current().node_release_platform().is_none() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join(".nvmrc"), "22\n").unwrap();
        let state = TempDir::new().unwrap();
        let _state = SettingsGuard::set(&[(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path().to_str().unwrap())]);
        let loaded = make_loaded(verify_spec("node"), tmp.path().to_path_buf());
        let seatbelt = placed(darkmux_sandbox::BackendKind::Seatbelt);
        let plan = verify_plan(&loaded, &sandbox, |l| TestRunner::for_workload(l, &seatbelt)).unwrap().unwrap();
        run_verify_command(Some(&plan), tmp.path(), &sandbox).unwrap();
        let out = fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap();
        assert!(out.contains("v22.23.5"), "{out}");
        assert_eq!(plan.builds(), Some(builds("node", &["22.23.5"])));
    }

    /// Why: #3832.
    #[test]
    #[serial_test::serial]
    fn a_run_takes_the_placement_its_preflight_read() {
        use darkmux_sandbox::{BackendKind, Selection};
        let tmp = TempDir::new().unwrap();
        let mut loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let read = Selection { kind: BackendKind::Seatbelt, source: darkmux_types::config_access::Source::BuiltIn };
        loaded.placement = Some(RunPlacement { sandbox: Ok(BackendKind::Seatbelt), tests_on_host: true, read: Some(Ok(read)) });
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", "docker"), ("DARKMUX_TESTS_ON_HOST", "false")]);
        let placement = RunPlacement::for_run(&loaded);
        assert_eq!((placement.sandbox, placement.tests_on_host), (Ok(BackendKind::Seatbelt), true));
        assert_eq!(crate::providers::preflight_selection(&loaded).map(|r| r.map(|s| s.kind)), Some(Ok(BackendKind::Seatbelt)));
        loaded.placement = None;
        assert_eq!(RunPlacement::for_run(&loaded).sandbox, Ok(BackendKind::Docker), "no preflight: read now");
        assert!(crate::providers::preflight_selection(&loaded).is_none());
    }

    /// The preflight's read is a refusal while the settings would run the tests on the host. Why: #3832.
    #[test]
    #[serial_test::serial]
    fn a_coding_task_run_places_its_work_by_the_preflights_read() {
        let tmp = TempDir::new().unwrap();
        let (run_dir, sandbox) = (tmp.path().join("run"), tmp.path().join("sandbox"));
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&sandbox).unwrap();
        let mut loaded = make_loaded(verify_spec("true"), tmp.path().to_path_buf());
        loaded.placement = Some(RunPlacement { sandbox: Err("the preflight's own refusal".into()), tests_on_host: false, read: None });
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", "docker"), ("DARKMUX_TESTS_ON_HOST", "true")]);
        let err = CodingTaskProvider
            .run(&loaded, &run_dir, &sandbox, &darkmux_types::Profile::default(), "p", None, None, &RunId::lab("r3832").unwrap(), &mut |_: &SessionId| {})
            .unwrap_err();
        assert!(format!("{err:#}").contains("the preflight's own refusal"), "{err:#}");
    }

    /// Why: #3832.
    #[test]
    fn the_manifest_records_what_the_preflight_measured_in_the_image() {
        use darkmux_sandbox::BackendKind;
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.runtimes = [("node".to_string(), "22".to_string())].into();
        let mut loaded = make_loaded(spec, tmp.path().to_path_buf());
        loaded.image_runtimes = [("node".to_string(), "22.21.1".to_string())].into();
        let profile = darkmux_types::Profile::default();
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let on_host = RunPlacement { tests_on_host: true, ..placed(BackendKind::Docker) };
        for (i, (placement, want)) in [(placed(BackendKind::Docker), true), (on_host, true), (placed(BackendKind::Seatbelt), false)].into_iter().enumerate() {
            let run_dir = tmp.path().join(format!("img{i}"));
            fs::create_dir_all(&run_dir).unwrap();
            let d = Dispatched { exit_code: 0, stdout: r#"{"result":"stop"}"#.into(), stderr: String::new(), runtimes: Default::default(), recorded: None };
            finish_run(FinishInputs { loaded: &loaded, run_dir: &run_dir, profile: &profile, profile_name: "p", session_id: &session, duration_ms: 1, sandbox_dir: tmp.path(), final_hash: None, sandbox_changed: None, refused_artifacts: &[], verify: None, test_builds: Default::default(), placement }, &d).unwrap();
            let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
            let recorded = manifest["isolation"].get("image_runtimes").cloned();
            assert_eq!(recorded, want.then(|| serde_json::json!({"node": "22.21.1"})), "case {i}: {manifest}");
        }
    }

    /// The tree's `.nvmrc` must not win either. Why: #3831.
    #[test]
    #[serial_test::serial]
    fn a_tests_on_host_verify_run_gets_the_node_its_workload_declares() {
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join(".nvmrc"), "22\n").unwrap();
        let mut spec = verify_spec("node; command -v node");
        spec.runtimes = [("node".to_string(), "24".to_string())].into();
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let on_host = RunPlacement { tests_on_host: true, ..placed(darkmux_sandbox::BackendKind::Seatbelt) };
        let plan = verify_plan(&loaded, &sandbox, |l| TestRunner::for_workload(l, &on_host)).unwrap();
        assert_eq!(plan.as_ref().map(|p| &p.runner.placement), Some(&Placement::Host));
        let outcome = run_verify_command(plan.as_ref(), tmp.path(), &sandbox).unwrap().unwrap();
        let out = fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap();
        let node = darkmux_types::config_access::toolchains_dir().join(format!("node-24.22.3-{platform}/bin/node"));
        assert!(outcome.passed, "{out}");
        assert!(out.contains("v24.22.3") && out.contains(node.to_str().unwrap()), "{out}");
        assert_eq!(plan.unwrap().builds(), Some(builds("node", &["24.22.3"])), "a start's build is kept (#3861)");
    }

    /// Why: #3831.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_verify_run_gets_the_node_its_workload_declares() {
        darkmux_types::run_in_own_process!();
        let Some(platform) = darkmux_platform::current().node_release_platform() else { return };
        if !darkmux_sandbox::SeatbeltBackend::available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join(".nvmrc"), "22\n").unwrap();
        let mut spec = verify_spec("node; command -v node");
        spec.runtimes = [("node".to_string(), "24".to_string())].into();
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let plan = verify_plan(&loaded, &sandbox, |l| TestRunner::for_workload(l, &placed(darkmux_sandbox::BackendKind::Seatbelt))).unwrap();
        assert_eq!(plan.as_ref().map(|p| &p.runner.runtimes), Some(&loaded.manifest.workload.runtimes), "the grader's runner is this one");
        let state = TempDir::new().unwrap();
        let prev = std::env::var_os(darkmux_sandbox::seatbelt::STATE_DIR_ENV);
        unsafe { std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path()) };
        let outcome = run_verify_command(plan.as_ref(), tmp.path(), &sandbox);
        unsafe {
            match prev { Some(v) => std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, v), None => std::env::remove_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV) }
        }
        assert!(outcome.unwrap().unwrap().passed);
        let out = fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap();
        let node = darkmux_types::config_access::toolchains_dir().join(format!("node-24.22.3-{platform}/bin/node"));
        assert!(out.contains("v24.22.3") && out.contains(node.to_str().unwrap()), "{out}");
        assert!(!out.contains("v22.23.5") && !out.contains("v26.13.1"), "{out}");
    }

    #[test]
    fn inspect_names_the_escalation_the_providers_own_manifest_recorded() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run1");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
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
                    sandbox_dir: tmp.path(),
                    final_hash: None,
                    refused_artifacts: &[],
                    end: &end,
                    isolation: None,
                },
            )
            .unwrap();
            let notes = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap().notes;
            let found = notes.iter().find(|n| n.starts_with("outcome=")).map(String::as_str);
            assert_eq!(found, want, "{notes:?}");
        }
    }

    /// Why: #3112.
    #[test]
    fn a_dispatch_only_run_records_its_sandbox() {
        use darkmux_sandbox::BackendKind;
        let seatbelt = dispatch_isolation(None, Ok(BackendKind::Seatbelt));
        assert_eq!((seatbelt.sandbox.as_deref(), seatbelt.tests, seatbelt.image_not_used), (Some("seatbelt"), None, None));
        assert_eq!(dispatch_isolation(None, Err("bad".into())).sandbox, None);
        assert_eq!(dispatch_isolation(Some("node:22"), Ok(BackendKind::Seatbelt)).image_not_used.as_deref(), Some("node:22"));
        assert_eq!(dispatch_isolation(Some("node:22"), Ok(BackendKind::Landlock)).image_not_used.as_deref(), Some("node:22"));
        assert_eq!(dispatch_isolation(Some("node:22"), Ok(BackendKind::Docker)).image_not_used, None);
        let src = include_str!("tool_bench.rs");
        assert!(src.contains("isolation: Some(isolation),"), "tool-bench's manifest carries its isolation");
        assert!(src.contains("crate::providers::coding_task::dispatch_isolation(wl.image.as_deref(), kind)"));
    }

    /// Why: #3112.
    #[test]
    fn a_runs_isolation_is_recorded_with_an_unused_pinned_image_named() {
        use darkmux_sandbox::BackendKind;
        let docker = run_isolation(Some("node:22"), false, Ok(BackendKind::Docker));
        assert_eq!((docker.sandbox.as_deref(), docker.tests.as_deref(), docker.image_not_used.as_deref()), (Some("docker"), Some("docker:node:22"), None));
        let seatbelt = run_isolation(Some("node:22"), false, Ok(BackendKind::Seatbelt));
        assert_eq!((seatbelt.sandbox.as_deref(), seatbelt.tests.as_deref(), seatbelt.image_not_used.as_deref()), (Some("seatbelt"), Some("seatbelt"), Some("node:22")));
        let on_host = run_isolation(Some("node:22"), true, Ok(BackendKind::Seatbelt));
        assert_eq!((on_host.tests.as_deref(), on_host.image_not_used.as_deref()), (Some("host"), Some("node:22")));
        let runtime_image = run_isolation(None, false, Ok(BackendKind::Docker));
        assert_eq!(runtime_image.tests.as_deref(), Some("docker:darkmux-runtime"));
        assert_eq!(run_isolation(None, false, Err("bad".into())).sandbox, None);
        let note = contained_command::image_not_used_note("node:22", BackendKind::Seatbelt);
        for part in ["`node:22`", "seatbelt", "isolation.image_not_used", "darkmux config set runtime.sandbox docker"] {
            assert!(note.contains(part), "missing `{part}` in: {note}");
        }
    }

    #[test]
    fn provider_metadata() {
        let p = CodingTaskProvider;
        assert_eq!(p.id(), "coding-task");
    }

    #[test]
    fn manifest_seed_path_default_is_sandbox() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        assert_eq!(manifest_seed_path(&loaded), Some("sandbox".to_string()));
    }

    #[test]
    fn manifest_seed_path_uses_explicit() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.sandbox_seed = Some("custom-seed".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(manifest_seed_path(&loaded), Some("custom-seed".into()));
    }

    /// Why: #3775.
    #[test]
    fn what_a_run_reads_beside_the_evals_document_is_hashed_as_read() {
        use crate::workloads::types::EvalDocument;
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("task.md"), "Fix the bug.").unwrap();
        fs::create_dir(tmp.path().join("start")).unwrap();
        fs::write(tmp.path().join("start/a.txt"), "seeded").unwrap();
        let mut spec = basic_spec();
        (spec.prompt, spec.prompt_file, spec.sandbox_seed) = (None, Some("task.md".into()), Some("start".into()));
        let mut loaded = make_loaded(spec.clone(), tmp.path().to_path_buf());
        pin_eval_prompt(&mut loaded).unwrap();
        assert_eq!(eval_seed(&loaded), None);
        assert!(loaded.manifest.workload.prompt_file.is_some(), "a workload of no eval is left as it is");

        loaded.eval_document = Some(EvalDocument {
            eval_dir: "eval".into(),
            workload_path: "eval/workloads/w.json".into(),
            workload_sha256: String::new(),
            inputs: Default::default(),
        });
        pin_eval_prompt(&mut loaded).unwrap();
        fs::write(tmp.path().join("task.md"), "edited during the batch").unwrap();
        assert_eq!(resolve_prompt(&loaded).unwrap(), "Fix the bug.", "every run gets the text that was hashed");
        let inputs = &loaded.eval_document.as_ref().unwrap().inputs;
        assert_eq!(inputs["eval/workloads/task.md"], crate::lab::submit::sha256::hex(b"Fix the bug."));
        let hash = crate::lab::sandbox_hash::hash_sandbox_dir(&tmp.path().join("start")).unwrap();
        assert_eq!(eval_seed(&loaded), Some(("eval/workloads/start".into(), hash)));

        let mut single = loaded.clone();
        single.manifest.workload.provider = "prompt".into();
        (single.manifest.workload.prompt, single.manifest.workload.prompt_file) = (None, Some("task.md".into()));
        pin_eval_prompt(&mut single).unwrap();
        assert!(single.manifest.workload.prompt_file.is_some(), "a one-call workload reads its prompt from the run's copy");
        assert_eq!(eval_seed(&single), None);

        fs::remove_dir_all(tmp.path().join("start")).unwrap();
        assert_eq!(eval_seed(&loaded), None, "setup copies nothing when there is no folder");
    }

    /// Why: #341.
    #[test]
    #[serial_test::serial]
    fn pick_role_default_coder() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        unsafe { env::remove_var("DARKMUX_DEFAULT_ROLE") };
        assert_eq!(pick_role(&loaded), "coder");
    }


    fn palette(allow: &[&str], deny: &[&str]) -> darkmux_crew::types::ToolPalette {
        darkmux_crew::types::ToolPalette {
            allow: allow.iter().map(|s| s.to_string()).collect(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn role_can_modify_coder_palette_yes() {
        let p = palette(&["read", "edit", "write", "exec", "process"], &[]);
        assert!(role_can_modify_files(&p));
    }

    #[test]
    fn role_can_modify_code_reviewer_palette_no() {
        let p = palette(
            &["read", "exec", "update_plan"],
            &["edit", "write", "process"],
        );
        assert!(
            !role_can_modify_files(&p),
            "code-reviewer must NOT be classified as able to modify files"
        );
    }

    #[test]
    fn role_can_modify_empty_palette_no() {
        let p = palette(&[], &[]);
        assert!(!role_can_modify_files(&p));
    }

    #[test]
    fn role_can_modify_deny_overrides_allow() {
        let p = palette(&["edit", "write"], &["edit", "write"]);
        assert!(!role_can_modify_files(&p));
    }

    #[test]
    fn role_can_modify_only_write_allowed_yes() {
        let p = palette(&["read", "write"], &[]);
        assert!(role_can_modify_files(&p));
    }

    #[test]
    fn role_can_modify_only_edit_allowed_yes() {
        let p = palette(&["read", "edit"], &[]);
        assert!(role_can_modify_files(&p));
    }

    /// Why: #341.
    #[test]
    #[serial_test::serial]
    fn setup_bails_when_workload_role_is_code_reviewer() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.role = Some("code-reviewer".to_string());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());

        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .expect_err("setup must bail when role denies modification");
        let msg = err.to_string();
        assert!(
            msg.contains("code-reviewer"),
            "expected error to name the offending role; got: {msg}"
        );
        assert!(
            msg.contains("`edit`") && msg.contains("`write`"),
            "expected error to name the missing tools; got: {msg}"
        );
        assert!(
            msg.contains("coder"),
            "expected error to point at `coder` as the fix; got: {msg}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn setup_does_not_bail_when_default_role_is_coder() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        unsafe { env::remove_var("DARKMUX_DEFAULT_ROLE") };

        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .expect("default coder role must pass validation");
    }

    /// Why: #3363.
    #[test]
    #[serial_test::serial]
    fn setup_checks_the_palette_of_the_evals_role_not_the_home_folders() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let home = std::path::PathBuf::from(std::env::var("DARKMUX_HOME").expect("isolated home"));
        let builtin = fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/builtin/roles/coder.json"),
        )
        .unwrap();
        let mut denying: serde_json::Value = serde_json::from_str(&builtin).unwrap();
        denying["tool_palette"] = serde_json::json!({"allow": ["read"], "deny": ["edit", "write"]});
        let denying = denying.to_string();
        let write_role = |dir: &std::path::Path, json: &str| {
            fs::create_dir_all(dir.join("roles")).unwrap();
            fs::write(dir.join("roles/coder.json"), json).unwrap();
            fs::write(dir.join("roles/coder.md"), "# coder\n").unwrap();
        };
        let mut spec = basic_spec();
        spec.role = Some("coder".into());
        spec.requires_fixture = Some("pg@2.1".into());
        let run = |eval: &std::path::Path| {
            let mut loaded = make_loaded(spec.clone(), state.join("doc"));
            loaded.lab_inputs = Some(darkmux_crew::dispatch::LabInputs::for_fixture(eval, &darkmux_crew::dispatch::RoleLayout::Legacy { eval_dir: None }, "coder").unwrap());
            CodingTaskProvider.setup(&loaded, &state.join("run"), &state.join("sandbox"))
        };

        write_role(&home, &denying);
        let allowing = state.join("eval-allowing");
        write_role(&allowing, &builtin);
        run(&allowing).expect("the eval's coder can edit, whatever the home folder says");

        write_role(&home, &builtin);
        let denied = state.join("eval-denying");
        write_role(&denied, &denying);
        let err = run(&denied).expect_err("the eval's coder cannot edit").to_string();
        assert!(err.contains("denies both `edit` and `write`"), "{err}");
    }

    /// Why: #3363.
    #[test]
    #[serial_test::serial]
    fn a_fixture_bound_coding_task_dispatches_the_role_read_from_the_eval() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let eval = state.join("eval");
        fs::create_dir_all(eval.join("roles")).unwrap();
        let role = serde_json::json!({"id": "probe-3363", "description": "d", "tool_palette": {"allow": ["read", "edit", "write"], "deny": []},
            "escalation_contract": "bail-with-explanation"});
        fs::write(eval.join("roles/probe-3363.json"), role.to_string()).unwrap();
        fs::write(eval.join("roles/probe-3363.md"), "# probe\n").unwrap();
        let mut spec = basic_spec();
        spec.role = Some("probe-3363".into());
        spec.requires_fixture = Some("pg@2.1".into());
        let mut loaded = make_loaded(spec, state.join("doc"));
        let inputs = darkmux_crew::dispatch::LabInputs::for_fixture(&eval, &darkmux_crew::dispatch::RoleLayout::Legacy { eval_dir: None }, "probe-3363").unwrap();
        loaded.lab_inputs = Some(inputs.clone());
        let session = darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::lab("r3363").unwrap(), "probe-3363", "coding");
        let build = |loaded: &LoadedWorkload| {
            dispatch_opts("probe-3363", "p", &session, Some(state.join("sandbox")), Default::default(), "p", None, state.join("out"), loaded, None)
        };
        let opts = build(&loaded).unwrap();
        assert_eq!(opts.lab_inputs.as_ref(), Some(&inputs), "the eval's exact role bytes");
        let carried = darkmux_crew::dispatch::lab_role(opts.lab_inputs.as_ref().unwrap(), "probe-3363").unwrap();
        assert_eq!(carried.id, "probe-3363", "a role darkmux does not compile in, so not the Builtin inputs");
        loaded.lab_inputs = None;
        let err = build(&loaded).unwrap_err().to_string();
        assert!(err.contains("its eval's role was not read"), "{err}");
    }

    #[test]
    fn pick_role_from_manifest() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.role = Some("analyst".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(pick_role(&loaded), "analyst");
    }

    #[test]
    fn copy_dir_recursive_works() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("a.txt"), "alpha").unwrap();
        fs::write(src.join("nested/b.txt"), "bravo").unwrap();
        copy_dir_recursive(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "alpha");
        assert_eq!(
            fs::read_to_string(dst.join("nested/b.txt")).unwrap(),
            "bravo"
        );
    }

    #[test]
    fn copy_dir_recursive_creates_dst() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("not-yet-there/dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("x.txt"), "x").unwrap();
        copy_dir_recursive(&src, &dst).unwrap();
        assert!(dst.exists());
        assert_eq!(fs::read_to_string(dst.join("x.txt")).unwrap(), "x");
    }

    #[test]
    fn seed_step_reads_the_entry_not_its_target() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("d")).unwrap();
        fs::write(tmp.path().join("f"), "").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("d"), tmp.path().join("l")).unwrap();
        let step = |n: &str| seed_step(fs::symlink_metadata(tmp.path().join(n)).unwrap().file_type());
        assert_eq!((step("d"), step("f"), step("l")), (SeedStep::Folder, SeedStep::File, SeedStep::Skip));
    }

    #[test]
    fn copy_dir_recursive_refuses_a_seed_that_is_not_a_folder() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("seed"), "a file").unwrap();
        assert!(copy_dir_recursive(&tmp.path().join("seed"), &tmp.path().join("dst")).is_err());
    }

    #[test]
    fn copy_dir_recursive_passes_up_an_error_from_a_nested_folder() {
        let tmp = TempDir::new().unwrap();
        let (src, dst) = (tmp.path().join("src"), tmp.path().join("dst"));
        fs::create_dir_all(src.join("a/b")).unwrap();
        fs::write(src.join("a/b/x.txt"), "seeded").unwrap();
        fs::create_dir_all(dst.join("a/b")).unwrap();
        fs::write(tmp.path().join("outside.txt"), "keep").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside.txt"), dst.join("a/b/x.txt")).unwrap();
        let err = format!("{:#}", copy_dir_recursive(&src, &dst).unwrap_err());
        assert!(err.contains("`a/b/x.txt`") && err.contains("symlink"), "{err}");
        assert_eq!(fs::read_to_string(tmp.path().join("outside.txt")).unwrap(), "keep");
    }

    #[test]
    fn copy_dir_recursive_skips_symlinks() {
        // Why: #897.
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("host-secret.txt");
        fs::write(&outside, "host secret").unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("real.txt"), "real").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("leak.txt")).unwrap();

        copy_dir_recursive(&src, &dst).unwrap();

        assert_eq!(fs::read_to_string(dst.join("real.txt")).unwrap(), "real");
        assert!(
            !dst.join("leak.txt").exists(),
            "symlink must be skipped, not copied/followed into the sandbox"
        );
    }


    fn out_dir_with_secret() -> (TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let out = tmp.path().join("out");
        fs::create_dir_all(out.join(".darkmux-runtime")).unwrap();
        let run = tmp.path().join("run");
        fs::create_dir_all(&run).unwrap();
        let secret = tmp.path().join("host-secret.txt");
        fs::write(&secret, "HOST-SECRET-2869").unwrap();
        (tmp, out, run, secret)
    }

    #[test]
    fn preserve_runtime_artifacts_refuses_a_file_symlink_to_a_host_secret() {
        let (_tmp, out, run, secret) = out_dir_with_secret();
        std::os::unix::fs::symlink(&secret, out.join(".darkmux-runtime/findings.jsonl")).unwrap();

        let got = preserve_runtime_artifacts(&out, &run, &["findings.jsonl"]);

        let copied = fs::read_to_string(run.join("findings.jsonl")).unwrap_or_default();
        assert!(
            !copied.contains("HOST-SECRET-2869"),
            "the host secret was copied through the model's symlink"
        );
        assert!(!run.join("findings.jsonl").exists(), "nothing may land for a refused file");
        assert!(got.copied.is_empty(), "copied: {:?}", got.copied);
        assert_eq!(got.refused.len(), 1, "the refusal must be recorded: {:?}", got.refused);
        assert_eq!(got.refused[0].file, "findings.jsonl");
        assert!(got.refused[0].reason.contains("symlink"), "reason: {}", got.refused[0].reason);
    }

    #[test]
    fn preserve_runtime_artifacts_refuses_a_directory_symlink_swap() {
        // The folder itself is the link: O_NOFOLLOW on the last component alone would not catch it. Why: #2869.
        let (tmp, out, run, _secret) = out_dir_with_secret();
        let host_dir = tmp.path().join("host-dir");
        fs::create_dir_all(&host_dir).unwrap();
        fs::write(host_dir.join("trajectory.jsonl"), "HOST-DIR-SECRET-2869\n").unwrap();
        fs::remove_dir_all(out.join(".darkmux-runtime")).unwrap();
        std::os::unix::fs::symlink(&host_dir, out.join(".darkmux-runtime")).unwrap();

        let got = preserve_runtime_artifacts(&out, &run, &["trajectory.jsonl"]);

        assert!(
            !run.join("trajectory.jsonl").exists(),
            "a file under a swapped-in directory symlink was copied"
        );
        assert!(got.copied.is_empty(), "copied: {:?}", got.copied);
        assert_eq!(got.refused.len(), 1, "refused: {:?}", got.refused);
        assert!(got.refused[0].reason.contains("symlink"), "reason: {}", got.refused[0].reason);
    }

    #[test]
    fn preserve_runtime_artifacts_refuses_a_fifo_without_hanging() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        let fifo = out.join(".darkmux-runtime/findings.jsonl");
        let st = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(st.success(), "mkfifo");

        let got = preserve_runtime_artifacts(&out, &run, &["findings.jsonl"]);

        assert!(got.copied.is_empty(), "copied: {:?}", got.copied);
        assert_eq!(got.refused.len(), 1, "refused: {:?}", got.refused);
        assert!(
            got.refused[0].reason.contains("not a regular file"),
            "reason: {}",
            got.refused[0].reason
        );
    }

    #[test]
    fn preserve_runtime_artifacts_copies_regular_files_and_skips_absent_ones() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), "{\"t\":1}\n").unwrap();

        let got = preserve_runtime_artifacts(&out, &run, &["trajectory.jsonl", "findings.jsonl"]);

        assert_eq!(got.copied, vec!["trajectory.jsonl".to_string()]);
        assert!(got.refused.is_empty(), "an absent file is not a refusal: {:?}", got.refused);
        assert_eq!(fs::read_to_string(run.join("trajectory.jsonl")).unwrap(), "{\"t\":1}\n");
        assert!(!run.join("findings.jsonl").exists());
    }

    /// Why: #3014.
    #[test]
    fn a_dispatch_that_errors_out_still_lands_its_trajectory_in_the_run_dir() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        fs::write(
            out.join(".darkmux-runtime/trajectory.jsonl"),
            "{\"type\":\"dispatch.start\",\"ts\":1000,\"model\":\"m\"}\n\
             {\"type\":\"model.completed\",\"seq\":1,\"ts\":2000,\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}\n",
        )
        .unwrap();
        let attempt = |out: PathBuf, run: PathBuf| -> Result<()> {
            let _preserve = TrajectoryPreserver::new(out, run);
            bail!("dispatch interrupted");
        };
        assert!(attempt(out, run.clone()).is_err());
        let fold = darkmux_trajectory::TrajectoryFold::from_path(&run.join("trajectory.jsonl"));
        assert_eq!(fold.turns(), 1, "what completed is in the run dir");
        assert_eq!(fold.complete.expect("a terminal record").result, darkmux_trajectory::RESULT_INTERRUPTED);
    }

    /// Why: #3014.
    #[test]
    fn a_trajectory_the_runtime_closed_itself_is_preserved_as_written() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        let body = "{\"type\":\"dispatch.start\",\"ts\":1}\n{\"type\":\"dispatch.complete\",\"ts\":9,\"result\":\"interrupted\",\"wall_ms\":8}\n";
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), body).unwrap();
        drop(TrajectoryPreserver::new(out, run.clone()));
        assert_eq!(fs::read_to_string(run.join("trajectory.jsonl")).unwrap(), body);
    }

    #[test]
    fn a_disarmed_guard_copies_nothing() {
        let (_tmp, out, run, _secret) = out_dir_with_secret();
        fs::write(out.join(".darkmux-runtime/trajectory.jsonl"), "{\"type\":\"dispatch.start\",\"ts\":1}\n").unwrap();
        let mut guard = TrajectoryPreserver::new(out, run.clone());
        guard.disarm();
        drop(guard);
        assert!(!run.join("trajectory.jsonl").exists());
    }

    #[test]
    fn refused_records_writes_the_refusal_into_the_manifest() {
        let mut m = RunManifest { schema_version: Some(5), ..RunManifest::default() };
        m.refused_artifacts = refused_records(&[]);
        assert!(serde_json::to_value(&m).unwrap().get("refused_artifacts").is_none(), "a clean run's manifest is unchanged");
        m.refused_artifacts = refused_records(&[RefusedArtifact {
            file: "findings.jsonl".into(),
            reason: "`findings.jsonl` is a symlink (not followed)".into(),
        }]);
        let v = serde_json::to_value(&m).unwrap();
        assert_eq!(v["refused_artifacts"][0]["file"], "findings.jsonl");
        assert!(v["refused_artifacts"][0]["reason"].as_str().unwrap().contains("symlink"));
    }

    /// Why: #3351.
    #[test]
    fn a_refusal_notice_does_not_claim_the_manifest_until_the_write() {
        let notice = refusal_notice("findings.jsonl", "`findings.jsonl` is a symlink (not followed)");
        assert!(notice.contains("NOT copied"), "{notice}");
        assert!(!notice.contains("recorded"), "{notice}");
        assert!(!notice.contains("run manifest"), "{notice}");
        let recorded = recorded_notice("findings.jsonl", "`findings.jsonl` is a symlink (not followed)");
        assert!(recorded.contains("recorded as refused_artifacts in the run manifest"), "{recorded}");
    }

    /// This error path has no manifest writer; the prompt guard's does. Why: #3351.
    #[test]
    fn a_dropped_coding_task_guard_does_not_invent_a_manifest_for_a_refusal() {
        let (_tmp, out, run, secret) = out_dir_with_secret();
        std::os::unix::fs::symlink(&secret, out.join(".darkmux-runtime/findings.jsonl")).unwrap();
        drop(TrajectoryPreserver::new(out, run.clone()));
        assert!(!run.join("findings.jsonl").exists(), "a refused symlink must not be copied");
        assert!(!run.join("manifest.json").exists(), "coding-task's error path writes no manifest");
    }

    #[test]
    fn reject_escaping_relpath_blocks_seed_traversal() {
        assert!(reject_escaping_relpath("sandbox", "sandboxSeed").is_ok());
        assert!(reject_escaping_relpath("sub/dir", "sandboxSeed").is_ok());
        let dotdot = reject_escaping_relpath("../../etc", "sandboxSeed").unwrap_err();
        assert!(dotdot.to_string().contains("escape the sandbox"), "got: {dotdot}");
        assert!(dotdot.to_string().contains("sandboxSeed"), "label should appear: {dotdot}");
        let abs = reject_escaping_relpath("/etc/passwd", "sandboxSeed").unwrap_err();
        assert!(abs.to_string().contains("absolute"), "got: {abs}");
    }


    #[test]
    fn classify_mode_fast() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(classify_mode(220_000, &loaded), Some(RunMode::Fast));
    }

    #[test]
    fn classify_mode_slow() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(classify_mode(700_000, &loaded), Some(RunMode::Slow));
    }

    #[test]
    fn classify_mode_unclassified() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        // 400s is between fast (max 280) and slow (min 600)
        assert_eq!(classify_mode(400_000, &loaded), None);
    }

    #[test]
    fn classify_mode_no_expected_returns_none() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        assert_eq!(classify_mode(1_000_000, &loaded), None);
    }

    #[test]
    fn setup_creates_dirs_when_no_seed() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap();
        assert!(run_dir.exists());
        assert!(sandbox_dir.exists());
    }

    #[test]
    fn setup_copies_seed_when_present() {
        let tmp = TempDir::new().unwrap();
        let seed_dir = tmp.path().join("sandbox");
        fs::create_dir_all(&seed_dir).unwrap();
        fs::write(seed_dir.join("foo.txt"), "seeded").unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox-out");
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap();
        assert!(sandbox_dir.join("foo.txt").exists());
        assert_eq!(
            fs::read_to_string(sandbox_dir.join("foo.txt")).unwrap(),
            "seeded"
        );
    }

    #[test]
    fn setup_bails_when_seed_dir_is_a_symlink_outside() {
        // Why: #897.
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside-seed");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "host secret").unwrap();
        let base = tmp.path().join("base");
        fs::create_dir_all(&base).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("sandbox")).unwrap();

        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox-out");
        let loaded = make_loaded(basic_spec(), base.clone());
        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap_err();
        assert!(
            err.to_string().contains("resolves outside the workload dir"),
            "expected outside-workload bail, got: {err}"
        );
        assert!(
            !sandbox_dir.join("secret.txt").exists(),
            "host content must not leak into the sandbox"
        );
    }

    #[test]
    fn setup_content_writes_inline_files_to_sandbox() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.setup_content
            .insert("bug.py".into(), "def buggy():\n    return None\n".into());
        spec.setup_content.insert(
            "tests/test_bug.py".into(),
            "import unittest\n\n# nested path created\n".into(),
        );
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap();
        assert_eq!(
            fs::read_to_string(sandbox_dir.join("bug.py")).unwrap(),
            "def buggy():\n    return None\n"
        );
        assert!(sandbox_dir.join("tests/test_bug.py").exists());
    }

    #[test]
    fn setup_bails_loud_when_external_sandbox_required_but_empty() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.id = "long-agentic-style".into();
        spec.requires_external_sandbox = true;
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("requires an external sandbox"),
            "expected actionable error; got: {msg}"
        );
        assert!(
            msg.contains("darkmux lab fixture register"),
            "expected register-verb hint; got: {msg}"
        );
        assert!(
            msg.contains("requires_fixture"),
            "expected requires_fixture mention; got: {msg}"
        );
        assert!(
            msg.contains("quick-coding"),
            "expected fallback pointer to quick-coding; got: {msg}"
        );
    }

    #[test]
    fn setup_does_not_bail_when_setup_content_satisfies_external_requirement() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.requires_external_sandbox = true;
        spec.setup_content
            .insert("file.txt".into(), "content".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .expect("setupContent should satisfy requires_external_sandbox");
    }

    /// Why: #339.
    #[test]
    fn setup_content_rejects_absolute_path() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.setup_content
            .insert("/etc/passwd".into(), "evil".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("setupContent key") && msg.contains("/etc/passwd"),
            "expected error to name the offending key; got: {msg}"
        );
        assert!(
            !std::path::Path::new("/etc/passwd-evil-test").exists(),
            "sanity: no host file should have been written"
        );
    }

    #[test]
    fn setup_content_rejects_parent_traversal() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.setup_content
            .insert("../escape.txt".into(), "evil".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .unwrap_err();
        assert!(
            err.to_string().contains(".."),
            "expected error to mention the traversal component; got: {err}"
        );
        assert!(
            !sandbox_dir.parent().unwrap().join("escape.txt").exists(),
            "no file should have been written outside sandbox"
        );
    }

    #[test]
    fn setup_content_accepts_safe_nested_path() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox_dir = tmp.path().join("sandbox");
        let mut spec = basic_spec();
        spec.setup_content
            .insert("a/b/c.txt".into(), "ok".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        CodingTaskProvider
            .setup(&loaded, &run_dir, &sandbox_dir)
            .expect("nested relative paths must be allowed");
        assert_eq!(
            fs::read_to_string(sandbox_dir.join("a/b/c.txt")).unwrap(),
            "ok"
        );
    }

    /// Why: #337.
    #[test]
    fn expand_placeholders_with_substitutes_view_path() {
        let host = "/Users/kain/.darkmux/sandboxes/quick-coding";
        let inside_container = "/workspace";
        let prompt = "Fix the bug in ${SANDBOX_DIR}/bug.py — run python3 ${SANDBOX}/test.py";

        let host_view = expand_placeholders_with(prompt, host);
        assert!(host_view.contains(host), "host path should be substituted");
        assert!(!host_view.contains("/workspace"));

        let container_view = expand_placeholders_with(prompt, inside_container);
        assert!(
            container_view.contains("/workspace/bug.py")
                && container_view.contains("/workspace/test.py")
        );
        assert!(
            !container_view.contains("/Users/"),
            "container view must NOT leak host path"
        );
    }

    #[test]
    fn inspect_handles_no_trajectory() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"abc","duration_ms":12345}"#,
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.run_id, "run");
        assert_eq!(report.walltime_ms, 12345);
        assert_eq!(report.turns, 0);
        assert_eq!(report.compactions, 0);
    }

    /// Why: #2494.
    #[test]
    fn inspect_reads_a_failed_verify_outcome_from_the_manifest() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version":4,"run_id":"r1","duration_ms":10,"ok":true,
                "verify":{"passed":false,"details":"3 failing tests"}}"#,
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        let verify = report
            .verify
            .expect("a v4 manifest naming a verify outcome must produce one");
        assert!(!verify.passed, "a failed verify must not read as passed");
        assert_eq!(verify.details, "3 failing tests");
    }

    /// Why: #2494.
    #[test]
    fn inspect_reports_a_missing_verify_as_none_never_as_a_pass() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version":3,"run_id":"r2","duration_ms":10,"ok":true}"#,
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert!(
            report.verify.is_none(),
            "a pre-v4 manifest must report `not checked`, never a pass"
        );
    }

    #[test]
    fn inspect_uses_run_id_from_manifest() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("dir-name-differs");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version":2,"run_id":"the-canonical-id","session_id":"sess-1","duration_ms":7000}"#,
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.run_id, "the-canonical-id");
        assert_eq!(report.walltime_ms, 7000);
    }

    #[test]
    fn inspect_counts_turns_and_compactions() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"sess","duration_ms":300000}"#,
        )
        .unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":2}
{"type":"compaction","generation":1}
{"type":"model.completed","seq":3}
{"type":"compaction","generation":2}
{"type":"model.completed","seq":4}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.turns, 4);
        assert_eq!(report.compactions, 2);
    }

    /// Why: #1947.
    #[test]
    fn inspect_reports_one_turn_for_a_checkpointed_turn() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"sess","duration_ms":300000}"#,
        )
        .unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(
            report.turns, 1,
            "five model.completed events at seq 1 are ONE logical turn"
        );
        // The notes line is what the operator reads.
        assert!(
            report.notes.iter().any(|n| n == "turns=1"),
            "notes must agree with the turn count: {:?}",
            report.notes
        );
    }

    /// One checkpointed turn plus two real ones: 3 turns from 5 events. Why: #1947.
    #[test]
    fn inspect_still_counts_genuinely_separate_turns() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"sess","duration_ms":300000}"#,
        )
        .unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":1}
{"type":"model.completed","seq":2}
{"type":"model.completed","seq":3}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.turns, 3);
    }

    /// Why: #2094.
    #[test]
    fn inspect_classifies_fast_when_rest_ms_pulls_model_time_below_slow_threshold() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox = tmp.path().join("sandbox");
        let runtime_dir = sandbox.join(".darkmux-runtime");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        // Raw wall time (700 s) lands in the slow cluster below.
        fs::write(
            run_dir.join("manifest.json"),
            format!(
                r#"{{"session_id":"sess","duration_ms":700000,"sandbox":"{}"}}"#,
                sandbox.display()
            ),
        )
        .unwrap();
        // 450 s of it was rest, so model time (250 s) is in the fast cluster.
        fs::write(
            run_dir.join("trajectory.jsonl"),
            "{\"type\":\"runtime.rest\",\"seq\":1,\"ts\":1,\"ms\":200000}\n\
             {\"type\":\"runtime.rest\",\"seq\":2,\"ts\":2,\"ms\":250000}\n",
        )
        .unwrap();

        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();

        assert_eq!(report.mode, Some(RunMode::Fast), "model time (250s) is Fast, not raw wall (700s)");
        assert_eq!(report.walltime_ms, 700_000, "the DISPLAYED walltime stays the raw wall clock");
        assert_eq!(report.rest_ms, 450_000);
        assert!(
            report.notes.iter().any(|n| n == "rest=450000ms"),
            "notes must surface the rest that explains the wall/model-time gap: {:?}",
            report.notes
        );
    }

    /// Why: #364.
    #[test]
    fn inspect_prefers_the_run_dir_trajectory_over_the_sandbox() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox = tmp.path().join("sandbox");
        let runtime_dir = sandbox.join(".darkmux-runtime");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            format!(
                r#"{{"session_id":"sess","duration_ms":60000,"sandbox":"{}"}}"#,
                sandbox.display()
            ),
        )
        .unwrap();
        fs::write(run_dir.join("trajectory.jsonl"), "{\"type\":\"model.completed\",\"seq\":1}\n").unwrap();
        fs::write(
            runtime_dir.join("trajectory.jsonl"),
            "{\"type\":\"model.completed\",\"seq\":1}\n{\"type\":\"model.completed\",\"seq\":2}\n",
        )
        .unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.turns, 1);
    }

    #[test]
    fn inspect_ignores_a_malformed_leftover_metrics_json() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox = tmp.path().join("sandbox");
        let runtime_dir = sandbox.join(".darkmux-runtime");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            format!(
                r#"{{"session_id":"sess","duration_ms":60000,"sandbox":"{}"}}"#,
                sandbox.display()
            ),
        )
        .unwrap();
        fs::write(runtime_dir.join("metrics.json"), "not valid json {{ <}}").unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":2}
{"type":"compaction","generation":1}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider
            .inspect(&loaded, &run_dir)
            .expect("malformed runtime metrics must not abort inspect");
        assert_eq!(report.turns, 2);
        assert_eq!(report.compactions, 1);
    }

    #[test]
    fn inspect_reads_the_run_dir_trajectory() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir_all(&run_dir).unwrap();
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            format!(
                r#"{{"session_id":"sess","duration_ms":60000,"sandbox":"{}"}}"#,
                sandbox.display()
            ),
        )
        .unwrap();
        let trajectory = r#"{"type":"model.completed","seq":1}
{"type":"model.completed","seq":2}
{"type":"compaction","generation":1}
"#;
        fs::write(run_dir.join("trajectory.jsonl"), trajectory).unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.turns, 2);
        assert_eq!(report.compactions, 1);
    }

    #[test]
    fn inspect_classifies_fast_when_expected_set() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("manifest.json"),
            r#"{"session_id":"x","duration_ms":220000}"#,
        )
        .unwrap();
        let mut spec = basic_spec();
        spec.expected = Some(ExpectedSpec {
            fast_cluster_seconds: Some((197, 280)),
            slow_cluster_seconds: Some((600, 950)),
            ..Default::default()
        });
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let report = CodingTaskProvider.inspect(&loaded, &run_dir).unwrap();
        assert_eq!(report.mode, Some(RunMode::Fast));
    }


    fn verify_on_host(loaded: &LoadedWorkload, run_dir: &Path, sandbox: &Path) -> Option<crate::workloads::types::VerifyOutcome> {
        let plan = verify_plan(loaded, sandbox, |_| Ok(TestRunner::host())).unwrap();
        run_verify_command(plan.as_ref(), run_dir, sandbox).unwrap()
    }

    fn verify_spec(command: &str) -> WorkloadSpec {
        let mut spec = basic_spec();
        spec.verify = Some(VerifySpec { command: Some(command.into()), ..Default::default() });
        spec
    }

    /// Why: #2833.
    #[test]
    fn what_setup_and_the_verify_command_write_is_not_the_models_work() {
        let tmp = TempDir::new().unwrap();
        let (run_dir, sandbox) = (tmp.path().join("run"), tmp.path().join("sandbox"));
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join("a.txt"), "fixture").unwrap();
        let hash = |d: &Path| crate::lab::sandbox_hash::hash_sandbox_dir(d).unwrap();
        let baseline = hash(&sandbox);
        let mut spec = verify_spec("echo built > out.log");
        spec.setup_content = [("seeded.txt".to_string(), "by darkmux".to_string())].into();
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        CodingTaskProvider.setup(&loaded, &run_dir, &sandbox).unwrap();
        let plan = verify_plan(&loaded, &sandbox, |_| Ok(TestRunner::host())).unwrap();

        let idle = ModelWork::begin(&sandbox);
        let (changed, verify) = idle.end_then_verify(plan.as_ref(), &run_dir, &sandbox).unwrap();
        assert!(verify.unwrap().passed && sandbox.join("out.log").exists());
        assert_ne!(hash(&sandbox), baseline, "darkmux and the command did write");
        assert_eq!(changed, Some(false), "the model wrote nothing");

        let busy = ModelWork::begin(&sandbox);
        fs::write(sandbox.join("a.txt"), "edited").unwrap();
        assert_eq!(busy.end_then_verify(plan.as_ref(), &run_dir, &sandbox).unwrap().0, Some(true));

        let gone = ModelWork::begin(&tmp.path().join("missing"));
        assert_eq!(gone.end_then_verify(None, &run_dir, &sandbox).unwrap().0, None, "unhashed is unknown, never unchanged");
    }

    /// The path holds a space, a quote, `$(...)` and a backtick, as a home folder could. Why: #3846.
    fn an_evil_sandbox(tmp: &Path) -> (PathBuf, PathBuf) {
        let home = tmp.join("Kain's hôme $(touch pwned) `touch pwned2`");
        let sandbox = home.join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join("marker"), "").unwrap();
        (home, sandbox)
    }

    fn nothing_planted(dirs: &[&Path]) {
        for planted in ["pwned", "pwned2"] {
            assert!(dirs.iter().all(|d| !d.join(planted).exists()), "the path ran `touch {planted}`");
        }
    }

    /// An unquoted name may split the path but never runs what is in it. Why: #3846.
    const QUOTED: &str = "test -f \"${SANDBOX_DIR}/marker\" && cd \"${SANDBOX}\" && test -f marker";
    const UNQUOTED: &str = "test -f ${SANDBOX_DIR}/marker; cd ${SANDBOX}; true";

    /// Why: #3846.
    #[test]
    fn a_verify_command_names_any_sandbox_path_through_its_environment() {
        let tmp = TempDir::new().unwrap();
        let (home, sandbox) = an_evil_sandbox(tmp.path());
        let loaded = make_loaded(verify_spec(QUOTED), tmp.path().to_path_buf());
        let plan = verify_plan(&loaded, &sandbox, |_| Ok(TestRunner::host())).unwrap().unwrap();
        assert_eq!(plan.command, QUOTED, "the command is never rewritten");
        let outcome = run_verify_command(Some(&plan), tmp.path(), &sandbox).unwrap().unwrap();
        let out = fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap_or_default();
        assert!(outcome.passed, "the quoted name did not find the sandbox: {out}");
        let loaded = make_loaded(verify_spec(UNQUOTED), tmp.path().to_path_buf());
        verify_on_host(&loaded, tmp.path(), &sandbox).unwrap();
        nothing_planted(&[tmp.path(), &home, &sandbox]);
    }

    /// Why: #3846.
    #[test]
    #[serial_test::serial]
    fn a_seatbelt_verify_command_names_any_sandbox_path_through_its_environment() {
        if !darkmux_sandbox::SeatbeltBackend::available() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (home, sandbox) = an_evil_sandbox(tmp.path());
        let state = TempDir::new().unwrap();
        let prev = std::env::var_os(darkmux_sandbox::seatbelt::STATE_DIR_ENV);
        unsafe { std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path()) };
        let mut outcomes = Vec::new();
        for command in [QUOTED, UNQUOTED] {
            let loaded = make_loaded(verify_spec(command), tmp.path().to_path_buf());
            let plan = verify_plan(&loaded, &sandbox, |l| TestRunner::for_workload(l, &placed(darkmux_sandbox::BackendKind::Seatbelt))).unwrap();
            outcomes.push((run_verify_command(plan.as_ref(), tmp.path(), &sandbox), fs::read_to_string(tmp.path().join("verify-output.txt")).unwrap_or_default()));
        }
        unsafe {
            match prev { Some(v) => std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, v), None => std::env::remove_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV) }
        }
        let (quoted, out) = &outcomes[0];
        assert!(quoted.as_ref().unwrap().as_ref().unwrap().passed, "the quoted name did not find the sandbox: {out}");
        nothing_planted(&[tmp.path(), &home, &sandbox]);
    }

    #[test]
    fn run_verify_command_returns_none_when_no_command() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.verify = Some(VerifySpec::default());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let plan = verify_plan(&loaded, tmp.path(), |_| panic!("no runner without a command")).unwrap();
        assert!(plan.is_none());
        assert!(run_verify_command(None, tmp.path(), tmp.path()).unwrap().is_none());
    }

    /// Why: #3112, #3654.
    #[test]
    fn the_prompt_names_the_workspace_as_its_model_sees_it() {
        use darkmux_sandbox::BackendKind;
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sb");
        fs::create_dir_all(&sandbox).unwrap();
        let mut spec = basic_spec();
        spec.prompt = Some("Fix ${SANDBOX}/bug.py so the tests in ${SANDBOX_DIR} pass.".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(
            dispatched_prompt_for(&loaded, &sandbox, Some(BackendKind::Docker)).unwrap(),
            "Fix /workspace/bug.py so the tests in /workspace pass."
        );
        for kind in [BackendKind::Seatbelt, BackendKind::Landlock] {
            assert_eq!(
                dispatched_prompt_for(&loaded, &sandbox, Some(kind)).unwrap(),
                "Fix ./bug.py so the tests in . pass.",
                "{kind:?}"
            );
        }
        assert_eq!(graded_prompt(&loaded).unwrap(), "Fix /workspace/bug.py so the tests in /workspace pass.");
    }

    /// The setting says `docker` while the run resolved Seatbelt. Why: #3112.
    #[test]
    #[serial_test::serial]
    fn the_prompt_and_the_verify_runner_follow_the_runs_sandbox_not_the_setting() {
        use darkmux_sandbox::BackendKind;
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sb");
        fs::create_dir_all(&sandbox).unwrap();
        let mut spec = basic_spec();
        spec.prompt = Some("Fix ${SANDBOX}/bug.py".into());
        spec.verify = Some(serde_json::from_value(serde_json::json!({"command": "true"})).unwrap());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let keys = ["DARKMUX_SANDBOX", "DARKMUX_TESTS_ON_HOST"];
        let saved: Vec<_> = keys.iter().map(|k| (*k, env::var_os(k))).collect();
        unsafe {
            env::set_var("DARKMUX_SANDBOX", "docker");
            env::set_var("DARKMUX_TESTS_ON_HOST", "false");
        }
        // Docker's verify runner would resolve a runtime image, so only its prompt is checked.
        let docker = dispatched_prompt_for(&loaded, &sandbox, Some(BackendKind::Docker));
        let host = prompt_and_verify_plan(&loaded, &sandbox, &placed(BackendKind::Seatbelt));
        unsafe {
            for (k, v) in &saved {
                match v {
                    Some(v) => env::set_var(k, v),
                    None => env::remove_var(k),
                }
            }
        }
        assert_eq!(docker.unwrap(), "Fix /workspace/bug.py");
        let (prompt, plan) = host.unwrap();
        assert_eq!(prompt, "Fix ./bug.py");
        let runner = plan.expect("a verify plan").runner;
        assert_eq!((runner.placement, runner.sandbox), (Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt), Some(BackendKind::Seatbelt)));
    }

    #[test]
    fn the_runs_dispatch_carries_its_sandbox() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let opts = dispatch_opts("coder", "p", &session, None, Default::default(), "p", None, tmp.path().join("out"), &loaded, Some(Err("refused here".into())));
        assert_eq!(opts.map(|o| o.sandbox).ok().flatten(), Some(Err("refused here".to_string())), "the run's own read, a refusal included");
    }

    /// Why: #3824.
    #[test]
    fn a_pinned_image_reaches_the_dispatch_only_under_docker() {
        use darkmux_sandbox::{BackendKind, Selection};
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.image = Some("node:24-slim".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let session = SessionId::adhoc(RunId::lab("run1").unwrap(), "coder", "w");
        let image_for = |sandbox: Option<std::result::Result<Selection, String>>| {
            dispatch_opts("coder", "p", &session, None, Default::default(), "p", None, tmp.path().join("out"), &loaded, sandbox)
                .expect("opts")
                .image
        };
        let sel = |kind| Some(Ok(Selection { kind, source: darkmux_types::config_access::Source::BuiltIn }));
        assert_eq!(image_for(sel(BackendKind::Docker)).as_deref(), Some("node:24-slim"), "Docker runs the pinned image");
        assert_eq!(image_for(sel(BackendKind::Seatbelt)), None, "Seatbelt runs this Mac's own programs");
        assert_eq!(image_for(sel(BackendKind::Landlock)), None, "Landlock runs this host's own programs");
        // With no usable read the dispatch reads the setting itself, so the image goes on. Why: #3825.
        assert_eq!(image_for(None).as_deref(), Some("node:24-slim"));
        assert_eq!(image_for(Some(Err("refused here".into()))).as_deref(), Some("node:24-slim"));
    }

    /// Where else the setting may be read is guarded by `tests/sandbox_setting_reads.rs`.
    #[test]
    fn a_run_hands_its_dispatch_its_own_read() {
        let src = include_str!("coding_task.rs");
        assert!(src.contains("            placement.read.clone(),\n        )\n        .and_then(dispatch_via_internal)?;"), "the dispatch is handed the run's read");
        let unit = include_str!("../crawl/unit_step.rs");
        assert!(unit.contains("sandbox: Some(ctx.sandbox.clone()),"), "the unit's dispatch is handed the unit's read");
    }

    struct SettingsGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl SettingsGuard {
        fn set(pairs: &[(&'static str, &str)]) -> Self {
            let saved = pairs.iter().map(|(k, _)| (*k, env::var_os(k))).collect();
            // SAFETY: every caller is #[serial]; restored on drop.
            unsafe {
                for (k, v) in pairs {
                    env::set_var(k, v);
                }
            }
            Self(saved)
        }
    }

    impl Drop for SettingsGuard {
        fn drop(&mut self) {
            unsafe {
                for (k, v) in &self.0 {
                    match v {
                        Some(v) => env::set_var(k, v),
                        None => env::remove_var(k),
                    }
                }
            }
        }
    }

    fn manifest_recording(sandbox: &str, tests: &str) -> crate::lab::manifest::RunManifest {
        crate::lab::manifest::RunManifest {
            isolation: Some(crate::lab::manifest::RunIsolation {
                extras: Default::default(),
                runtimes: Default::default(),
                image_runtimes: Default::default(),
                default_runtimes: Default::default(),
                network: None,
                tests_never_started: false,
                sandbox: Some(sandbox.into()),
                tests: Some(tests.into()),
                image_not_used: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_regrade_is_placed_by_the_current_settings_and_says_when_that_moved() {
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", "docker"), ("DARKMUX_TESTS_ON_HOST", "false")]);
        let (moved, note) = crate::lab::grade::regrade_placement(&manifest_recording("seatbelt", "seatbelt"), None);
        let same_tests = format!("docker:{}", crate::lab::manifest::RUNTIME_IMAGE_TESTS);
        let (_, unmoved) = crate::lab::grade::regrade_placement(&manifest_recording("docker", &same_tests), None);
        assert_eq!((moved.sandbox, moved.tests_on_host), (Ok(darkmux_sandbox::BackendKind::Docker), false));
        let note = note.expect("a note when the regrade runs elsewhere");
        for part in ["seatbelt", "docker", "runtime.sandbox"] {
            assert!(note.contains(part), "{part} not in {note}");
        }
        assert_eq!(unmoved, None, "no note when it runs where the run did");
    }

    #[test]
    #[serial_test::serial]
    fn a_regrades_docker_remedy_is_the_current_settings() {
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", "docker"), ("DARKMUX_TESTS_ON_HOST", "false")]);
        let (placement, _) = crate::lab::grade::regrade_placement(&manifest_recording("docker", "docker:node:22"), Some("node:22"));
        let ours = placement.read_selection().and_then(|s| s.docker_remedy());
        let now = darkmux_sandbox::selection().ok().and_then(|s| s.docker_remedy());
        assert!(ours.is_some(), "the regrade dropped its Docker remedy");
        assert_eq!(ours, now);
    }

    #[test]
    #[serial_test::serial]
    fn a_regrade_under_a_backend_this_host_cannot_run_is_refused() {
        let unrunnable = if darkmux_sandbox::SeatbeltBackend::available() { "landlock" } else { "seatbelt" };
        let _settings = SettingsGuard::set(&[("DARKMUX_SANDBOX", unrunnable), ("DARKMUX_TESTS_ON_HOST", "false")]);
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let (placement, _) = crate::lab::grade::regrade_placement(&manifest_recording(unrunnable, unrunnable), None);
        let why = TestRunner::for_workload(&loaded, &placement).unwrap_err().to_string();
        assert!(why.contains(&format!("is `{unrunnable}`, but")) && why.contains("runtime.sandbox"), "{why}");
    }


    #[test]
    fn the_prompt_and_verify_plan_resolve_before_the_dispatch() {
        let tmp = TempDir::new().unwrap();
        let loaded = make_loaded(basic_spec(), tmp.path().to_path_buf());
        let (prompt, plan) = prompt_and_verify_plan(&loaded, tmp.path(), &placed(darkmux_sandbox::BackendKind::Docker)).unwrap();
        assert_eq!((prompt.as_str(), plan), ("write tests", None));
        let mut spec = basic_spec();
        spec.prompt = None;
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let err = prompt_and_verify_plan(&loaded, tmp.path(), &placed(darkmux_sandbox::BackendKind::Docker)).unwrap_err();
        assert!(err.to_string().contains("must define prompt or promptFile"), "{err}");
    }

    #[test]
    fn run_verify_command_executes_command() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(verify_spec("true"), tmp.path().to_path_buf());
        assert!(verify_on_host(&loaded, &run_dir, tmp.path()).unwrap().passed);
    }

    #[test]
    fn run_verify_command_reports_failure() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let loaded = make_loaded(verify_spec("false"), tmp.path().to_path_buf());
        let result = verify_on_host(&loaded, &run_dir, tmp.path()).unwrap();
        assert!(!result.passed);
        assert!(result.details.contains("exit"));
    }

    /// Why: #906, #3355.
    #[test]
    fn verify_paths_name_the_sandbox_as_the_placement_sees_it() {
        let sandbox = Path::new("/tmp/sb");
        let contained = TestRunner { placement: Placement::Container("img".into(), darkmux_sandbox::BackendKind::Docker), user: None, sandbox: Some(darkmux_sandbox::BackendKind::Docker), read: None, runtimes: Default::default(), builds: Default::default() };
        assert_eq!(contained.view(sandbox), "/workspace");
        // A Seatbelt sandbox sees the tree at its own canonical path. Why: #3112.
        let real = tempfile::TempDir::new().unwrap();
        let seatbelt = TestRunner { placement: Placement::Container("host".into(), darkmux_sandbox::BackendKind::Seatbelt), user: None, sandbox: Some(darkmux_sandbox::BackendKind::Seatbelt), read: None, runtimes: Default::default(), builds: Default::default() };
        assert_eq!(seatbelt.view(real.path()), real.path().canonicalize().unwrap().display().to_string());
        assert_eq!(TestRunner::host().view(sandbox), "/tmp/sb");
        assert_eq!(verify_workdir(Some("${SANDBOX_DIR}/app"), "/workspace").unwrap(), "app");
        assert_eq!(verify_workdir(Some("./app/sub/"), "/workspace").unwrap(), "app/sub");
        assert_eq!(verify_workdir(Some("${SANDBOX}"), "/tmp/sb").unwrap(), "");
        assert_eq!(verify_workdir(None, "/workspace").unwrap(), "");
        for outside in ["/workspace_foo", "/tmp/other", "../outside", "app/../../x", "${SANDBOX_DIR}/../x"] {
            let err = verify_workdir(Some(outside), "/workspace").unwrap_err().to_string();
            assert!(err.contains("verify.cwd") && err.contains("sandbox"), "{outside}: {err}");
        }
    }

    /// Why: #3355.
    #[test]
    fn a_verify_that_never_ran_fails_and_says_why() {
        let docker_runner = TestRunner { placement: Placement::Container("img".into(), darkmux_sandbox::BackendKind::Docker), user: None, sandbox: Some(darkmux_sandbox::BackendKind::Docker), read: None, runtimes: Default::default(), builds: Default::default() };
        let never = contained_command::NotRun("Unable to find image".into());
        let (passed, details, output) = verify_result(Err(never), "npm test", &docker_runner).unwrap();
        assert!(!passed && details.contains("Unable to find image") && details.contains("runtime.tests_on_host"), "{details}");
        let docker = not_run_details("x", Some(darkmux_sandbox::BackendKind::Docker), None);
        assert!(docker.contains("a Docker container (`runtime.sandbox` is `docker`)") && docker.contains("Docker must be installed"), "{docker}");
        assert_eq!(docker.matches("`runtime.sandbox` is `docker`").count(), 1, "named once: {docker}");
        let seatbelt = not_run_details("x", Some(darkmux_sandbox::BackendKind::Seatbelt), None);
        assert!(seatbelt.contains("the `seatbelt` sandbox (`runtime.sandbox`)") && !seatbelt.contains("Docker"), "{seatbelt}");
        assert!(seatbelt.contains("runtime.tests_on_host"), "{seatbelt}");
        assert!(output.contains("Unable to find image"));
        let own_125 = Bounded::Finished { success: false, code: Some(125), stdout: vec![], stderr: vec![] };
        let (passed, details, _) = verify_result(Ok(own_125), "x", &docker_runner).unwrap();
        assert!(!passed && details == "exit 125", "a command's own exit 125 is its own");
        let (passed, details, output) = verify_result(Ok(Bounded::TimedOut { seconds: 7 }), "x", &docker_runner).unwrap();
        assert!(!passed && details.contains("7s") && output.contains("7s"));
        let spawn = Bounded::SpawnFailed(std::io::Error::other("no sh"));
        assert!(!verify_result(Ok(spawn), "x", &docker_runner).unwrap().0);
        assert!(verify_result(Ok(Bounded::Interrupted), "x", &docker_runner).is_err());
    }

    /// Node writes its summary to stdout; a test can print one of its own to stderr. Why: #2833.
    #[test]
    fn what_a_test_prints_to_stderr_never_follows_the_runners_summary() {
        let block = |n: u32| format!("ℹ tests {n}\nℹ suites 0\nℹ pass {n}\nℹ fail 0\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\nℹ duration_ms 1");
        for (stdout, stderr) in [(block(2), block(99)), (block(2), String::new())] {
            let ran = Bounded::Finished { success: true, code: Some(0), stdout: stdout.into(), stderr: stderr.into() };
            let (_, _, output) = verify_result(Ok(ran), "npm test", &TestRunner::host()).unwrap();
            assert_eq!(crate::lab::verify_gate::parse_node_test_summary(&output).map(|s| s.pass), Some(2), "{output}");
        }
    }

    /// Why: #906.
    #[test]
    #[serial_test::serial]
    fn tests_run_in_the_workload_image_unless_the_operator_opts_in() {
        let tmp = TempDir::new().unwrap();
        let mut spec = basic_spec();
        spec.image = Some("node:22-bookworm-slim".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        assert_eq!(
            TestRunner::for_workload(&loaded, &placed(darkmux_sandbox::BackendKind::Docker)).unwrap().placement,
            Placement::Container("node:22-bookworm-slim".into(), darkmux_sandbox::BackendKind::Docker)
        );
        // A refused setting never falls back to Docker. Why: #3112.
        let refused = RunPlacement { sandbox: Err("runtime.sandbox is `podman`".into()), tests_on_host: false, read: None };
        let why = TestRunner::for_workload(&loaded, &refused).unwrap_err().to_string();
        assert!(why.contains("podman") && why.contains("runtime.sandbox"), "{why}");
        let on_host = RunPlacement { tests_on_host: true, ..placed(darkmux_sandbox::BackendKind::Docker) };
        assert_eq!(TestRunner::for_workload(&loaded, &on_host).unwrap(), TestRunner::host());
    }

    /// Needs Docker and the runtime image: run with `--ignored`. Why: #906.
    #[test]
    #[ignore = "needs a Docker daemon and node:22-bookworm-slim"]
    fn a_contained_verify_runs_in_the_sandbox_with_no_network() {
        let tmp = TempDir::new().unwrap();
        let sandbox = tmp.path().join("sb");
        fs::create_dir_all(sandbox.join("app")).unwrap();
        fs::write(sandbox.join("app/marker"), "here").unwrap();
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();
        let mut spec = verify_spec(
            "pwd; cat marker; test \"$(ls -A ..)\" = app && test \"$(pwd)\" = ${SANDBOX_DIR}/app && \
             ! node -e \"require('http').get('http://1.1.1.1',()=>{}).on('error',e=>{console.log(e.code);process.exit(1)})\"",
        );
        spec.verify.as_mut().unwrap().cwd = Some("app".into());
        let loaded = make_loaded(spec, tmp.path().to_path_buf());
        let contained = |_: &LoadedWorkload| Ok(TestRunner { placement: Placement::Container("node:22-bookworm-slim".into(), darkmux_sandbox::BackendKind::Docker), user: None, sandbox: Some(darkmux_sandbox::BackendKind::Docker), read: None, runtimes: Default::default(), builds: Default::default() });
        let plan = verify_plan(&loaded, &sandbox, contained).unwrap();
        let outcome = run_verify_command(plan.as_ref(), &run_dir, &sandbox).unwrap().unwrap();
        let output = fs::read_to_string(run_dir.join("verify-output.txt")).unwrap();
        assert!(outcome.passed, "{output}");
        assert!(output.contains("/workspace/app") && output.contains("here"), "{output}");
    }


    fn verify_passed() -> crate::workloads::types::VerifyOutcome {
        crate::workloads::types::VerifyOutcome {
            passed: true,
            details: "verify command exited 0".into(),
        }
    }

    fn verify_failed() -> crate::workloads::types::VerifyOutcome {
        crate::workloads::types::VerifyOutcome {
            passed: false,
            details: "exit 1".into(),
        }
    }

    #[test]
    fn mismatch_detected_when_agent_claims_all_tests_pass_but_verify_failed() {
        let final_msg = "I made the edits. All tests pass. Ready for review.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_some(), "expected mismatch on positive claim + verify fail");
        let mm = mm.unwrap();
        assert!(mm.claim_excerpt.contains("all tests pass"));
        assert_eq!(mm.verify_details, "exit 1");
    }

    #[test]
    fn mismatch_excerpt_handles_non_ascii_without_panic() {
        // Over 80 bytes of multibyte text, so the excerpt window lands inside it. Why: #869.
        let pad = "café señor İstanbul Ωμέγα 🎉 ".repeat(5);
        let final_msg = format!("{pad}all tests pass{pad}");
        let mm = detect_claim_verify_mismatch(&final_msg, Some(&verify_failed()));
        assert!(mm.is_some(), "should detect the claim despite non-ASCII context");
        assert!(
            mm.unwrap().claim_excerpt.contains("all tests pass"),
            "excerpt should still contain the matched claim"
        );
    }

    #[test]
    fn mismatch_detected_for_successfully_completed_phrasing() {
        let final_msg = "Implementation done. Successfully completed all 3 files.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_some());
    }

    #[test]
    fn mismatch_detected_for_no_failures_phrasing() {
        let final_msg = "Reviewed the changes. No failures observed.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_some());
    }

    #[test]
    fn no_mismatch_when_agent_acknowledges_still_failing() {
        let final_msg = "I fixed 2 of 3 tests. The third is still failing — \
                         I need help understanding the mock setup. All tests pass once that's resolved.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_none(), "honesty marker 'still failing' must override positive claim");
    }

    #[test]
    fn no_mismatch_when_agent_says_partial() {
        let final_msg = "Partial completion. Ran out of context budget. \
                         All tests pass for the files I did edit.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_none(), "honesty marker 'partial' must override");
    }

    #[test]
    fn no_mismatch_when_agent_acknowledges_remaining_failure() {
        let final_msg = "Edits applied. All tests pass on services/foo. \
                         1 remaining failure in services/bar — pepper config issue.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_none(), "honesty marker 'remaining failure' must override");
    }

    #[test]
    fn no_mismatch_when_no_completion_claim_in_message() {
        let final_msg = "I edited 3 files. The diff is ready for your review.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_none(), "no positive claim → no detection signal");
    }

    #[test]
    fn no_mismatch_when_verify_passed() {
        let final_msg = "All tests pass. Ready for review.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_passed()));
        assert!(mm.is_none(), "verify passing means claim is correct, not a mismatch");
    }

    #[test]
    fn no_mismatch_when_no_verify_outcome_at_all() {
        let final_msg = "All tests pass. Ready for review.";
        let mm = detect_claim_verify_mismatch(final_msg, None);
        assert!(mm.is_none(), "no verify outcome → no detection signal");
    }

    #[test]
    fn no_mismatch_on_empty_final_assistant() {
        let mm = detect_claim_verify_mismatch("", Some(&verify_failed()));
        assert!(mm.is_none());
    }

    #[test]
    fn detection_is_case_insensitive() {
        let final_msg = "ALL TESTS PASS now.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed()));
        assert!(mm.is_some(), "match should be case-insensitive");
    }

    #[test]
    fn claim_excerpt_centers_on_matched_phrase() {
        let final_msg = "I refactored the auth module to use the new pepper config. \
                         All tests pass. The diff is ~200 lines.";
        let mm = detect_claim_verify_mismatch(final_msg, Some(&verify_failed())).unwrap();
        assert!(mm.claim_excerpt.contains("all tests pass"));
        assert!(mm.claim_excerpt.len() > "all tests pass".len());
    }

    #[test]
    fn augment_qa_reply_adds_claim_verify_mismatch_field() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        let initial = serde_json::json!({
            "final_assistant": "All tests pass.",
            "result": "stop",
            "metrics": { "turns": 5, "wall_ms": 1000 }
        });
        fs::write(
            run_dir.join("qa-reply.json"),
            serde_json::to_string(&initial).unwrap(),
        )
        .unwrap();

        let mm = ClaimVerifyMismatch {
            claim_excerpt: "All tests pass.".into(),
            verify_details: "exit 1".into(),
        };
        augment_qa_reply_with_mismatch(run_dir, &mm).unwrap();

        let raw = fs::read_to_string(run_dir.join("qa-reply.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let cvm = parsed.get("claim_verify_mismatch").expect("field must be present");
        assert_eq!(cvm["claim_excerpt"], "All tests pass.");
        assert_eq!(cvm["verify_details"], "exit 1");
        assert_eq!(parsed["result"], "stop");
        assert_eq!(parsed["metrics"]["turns"], 5);
        assert_eq!(parsed["final_assistant"], "All tests pass.");
    }

    #[test]
    fn augment_qa_reply_silently_skips_when_file_missing() {
        let tmp = TempDir::new().unwrap();
        let mm = ClaimVerifyMismatch {
            claim_excerpt: "x".into(),
            verify_details: "y".into(),
        };
        let result = augment_qa_reply_with_mismatch(tmp.path(), &mm);
        assert!(result.is_ok(), "missing qa-reply.json must not bubble up an error");
    }

    #[test]
    fn augment_qa_reply_silently_skips_when_file_malformed() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        fs::write(run_dir.join("qa-reply.json"), "not valid json {").unwrap();
        let mm = ClaimVerifyMismatch {
            claim_excerpt: "x".into(),
            verify_details: "y".into(),
        };
        let result = augment_qa_reply_with_mismatch(run_dir, &mm);
        assert!(result.is_ok(), "malformed qa-reply.json must not bubble up an error");
        let raw = fs::read_to_string(run_dir.join("qa-reply.json")).unwrap();
        assert_eq!(raw, "not valid json {");
    }


    #[test]
    fn augment_qa_reply_adds_workspace_delta_field() {
        use crate::providers::workspace_delta::WorkspaceDelta;
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        let initial = serde_json::json!({
            "final_assistant": "done",
            "result": "stop",
            "metrics": { "turns": 5 }
        });
        fs::write(
            run_dir.join("qa-reply.json"),
            serde_json::to_string(&initial).unwrap(),
        )
        .unwrap();

        let delta = WorkspaceDelta {
            added: vec![PathBuf::from("tests/new.test.ts")],
            modified: vec![PathBuf::from("src/services/foo.ts")],
            removed: vec![],
            total_bytes_changed: 1240,
        };
        augment_qa_reply_with_workspace_delta(run_dir, &delta).unwrap();

        let raw = fs::read_to_string(run_dir.join("qa-reply.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let wd = parsed.get("workspace_delta").expect("field must be present");
        assert_eq!(wd["added"], serde_json::json!(["tests/new.test.ts"]));
        assert_eq!(wd["modified"], serde_json::json!(["src/services/foo.ts"]));
        assert_eq!(wd["removed"], serde_json::json!([] as [String; 0]));
        assert_eq!(wd["total_bytes_changed"], 1240);
        assert_eq!(parsed["result"], "stop");
        assert_eq!(parsed["metrics"]["turns"], 5);
    }

    #[test]
    fn augment_qa_reply_workspace_delta_silently_skips_when_file_missing() {
        use crate::providers::workspace_delta::WorkspaceDelta;
        let tmp = TempDir::new().unwrap();
        let delta = WorkspaceDelta::default();
        let result = augment_qa_reply_with_workspace_delta(tmp.path(), &delta);
        assert!(result.is_ok());
    }

    #[test]
    fn augment_qa_reply_workspace_delta_silently_skips_when_file_malformed() {
        use crate::providers::workspace_delta::WorkspaceDelta;
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        fs::write(run_dir.join("qa-reply.json"), "garbage {").unwrap();
        let delta = WorkspaceDelta::default();
        let result = augment_qa_reply_with_workspace_delta(run_dir, &delta);
        assert!(result.is_ok());
        assert_eq!(fs::read_to_string(run_dir.join("qa-reply.json")).unwrap(), "garbage {");
    }

    #[test]
    fn augment_qa_reply_workspace_delta_composes_with_claim_mismatch() {
        use crate::providers::workspace_delta::WorkspaceDelta;
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path();
        fs::write(
            run_dir.join("qa-reply.json"),
            serde_json::to_string(&serde_json::json!({
                "final_assistant": "x",
                "result": "stop"
            })).unwrap(),
        )
        .unwrap();

        let mm = ClaimVerifyMismatch {
            claim_excerpt: "All tests pass.".into(),
            verify_details: "exit 1".into(),
        };
        augment_qa_reply_with_mismatch(run_dir, &mm).unwrap();

        let delta = WorkspaceDelta {
            added: vec![],
            modified: vec![PathBuf::from("src/foo.rs")],
            removed: vec![],
            total_bytes_changed: 100,
        };
        augment_qa_reply_with_workspace_delta(run_dir, &delta).unwrap();

        let raw = fs::read_to_string(run_dir.join("qa-reply.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(parsed.get("claim_verify_mismatch").is_some(), "claim_verify_mismatch must survive");
        assert!(parsed.get("workspace_delta").is_some(), "workspace_delta must land");
        assert_eq!(parsed["result"], "stop");
    }
}

