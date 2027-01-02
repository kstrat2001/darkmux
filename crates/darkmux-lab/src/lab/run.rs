
use crate::lab::artifact_dirs;
use crate::lab::cow_clone::{cow_clone_dir_excluding, real_source};
use crate::lab::lifecycle;
use crate::lab::manifest::{ManifestFixture, RunManifest, LOOP_CHANGES, MANIFEST_FILE};
use darkmux_types::session_id::{RunId, SessionId};
use crate::lab::paths::{self, ResolveScope};
use crate::lab::sandbox_hash::hash_sandbox_dir;
use darkmux_profiles::engine;
use darkmux_profiles::profiles::{get_profile, load_registry};
use crate::workloads::load::{list_available, load};
use crate::workloads::registry::with_provider;
use anyhow::{anyhow, Context, Result};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct RunOpts {
    pub workload_id: String,
    pub profile_name: Option<String>,
    pub runs: u32,
    pub config_path: Option<String>,
    pub quiet: bool,
    /// Loop lab only; `None` leaves the profile's compaction as it is. Why: #986.
    pub loop_override: Option<crate::lab::loop_report::LoopCompactionOverride>,
    /// Spliced in front of the workload's prompt: the loop lab's with-context arm. Why: #1004.
    pub inject_context: Option<String>,
    /// The caps the loop verb set for this process, by flag name; the dispatch reads the values from the live settings.
    pub loop_caps: Vec<&'static str>,
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub run_id: String,
    /// Created by this run alone. Why: #2981.
    pub run_dir: std::path::PathBuf,
    /// The dispatch's outcome only; the verify's is `verify_passed`. Why: #2494.
    pub ok: bool,
    /// `None` when the workload declares no verify. Why: #2982.
    pub verify_passed: Option<bool>,
    /// By the model itself; `None` when it was not hashed. Why: #2833.
    pub sandbox_changed: Option<bool>,
    pub duration_ms: u128,
    pub notes: Vec<String>,
    /// Set when the provider raised an error instead of returning a result; `ok` is then false. Why: #2986.
    pub provider_error: Option<String>,
    /// The runtime's `escalation_*` result: `ok` is false, yet the run did not error. Why: #3039.
    pub escalation: Option<String>,
}

impl RunOutcome {
    /// The provider returned a result, so the timing and verify are real measurements. Why: #2986.
    pub fn completed(&self) -> bool {
        self.provider_error.is_none()
    }

    /// Read this, not `ok`, to label a run: `ok` is false for an escalation and an error alike. Why: #3039.
    pub fn end(&self) -> crate::lab::dispatch_end::DispatchEnd {
        crate::lab::dispatch_end::DispatchEnd::recorded(self.escalation.as_deref(), self.ok)
    }

    pub fn verify_failed(&self) -> bool {
        self.verify_passed == Some(false)
    }

    /// `ok` alone would let a run whose tests failed read green. Why: #2494.
    pub fn passed(&self) -> bool {
        self.ok && !self.verify_failed()
    }
}

pub fn batch_summary(outcomes: &[RunOutcome]) -> String {
    let completed = outcomes.iter().filter(|o| o.completed()).count();
    let escalated = outcomes.iter().filter(|o| o.escalation.is_some()).count();
    let escalated = if escalated > 0 { format!(", {escalated} escalated") } else { String::new() };
    format!(
        "{} run(s): {completed} completed, {} errored{escalated}",
        outcomes.len(),
        outcomes.len() - completed
    )
}

/// The one exit gate for every lab verb that runs workloads; an escalated run exits 1 too. Why: #2982.
pub fn exit_code(outcomes: &[RunOutcome]) -> i32 {
    if outcomes.iter().all(RunOutcome::passed) {
        0
    } else {
        1
    }
}

/// Any other provider would ignore these keys and run as if it had been checked. Why: #3350.
fn refuse_keys_another_provider_ignores(loaded: &crate::workloads::types::LoadedWorkload) -> Result<()> {
    let w = &loaded.manifest.workload;
    // The grader is wired into the coding-task provider only. Why: #3353.
    if w.provider != "coding-task" && w.verify.as_ref().is_some_and(|v| v.grade.is_some()) {
        return Err(anyhow!(
            "workload \"{}\": verify.grade is graded for the `coding-task` provider only so far; this workload's provider is `{}`",
            w.id,
            w.provider
        ));
    }
    if w.provider == "prompt" {
        return Ok(());
    }
    let set: Vec<&str> = [
        w.reply_room.is_some().then_some("replyRoom"),
        w.verify.as_ref().and_then(|v| v.expect.as_ref()).map(|_| "verify.expect"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if set.is_empty() {
        return Ok(());
    }
    Err(anyhow!(
        "workload \"{}\": {} applies only to the `prompt` provider; this workload's provider is `{}`",
        w.id,
        set.join(" and "),
        w.provider
    ))
}

/// Resolves `promptFile` from `prompt_dir` and inlines the result, so every provider gets the splice. Why: #1004.
fn apply_inject_context(
    loaded: &mut crate::workloads::types::LoadedWorkload,
    ctx: Option<&str>,
    prompt_dir: &Path,
) {
    let Some(ctx) = ctx.filter(|c| !c.trim().is_empty()) else {
        return;
    };
    let base = loaded.manifest.workload.prompt.clone().or_else(|| {
        loaded
            .manifest
            .workload
            .prompt_file
            .as_ref()
            .and_then(|rel| std::fs::read_to_string(prompt_dir.join(rel)).ok())
    });
    if let Some(base) = base {
        loaded.manifest.workload.prompt = Some(format!("{ctx}\n\n{base}"));
        loaded.manifest.workload.prompt_file = None;
    }
}

/// A fixture-bound prompt workload's splice waits for [`workload_for_run`]: its prompt is in the run's own copy.
/// Why: #3350.
fn prepare_workload(loaded: &mut crate::workloads::types::LoadedWorkload, ctx: Option<&str>) -> Result<()> {
    refuse_keys_another_provider_ignores(loaded)?;
    // Refused before any model runs; the anchors wait for the fixture (`check_criteria_anchors`). Why: #3386.
    if let Some(spec) = loaded.manifest.workload.verify.as_ref().and_then(|v| v.grade.as_ref()) {
        crate::lab::grade::check_criteria(spec, None)
            .and_then(|()| crate::lab::grade::check_edits(spec))
            .with_context(|| format!("workload \"{}\"", loaded.manifest.workload.id))?;
    }
    if !context_reads_the_run_copy(loaded) {
        let base_dir = loaded.base_dir.clone();
        apply_inject_context(loaded, ctx, &base_dir);
    }
    Ok(())
}

/// Checked before any model runs; the grader checks them again. Why: #3386.
fn check_criteria_anchors(loaded: &crate::workloads::types::LoadedWorkload, paths: &paths::DarkmuxPaths) -> Result<()> {
    let Some(spec) = loaded.manifest.workload.verify.as_ref().and_then(|v| v.grade.as_ref()) else {
        return Ok(());
    };
    if spec.criteria.is_none() {
        return Ok(());
    }
    let id = &loaded.manifest.workload.id;
    let fixture = resolve_source_sandbox(loaded, paths)?;
    crate::lab::grade::check_criteria(spec, Some(&fixture)).with_context(|| format!("workload \"{id}\""))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Prune {
    /// The `eval_dir` read at the preflight, never re-read: a manifest lost mid-batch must not expose the grader.
    /// Why: #3396.
    Pinned(Option<String>),
    /// Read leniently per run: a stray `.fixture.json` must not block a run bound to no fixture. Why: #3396.
    Unbound,
}

impl Prune {
    fn eval_dir(&self, source: &Path) -> Option<String> {
        match self {
            Prune::Pinned(eval_dir) => eval_dir.clone(),
            Prune::Unbound => crate::lab::fixture::eval_dir_of(source),
        }
    }
}

struct PinnedFixture {
    dir: std::path::PathBuf,
    manifest: crate::lab::fixture::FixtureManifest,
}

fn check_fixture_and_read_role(
    loaded: &mut crate::workloads::types::LoadedWorkload,
    paths: &paths::DarkmuxPaths,
) -> Result<Prune> {
    check_criteria_anchors(loaded, paths)?;
    let fixture = pin_fixture(loaded, paths)?;
    read_lab_inputs(loaded, fixture.as_ref())?;
    pin_eval_inputs(loaded)?;
    Ok(fixture.map_or(Prune::Unbound, |f| Prune::Pinned(f.manifest.eval_dir)))
}

fn pin_fixture(
    loaded: &crate::workloads::types::LoadedWorkload,
    paths: &paths::DarkmuxPaths,
) -> Result<Option<PinnedFixture>> {
    if loaded.manifest.workload.requires_fixture.is_none() {
        return Ok(None);
    }
    let dir = resolve_source_sandbox(loaded, paths)?;
    let manifest = crate::lab::fixture::FixtureManifest::load_from_dir(&dir)
        .with_context(|| format!("workload \"{}\"", loaded.manifest.workload.id))?;
    Ok(Some(PinnedFixture { dir, manifest }))
}

/// Read once, before any run, and kept as bytes: nothing a run writes into its sandbox can change its role.
/// Why: #3363.
fn read_lab_inputs(loaded: &mut crate::workloads::types::LoadedWorkload, fixture: Option<&PinnedFixture>) -> Result<()> {
    use darkmux_crew::dispatch::LabInputs;
    let Some(role) = workload_role(loaded) else {
        return Ok(());
    };
    let inputs = match fixture {
        Some(f) => LabInputs::for_fixture(&f.dir, &f.manifest.role_layout(), &role),
        None => darkmux_crew::dispatch::check_lab_role(&LabInputs::Builtin, &role).map(|()| LabInputs::Builtin),
    };
    loaded.lab_inputs = Some(inputs.with_context(|| format!("workload \"{}\"", loaded.manifest.workload.id))?);
    Ok(())
}

/// What the run reads from the eval's own folder, which no sandbox and no `baseline_hash` holds. Why: #3775.
fn pin_eval_inputs(loaded: &mut crate::workloads::types::LoadedWorkload) -> Result<()> {
    if let (Some(doc), Some(role)) = (&mut loaded.eval_document, &loaded.lab_inputs) {
        doc.inputs.extend(role.role_files(&doc.eval_dir));
    }
    crate::providers::coding_task::pin_eval_prompt(loaded)
}

/// Said before any model loads, not when the runs are spent and `lab submit` refuses them. Why: #3775.
fn unshareable_reason(loaded: &crate::workloads::types::LoadedWorkload, paths: &paths::DarkmuxPaths) -> Option<String> {
    let doc = loaded.eval_document.as_ref()?;
    crate::lab::submit::content::unshareable_checkout(&resolve_source_sandbox(loaded, paths).ok()?, &doc.eval_dir)
}

fn context_reads_the_run_copy(loaded: &crate::workloads::types::LoadedWorkload) -> bool {
    let w = &loaded.manifest.workload;
    w.provider == "prompt" && w.requires_fixture.is_some()
}

fn workload_for_run<'a>(
    loaded: &'a crate::workloads::types::LoadedWorkload,
    ctx: Option<&str>,
    sandbox: &Path,
) -> std::borrow::Cow<'a, crate::workloads::types::LoadedWorkload> {
    if !context_reads_the_run_copy(loaded) || !ctx.is_some_and(|c| !c.trim().is_empty()) {
        return std::borrow::Cow::Borrowed(loaded);
    }
    let mut owned = loaded.clone();
    apply_inject_context(&mut owned, ctx, sandbox);
    std::borrow::Cow::Owned(owned)
}

pub fn lab_run(opts: RunOpts) -> Result<Vec<RunOutcome>> {
    let paths = paths::resolve(ResolveScope::ForceUser);
    let (loaded_workload, prune) = ready_workload(&opts, &paths)?;

    let registry_loaded = load_registry(opts.config_path.as_deref())?;
    // With no `--profile`, the role's binding decides, as in `darkmux dispatch <role>`. Why: #2902.
    let run_role = workload_role(&loaded_workload);
    let mapped = run_role.as_deref().and_then(darkmux_types::config_access::role_profile);
    let profile_name = run_profile_name(
        opts.profile_name.as_deref(),
        run_role.as_deref(),
        mapped,
        &registry_loaded.registry,
        &registry_loaded.path,
    )?;
    let profile = get_profile(&registry_loaded.registry, &profile_name)?;
    // Read now, so an endpoint edited later never rewrites a run. Why: #3397.
    let model_hardware = crate::lab::manifest::model_hardware_of(profile);
    // By the dispatch's own resolution, once for every run. Why: #3678.
    let plan = run_plan(&registry_loaded.registry, loaded_workload.lab_inputs.as_ref(), run_role.as_deref(), &profile_name);
    let planned = crate::lab::profile_check::planned_models(profile, &plan);

    let run = OneRun {
        opts: &opts,
        paths: &paths,
        workload: &loaded_workload,
        profile,
        profile_name: &profile_name,
        prune: &prune,
        model_hardware: &model_hardware,
        planned: &planned,
    };
    let runs = opts.runs.max(1);
    let mut envelope = EnvelopeWarnings::default();
    (1..=runs).map(|i| run.run(i, runs, &mut envelope)).collect()
}

/// Before a run dir is claimed, so a refused setting leaves none behind (#2947).
fn load_checked(opts: &RunOpts, user_root: &Path) -> Result<crate::workloads::types::LoadedWorkload> {
    // The workload resolves at the darkmux root, never the cwd (#2590).
    let loaded = load(&opts.workload_id, Some(user_root));
    crate::user_files::preflight_workload(
        darkmux_types::config_enum::Scope::LabRun,
        opts.config_path.as_deref(),
        loaded.as_ref().ok(),
    )?;
    loaded
}

/// Everything a batch reads once, before any model loads.
fn ready_workload(opts: &RunOpts, paths: &paths::DarkmuxPaths) -> Result<(crate::workloads::types::LoadedWorkload, Prune)> {
    let mut loaded = load_checked(opts, &paths.root)?;
    paths::ensure(paths)?;
    prepare_workload(&mut loaded, opts.inject_context.as_deref())?;
    let prune = check_fixture_and_read_role(&mut loaded, paths)?;
    unshareable_reason(&loaded, paths).into_iter().for_each(|why| warn(opts.quiet, &why));
    // Every run of the batch uses this placement. Why: #3831, #3832.
    let placement = crate::providers::coding_task::RunPlacement::read();
    loaded.image_runtimes = crate::lab::runtimes::preflight(&loaded, &placement)?;
    loaded.placement = Some(placement);
    Ok((loaded, prune))
}

struct OneRun<'a> {
    opts: &'a RunOpts,
    paths: &'a paths::DarkmuxPaths,
    workload: &'a crate::workloads::types::LoadedWorkload,
    profile: &'a darkmux_types::Profile,
    profile_name: &'a str,
    prune: &'a Prune,
    model_hardware: &'a [crate::lab::manifest::ModelHardware],
    planned: &'a [crate::lab::profile_check::Planned],
}

struct StartedFrom {
    /// Of the fixture itself, for a graded run; `baseline_hash` is the clone's.
    fixture_print: Option<String>,
    baseline_hash: Option<String>,
    seed: Option<(String, String)>,
}

fn print_for_grading(loaded: &crate::workloads::types::LoadedWorkload, source: &Path) -> Option<String> {
    let graded = loaded.manifest.workload.verify.as_ref().is_some_and(|v| v.grade.is_some());
    graded.then(|| crate::lab::grade::files::fingerprint(source).ok()).flatten()
}

impl OneRun<'_> {
    fn run(&self, i: u32, runs: u32, envelope: &mut EnvelopeWarnings) -> Result<RunOutcome> {
        let workload_id = &self.opts.workload_id;
        let source_sandbox_dir = resolve_source_sandbox(self.workload, self.paths)
            .with_context(|| format!("resolving source sandbox for workload `{workload_id}`"))?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        // `lab_dir()`, not `paths.runs`: it is the root the lab reader scans, and test builds isolate it. Why: #994.
        let (run_id, run_dir) = claim_run_dir(
            &darkmux_types::config_access::lab_dir(),
            workload_id,
            self.profile_name,
            stamp,
            i,
        )?;
        if !self.opts.quiet {
            self.announce(i, runs, &run_id, envelope);
        }
        // Before the first fallible step: a live run is visible (#1937) and every `?` leaves a terminal record (#1930).
        let lifecycle = lifecycle::RunLifecycle::start(&run_dir, &run_id, workload_id, self.profile_name)?;
        let per_run_sandbox_dir = run_dir.join("sandbox");
        let provider_id = &self.workload.manifest.workload.provider;
        let preparing = std::time::Instant::now();
        let (run, started_from) = match self.prepare(&run_id, &source_sandbox_dir, &per_run_sandbox_dir) {
            Ok(prepared) => prepared,
            Err(e) => {
                let recorded = record_failure(lifecycle, e, &run_dir);
                return recorded.map(|e| errored_outcome(provider_id, run_id, run_dir, preparing.elapsed(), &e));
            }
        };
        let started = std::time::Instant::now();
        let (mut result, lifecycle) = match self.run_provider(&run, &run_dir, &per_run_sandbox_dir, lifecycle)? {
            ProviderRun::Completed(done) => *done,
            ProviderRun::Errored(e) => return Ok(errored_outcome(provider_id, run_id, run_dir, started.elapsed(), &e)),
        };

        let stopped = self.record_fixture_and_gate(&run_dir, &source_sandbox_dir, &per_run_sandbox_dir, started_from, &mut result);
        self.completed(run_id, run_dir, started, &result, lifecycle, stopped)
    }

    /// Everything between the run's start record and its provider. Why: #3777.
    fn prepare(&self, run_id: &str, source: &Path, sandbox: &Path) -> Result<(RunId, StartedFrom)> {
        let eval_dir = self.prune.eval_dir(source);
        let started_from = StartedFrom {
            fixture_print: print_for_grading(self.workload, source),
            baseline_hash: materialize_sandbox(source, sandbox, eval_dir.as_deref(), self.opts.quiet)?,
            seed: crate::providers::coding_task::eval_seed(self.workload),
        };
        Ok((RunId::lab(run_id)?, started_from))
    }

    fn completed(
        &self,
        run_id: String,
        run_dir: std::path::PathBuf,
        started: std::time::Instant,
        result: &crate::workloads::types::RunResult,
        lifecycle: lifecycle::RunLifecycle,
        stopped: Option<anyhow::Error>,
    ) -> Result<RunOutcome> {
        let provider_id = &self.workload.manifest.workload.provider;
        let notes = run_notes(provider_id, result);
        if !self.opts.quiet {
            println!("  {}", notes.join(" | "));
        }
        if let Some(e) = end_run(lifecycle, stopped, &run_dir)? {
            return Ok(errored_outcome(provider_id, run_id, run_dir, started.elapsed(), &e));
        }
        Ok(RunOutcome {
            run_id,
            run_dir,
            ok: result.ok,
            verify_passed: result.verify.as_ref().map(|v| v.passed),
            sandbox_changed: result.sandbox_changed,
            duration_ms: result.duration_ms,
            notes,
            provider_error: None,
            escalation: result.escalation.clone(),
        })
    }

    /// Returns the signal that stopped the grader, if one did. Why: #3774.
    fn record_fixture_and_gate(
        &self,
        run_dir: &Path,
        source: &Path,
        sandbox: &Path,
        started: StartedFrom,
        result: &mut crate::workloads::types::RunResult,
    ) -> Option<anyhow::Error> {
        // Best-effort: provenance is observability, so a failure here never fails the run. Why: #489.
        if let Err(e) = enrich_manifest_with_fixture_info(run_dir, started.baseline_hash.as_deref(), source) {
            warn(self.opts.quiet, &format!("enriching manifest with fixture info skipped: {e}"));
        }
        if let Err(e) = record_model_hardware(run_dir, self.model_hardware) {
            warn(self.opts.quiet, &format!("recording which machine served the models skipped: {e}"));
        }
        if let Err(e) = record_what_ran(run_dir, self.workload, started.seed, &loop_changes(self.opts)) {
            warn(self.opts.quiet, &format!("recording which workload ran skipped: {e}"));
        }
        let coverage_min_pct = self.workload.manifest.workload.verify.as_ref().and_then(|v| v.coverage_min_pct);
        let gate = crate::lab::verify_gate::apply(
            run_dir,
            source,
            sandbox,
            crate::lab::verify_gate::ModelRun { dispatch: result.end(), sandbox_changed: result.sandbox_changed },
            coverage_min_pct,
        );
        let gate = crate::lab::grade::apply(
            run_dir,
            source,
            sandbox,
            &result.end(),
            result.verify.as_ref(),
            self.workload,
            gate,
            result.placement.clone(),
            started.fixture_print.as_deref(),
        );
        // A graded run has a verdict even with no verify command of its own. Why: #3353.
        if result.verify.is_none() && self.workload.manifest.workload.verify.as_ref().is_some_and(|v| v.grade.is_some()) {
            result.verify = Some(crate::workloads::types::VerifyOutcome { passed: true, details: String::new() });
        }
        let (gate, stopped) = grading_stop(gate, run_dir);
        if let Some(w) = settle_verify(result.verify.as_mut(), gate) {
            warn(self.opts.quiet, &w);
        }
        stopped
    }

    /// Checked per run, since a model can be evicted between runs. Why: #365.
    fn announce(&self, i: u32, runs: u32, run_id: &str, envelope: &mut EnvelopeWarnings) {
        println!(
            "[lab] run {i}/{runs}: workload={} ({} tier) profile={} → {run_id}",
            self.opts.workload_id, self.workload.source, self.profile_name
        );
        if let Some(note) = shadowed_note(self.workload, &paths::resolve(ResolveScope::ForceUser).root) {
            eprintln!("[lab] note: {note}");
        }
        for w in envelope.fresh(envelope_check(self.planned, self.profile_name)) {
            eprintln!("[lab] warn: {w}");
        }
    }

    /// A provider error fails this run only (#2986); a caught signal ends the batch as interrupted (#2462).
    fn run_provider(
        &self,
        run: &RunId,
        run_dir: &Path,
        sandbox: &Path,
        mut lifecycle: lifecycle::RunLifecycle,
    ) -> Result<ProviderRun> {
        let workload = workload_for_run(self.workload, self.opts.inject_context.as_deref(), sandbox);
        let result = with_provider(&self.workload.manifest.workload.provider, |p| {
            p.setup(&workload, run_dir, sandbox)?;
            p.run(
                &workload,
                run_dir,
                sandbox,
                self.profile,
                self.profile_name,
                self.opts.config_path.as_deref(),
                self.opts.loop_override.as_ref(),
                // The provider calls this before its dispatch, so a live run can be joined to its session. Why: #2511.
                run,
                &mut |sid: &SessionId| lifecycle.set_session_id(sid),
            )
        })
        .and_then(|r| r);
        match result {
            Ok(r) => Ok(ProviderRun::Completed(Box::new((r, lifecycle)))),
            Err(e) => Ok(ProviderRun::Errored(record_failure(lifecycle, e, run_dir)?)),
        }
    }
}

/// The lifecycle records whether the run reached its end, not whether its work passed. Why: #3774.
fn end_run(lifecycle: lifecycle::RunLifecycle, stopped: Option<anyhow::Error>, run_dir: &Path) -> Result<Option<anyhow::Error>> {
    match stopped {
        Some(e) => record_failure(lifecycle, e, run_dir).map(Some),
        None => {
            lifecycle.finish_complete();
            Ok(None)
        }
    }
}

/// Only the operator's stop ends the batch, as interrupted (#2462); any other error fails this run (#2986).
fn record_failure(lifecycle: lifecycle::RunLifecycle, e: anyhow::Error, run_dir: &Path) -> Result<anyhow::Error> {
    if darkmux_types::interrupt::stop_reason().is_some() {
        lifecycle.finish_interrupted(&e);
        return Err(e);
    }
    lifecycle.finish_error(&e);
    let id = run_dir.file_name().unwrap_or_default().to_string_lossy();
    eprintln!("[lab] run {id} failed: {}", lifecycle::error_summary(&e));
    Ok(e)
}

/// A stopped grading is not graded: the verdict fails closed and the stop is handed back. Why: #3774.
fn grading_stop(
    gate: Result<Option<crate::lab::verify_gate::WorkGateResult>>,
    run_dir: &Path,
) -> (Result<Option<crate::lab::verify_gate::WorkGateResult>>, Option<anyhow::Error>) {
    match gate {
        Err(e) if e.downcast_ref::<crate::lab::grade::Interrupted>().is_some() => {
            let verdict = crate::lab::verify_gate::WorkGateResult { passed: false, details: crate::lab::grade::stopped_details(run_dir, &e), tests_added: None };
            (Ok(Some(verdict)), Some(e))
        }
        gate => (gate, None),
    }
}

enum ProviderRun {
    Completed(Box<(crate::workloads::types::RunResult, lifecycle::RunLifecycle)>),
    Errored(anyhow::Error),
}

fn errored_outcome(
    provider_id: &str,
    run_id: String,
    run_dir: std::path::PathBuf,
    elapsed: std::time::Duration,
    e: &anyhow::Error,
) -> RunOutcome {
    let error = lifecycle::error_summary(e);
    RunOutcome {
        notes: vec![format!("provider={provider_id}"), format!("error: {error}")],
        run_id,
        run_dir,
        ok: false,
        verify_passed: None,
        sandbox_changed: None,
        duration_ms: elapsed.as_millis(),
        provider_error: Some(error),
        escalation: None,
    }
}

/// Warns once for a mismatch that holds across runs. Why: #365.
#[derive(Default)]
struct EnvelopeWarnings {
    last: Option<Vec<String>>,
}

impl EnvelopeWarnings {
    fn fresh(&mut self, warns: Vec<String>) -> Vec<String> {
        if self.last.as_ref() == Some(&warns) {
            return Vec::new();
        }
        self.last = Some(warns.clone());
        warns
    }
}

/// With no role to select for, the profile's default model stands in as the work model. Why: #3678.
fn run_plan(
    registry: &darkmux_types::ProfileRegistry,
    inputs: Option<&darkmux_crew::dispatch::LabInputs>,
    role_id: Option<&str>,
    profile_name: &str,
) -> crate::lab::profile_check::DispatchPlan {
    let role = role_id.zip(inputs).and_then(|(id, inputs)| darkmux_crew::dispatch::lab_role(inputs, id).ok());
    crate::lab::profile_check::dispatch_plan(registry, role.as_ref(), profile_name)
}

/// A failed model listing is its own warning: the run's profile tag went unverified. Why: #365.
fn envelope_check(planned: &[crate::lab::profile_check::Planned], profile_name: &str) -> Vec<String> {
    use crate::lab::profile_check::{envelope_warnings, on_lm_studio};
    // Nothing on LM Studio, so nothing there to verify. Why: #316.
    if !planned.iter().any(|p| p.model.is_managed()) {
        return Vec::new();
    }
    // `lms ps` is asked only when an LM Studio model needs it. Why: #3450.
    let servers = engine::server::listed(&engine::server::Dirs::under_home());
    let recs_own = recs_own_address(planned);
    let recs_own = recs_own.as_deref();
    if !planned.iter().any(|p| on_lm_studio(&p.model)) {
        return envelope_warnings(planned, profile_name, &[], &servers, recs_own);
    }
    match engine::lmstudio().loaded() {
        Ok(loaded) => envelope_warnings(planned, profile_name, &loaded, &servers, recs_own),
        Err(e) => vec![format!(
            "could not verify profile-load match: `lms ps` failed ({e}); \
             this run's `profile={profile_name}` tag is unverified. (#365)"
        )],
    }
}

/// Asked only when the dispatch runs a Flint model. Why: #3574.
fn recs_own_address(planned: &[crate::lab::profile_check::Planned]) -> Option<String> {
    let flint = |m: &darkmux_types::ProfileModel| {
        m.endpoint_kind().is_ok_and(|k| k == darkmux_types::EndpointKind::Managed(darkmux_types::ManagedBackend::Flint))
    };
    let own = planned.iter().any(|p| flint(&p.model)).then(|| engine::flint::Rec::installed().own_server().ok().flatten());
    own.flatten().map(|o| o.address)
}

fn warn(quiet: bool, msg: &str) {
    if !quiet {
        eprintln!("[lab] warn: {msg}");
    }
}

/// The baseline hash is of the clone, so a writer racing the source cannot skew it. Why: #489.
fn materialize_sandbox(source: &Path, per_run: &Path, eval_dir: Option<&str>, quiet: bool) -> Result<Option<String>> {
    let Some(source) = real_source(source)? else {
        fs::create_dir_all(per_run)
            .with_context(|| format!("creating empty per-run sandbox {}", per_run.display()))?;
        return Ok(None);
    };
    clone_source(&source, per_run, eval_dir)?;
    // Before the manifest loses the eval's paths: the hash is of the fixture's own files, as `lab submit` checks them.
    let hash = baseline_hash(per_run, quiet);
    eval_dir.map_or(Ok(()), |dir| hide_eval(per_run, dir))?;
    Ok(hash)
}

/// The model's copy of `.fixture.json` does not say where the grader is. Why: #3312.
fn hide_eval(per_run: &Path, eval_dir: &str) -> Result<()> {
    let at = per_run.join(".fixture.json");
    let shown = fs::read(&at).ok().and_then(|raw| crate::lab::fixture::without_eval(&raw, eval_dir));
    // Removed first: a linked manifest would be written through to the fixture's own.
    shown.map_or(Ok(()), |text| fs::remove_file(&at).and_then(|()| fs::write(&at, text))).with_context(|| format!("writing {}", at.display()))
}

fn clone_source(source: &Path, per_run: &Path, eval_dir: Option<&str>) -> Result<()> {
    let excluded = clone_excludes(source, eval_dir)?;
    cow_clone_dir_excluding(source, per_run, &excluded)
        .with_context(|| format!("cow-cloning source sandbox {} → {}", source.display(), per_run.display()))
}

fn baseline_hash(per_run: &Path, quiet: bool) -> Option<String> {
    match hash_sandbox_dir(per_run) {
        Ok(h) => Some(h),
        Err(e) => {
            warn(quiet, &format!("baseline_hash for {} skipped: {e}", per_run.display()));
            None
        }
    }
}

/// The model must never see the eval's folder; a linked `eval_dir` is refused: the clone cannot keep its target out.
/// Why: #3361.
fn clone_excludes<'a>(source: &Path, eval_dir: Option<&'a str>) -> Result<Vec<&'a str>> {
    if let Some(dir) = eval_dir {
        if fs::symlink_metadata(source.join(dir)).is_ok_and(|m| m.file_type().is_symlink()) {
            anyhow::bail!(
                "the fixture's eval_dir `{dir}` is a symlink; the clone cannot keep the grader out of the sandbox through a link. Make it a real folder"
            );
        }
    }
    let mut excluded: Vec<&str> = artifact_dirs::RUN_ARTIFACT_DIRS.to_vec();
    excluded.extend(eval_dir);
    Ok(excluded)
}

/// A gate that could not be applied fails the verify closed. Why: #2833.
fn settle_verify(
    verify: Option<&mut crate::workloads::types::VerifyOutcome>,
    gate: Result<Option<crate::lab::verify_gate::WorkGateResult>>,
) -> Option<String> {
    let (passed, details, warning) = match gate {
        Ok(None) => return None,
        Ok(Some(g)) => (g.passed, g.details, None),
        Err(e) => (
            false,
            format!("verify gate could not be applied: {e}"),
            Some(format!(
                "applying verify work gate failed ({e}): failing verify closed rather than trusting the raw result"
            )),
        ),
    };
    if let Some(v) = verify {
        v.passed = passed;
        v.details = details;
    }
    warning
}

fn run_notes(provider_id: &str, result: &crate::workloads::types::RunResult) -> Vec<String> {
    let mut notes = vec![
        format!("provider={provider_id}"),
        format!("wall={}s", result.duration_ms / 1000),
        match (&result.escalation, result.ok) {
            (Some(reason), _) => format!("escalated: {reason}"),
            (None, true) => "ok".to_string(),
            (None, false) => format!("error: {}", result.error.as_deref().unwrap_or("unknown")),
        },
    ];
    if let Some(v) = &result.verify {
        notes.push(format!("verify={} ({})", if v.passed { "pass" } else { "fail" }, v.details));
    }
    notes
}

/// `stats` reads the stamp as the second-to-last dash segment, so `n` never holds a dash. Why: #2981.
fn run_id(workload: &str, profile: &str, stamp: u64, n: &str) -> String {
    format!("{workload}-{profile}-{stamp}-{n}")
}

/// Created exclusively: a run never writes into a directory it did not create. Why: #2981.
fn claim_run_dir(
    root: &Path,
    workload: &str,
    profile: &str,
    stamp: u64,
    i: u32,
) -> Result<(String, std::path::PathBuf)> {
    fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    let mut claim = 1u32;
    loop {
        let n = if claim == 1 { i.to_string() } else { format!("{i}.{claim}") };
        let id = run_id(workload, profile, stamp, &n);
        let dir = root.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => claim += 1,
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
}

pub fn lab_workloads() -> Vec<String> {
    let user_root = paths::resolve(ResolveScope::ForceUser).root;
    list_available(Some(&user_root))
}

/// Best-effort: the caller logs an error and the run goes on. Why: #489.
fn enrich_manifest_with_fixture_info(
    run_dir: &Path,
    baseline_hash: Option<&str>,
    source_sandbox_dir: &Path,
) -> Result<()> {
    let manifest_path = run_dir.join(MANIFEST_FILE);
    if !manifest_path.exists() {
        return Err(anyhow!("manifest.json not present at {}", manifest_path.display()));
    }
    let mut manifest = RunManifest::read(run_dir)?;

    // `null` when the source does not exist: a raw path would falsely mismatch in `lab compare`. Why: #496.
    let source_path = source_sandbox_dir.exists().then(|| {
        source_sandbox_dir
            .canonicalize()
            .unwrap_or_else(|_| source_sandbox_dir.to_path_buf())
            .display()
            .to_string()
    });
    manifest.fixture = Some(ManifestFixture {
        source_path: Some(source_path),
        baseline_hash: Some(baseline_hash.map(str::to_string)),
        extras: Default::default(),
    });
    // Raise, never lower: the provider may have written a higher version. Why: #2494.
    manifest.raise_schema_version(4);
    // A shared result names the darkmux that produced it. Why: #3342.
    manifest.darkmux = Some(darkmux_types::build_info());
    // A rolling release has no install time, so a later submit cannot recover the name. Why: #3367.
    if manifest.os.is_none() {
        manifest.os = darkmux_platform::current().os_release().map(|r| r.name).filter(|n| !n.is_empty());
    }
    manifest.write(run_dir)?;
    Ok(())
}

/// Best-effort: a run with no manifest cannot be submitted anyway. Why: #3397.
fn record_model_hardware(run_dir: &Path, snapshot: &[crate::lab::manifest::ModelHardware]) -> Result<()> {
    if !run_dir.join(MANIFEST_FILE).exists() {
        return Ok(());
    }
    let mut manifest = RunManifest::read(run_dir)?;
    manifest.model_hardware = Some(snapshot.to_vec());
    // Why: #3320.
    manifest.hardware = Some(crate::lab::ran_with::RunHardware::of(darkmux_platform::current()));
    let trajectory = fs::read_to_string(run_dir.join(darkmux_trajectory::TRAJECTORY_FILE)).unwrap_or_default();
    manifest.served_model = crate::lab::manifest::served_model_in(&trajectory);
    manifest.write(run_dir)
}

fn loop_changes(opts: &RunOpts) -> Vec<&'static str> {
    let injected = opts.inject_context.as_deref().is_some_and(|c| !c.trim().is_empty());
    let settings = opts.loop_override.as_ref().map(|o| o.changed()).unwrap_or_default();
    injected.then_some("injected context").into_iter().chain(opts.loop_caps.iter().copied()).chain(settings).collect()
}

/// Together, so a run that lost its loop mark has no eval document to submit either. Why: #3775.
fn record_what_ran(
    run_dir: &Path,
    loaded: &crate::workloads::types::LoadedWorkload,
    seed: Option<(String, String)>,
    loop_changes: &[&str],
) -> Result<()> {
    if loaded.eval_document.is_none() && loop_changes.is_empty() {
        return Ok(());
    }
    let mut manifest = RunManifest::read(run_dir)?;
    if !loop_changes.is_empty() {
        manifest.extras.insert(LOOP_CHANGES.into(), serde_json::json!(loop_changes));
    }
    if let Some(doc) = &loaded.eval_document {
        record_eval_workload(&mut manifest, doc, seed);
    }
    manifest.write(run_dir)
}

/// Lets `lab submit` prove which eval document ran, at the fixture commit it names. Why: #3361, #3776.
fn record_eval_workload(
    manifest: &mut RunManifest,
    doc: &crate::workloads::types::EvalDocument,
    seed: Option<(String, String)>,
) {
    let mut inputs = doc.inputs.clone();
    inputs.extend(seed);
    let fixture = manifest.fixture.get_or_insert_with(Default::default);
    fixture.extras.insert("eval_dir".into(), serde_json::json!(doc.eval_dir));
    fixture.extras.insert("workload_path".into(), serde_json::json!(doc.workload_path));
    fixture.extras.insert("workload_sha256".into(), serde_json::json!(doc.workload_sha256));
    fixture.extras.insert("eval_inputs".into(), serde_json::json!(inputs));
}

/// The registry resolves at the darkmux root, never from `paths` or the cwd. Why: #2613.
pub(crate) fn resolve_source_sandbox(
    loaded: &crate::workloads::types::LoadedWorkload,
    paths: &paths::DarkmuxPaths,
) -> Result<std::path::PathBuf> {
    // An eval's workload runs on that eval's fixture, never on another that satisfies the requirement. Why: #3361.
    if let Some(home) = crate::workloads::load::eval_home_of(loaded) {
        return Ok(home.fixture_dir);
    }
    if let Some(requires) = &loaded.manifest.workload.requires_fixture {
        // Matching is literal (#496), so a range operator would silently never match. Why: #871.
        if let Some((name, ver)) = requires.split_once('@') {
            if ver.starts_with(['>', '<', '^', '~', '=']) {
                return Err(anyhow!(
                    "workload `{}` requires_fixture `{}` uses a semver range operator, but fixture \
                     matching is LITERAL today (semver support tracked in #496). Use an exact \
                     `<name>@<version>`, e.g. `{name}@1.0`.",
                    loaded.manifest.workload.id,
                    requires,
                ));
            }
        }
        let registry_paths = paths::resolve(ResolveScope::ForceUser);
        let reg_path = crate::lab::registry::default_registry_path(&registry_paths);
        let registry = crate::lab::registry::LabRegistry::load(&reg_path)
            .with_context(|| format!("loading {}", reg_path.display()))?;
        match registry.find_satisfying(requires) {
            Some((_name, fixture)) => Ok(fixture.path.clone()),
            None => Err(anyhow!(
                "workload `{}` requires a fixture satisfying `{}` but no registered \
                 fixture matches in the lab registry at {} (the registry lives \
                 at DARKMUX_HOME when set, else ~/.darkmux, whatever directory you run from).\n\
                 \n\
                 Fix:\n\
                   1. Register an existing fixture that satisfies this requirement:\n\
                      darkmux lab fixture register /path/to/your/fixture\n\
                   2. Or inspect what's registered (same registry from any directory):\n\
                      darkmux lab fixture list\n\
                   3. Or update the fixture's `.fixture.json` to set:\n\
                      \"satisfies\": \"{}\"",
                loaded.manifest.workload.id,
                requires,
                reg_path.display(),
                requires,
            )),
        }
    } else {
        Ok(paths.sandboxes.join(&loaded.manifest.workload.id))
    }
}

/// Says when the eval's document won over a copy in the user tier. Why: #3361.
fn shadowed_note(loaded: &crate::workloads::types::LoadedWorkload, user_root: &Path) -> Option<String> {
    if loaded.source != crate::workloads::types::WorkloadSource::Eval {
        return None;
    }
    let id = &loaded.manifest.workload.id;
    let copy = [user_root.join("workloads").join(format!("{id}.json")), user_root.join("workloads").join(id).join("workload.json")]
        .into_iter()
        .find(|p| p.is_file())?;
    Some(format!(
        "{} is ignored: the eval defines workload `{id}` itself (loaded from {}). Delete the copy, or give it another id to experiment with it",
        copy.display(),
        loaded.base_dir.display()
    ))
}

/// `None` when the provider dispatches as no single role. Why: #2902.
fn workload_role(loaded: &crate::workloads::types::LoadedWorkload) -> Option<String> {
    with_provider(&loaded.manifest.workload.provider, |p| p.dispatch_role(loaded)).ok().flatten()
}

/// For a caller that sizes something before the run, such as the loop lab's brief. Why: #2902.
pub fn workload_dispatch_role(workload_id: &str) -> Option<String> {
    let user_workloads_root = paths::resolve(ResolveScope::ForceUser).root;
    let loaded = load(workload_id, Some(user_workloads_root.as_path())).ok()?;
    workload_role(&loaded)
}

/// `mapped` is a parameter because config reads are empty in test builds. Why: #811.
fn run_profile_name(
    requested: Option<&str>,
    role: Option<&str>,
    mapped: Option<String>,
    registry: &darkmux_types::ProfileRegistry,
    registry_path: &std::path::Path,
) -> Result<String> {
    if let Some(p) = requested {
        return Ok(p.to_string());
    }
    if let (Some(role), Some(mapped)) = (role, mapped) {
        let binding = darkmux_profiles::profiles::RoleBinding::Mapped(mapped);
        return Ok(darkmux_profiles::profiles::resolve_role_profile_with(role, &binding, registry)?.profile_name);
    }
    registry
        .default_profile
        .clone()
        .ok_or_else(|| {
            anyhow!(
                "darkmux lab run: {}",
                darkmux_profiles::profiles::no_profile_message(role, None, None, Some(registry_path))
            )
        })
}

#[cfg(test)]
mod tests {
    /// A refusal further down would come after a run dir was minted. Why: #2947.
    #[serial_test::serial]
    #[test]
    fn lab_run_refuses_bad_enum_config_before_minting() {
        use darkmux_types::config_enum::{Scope, ENUM_SETTINGS};
        let mut exercised = 0;
        for s in ENUM_SETTINGS.iter().filter(|s| s.scopes.contains(&Scope::LabRun)) {
            let state = darkmux_types::test_isolation::IsolatedState::new();
            let set = darkmux_types::config_access::set_enum_for_test(s, "zz-bad-lab");
            let run_err = super::lab_run(super::RunOpts {
                workload_id: "quick-q".into(),
                profile_name: None,
                runs: 1,
                config_path: None,
                quiet: true,
                loop_override: None,
                inject_context: None,
                loop_caps: Vec::new(),
            })
            .unwrap_err()
            .to_string();
            assert!(run_err.contains("lab run: refusing to start: bad config"), "{}: {run_err}", s.key);
            assert!(run_err.contains("`zz-bad-lab`") && run_err.contains(set.named), "{}: {run_err}", s.key);
            let mut written = Vec::new();
            fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
                for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                    if e.path().is_dir() { walk(&e.path(), out) } else { out.push(e.path()) }
                }
            }
            walk(state.path(), &mut written);
            assert!(written.is_empty(), "{}: lab wrote state before refusing: {written:?}", s.key);
            exercised += 1;
        }
        assert!(exercised >= 3, "only {exercised} LabRun-scope settings exercised");
    }

    /// Why: #2902.
    #[test]
    fn the_run_role_is_the_providers_dispatch_role() {
        use crate::workloads::types::{InspectionReport, LoadedWorkload, RunResult, WorkloadProvider};
        struct RoleStub2902;
        impl WorkloadProvider for RoleStub2902 {
            fn id(&self) -> &'static str {
                "stub-2902-role"
            }
            fn setup(&self, _: &LoadedWorkload, _: &std::path::Path, _: &std::path::Path) -> anyhow::Result<()> {
                Ok(())
            }
            fn dispatch_role(&self, _: &LoadedWorkload) -> Option<String> {
                Some("provider-role".to_string())
            }
            fn run(
                &self,
                _: &LoadedWorkload,
                _: &std::path::Path,
                _: &std::path::Path,
                _: &darkmux_types::Profile,
                _: &str,
                _: Option<&str>,
                _: Option<&crate::lab::loop_report::LoopCompactionOverride>,
                _: &darkmux_types::session_id::RunId,
                _: &mut dyn FnMut(&darkmux_types::session_id::SessionId),
            ) -> anyhow::Result<RunResult> {
                unreachable!("never run")
            }
            fn inspect(&self, _: &LoadedWorkload, _: &std::path::Path) -> anyhow::Result<InspectionReport> {
                Ok(InspectionReport::default())
            }
        }
        let _ = crate::workloads::registry::register(Box::new(RoleStub2902));
        let manifest: crate::workloads::types::WorkloadManifest = serde_json::from_str(
            r#"{"workload":{"id":"w","provider":"stub-2902-role","role":"manifest-role","prompt":"hi"}}"#,
        )
        .unwrap();
        let loaded = LoadedWorkload {
            manifest,
            base_dir: std::path::PathBuf::new(),
            source: crate::workloads::types::WorkloadSource::Embedded,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        assert_eq!(super::workload_role(&loaded).as_deref(), Some("provider-role"));
    }

    /// Why: #2902.
    #[test]
    fn a_lab_run_honors_the_roles_profile_binding() {
        let reg: darkmux_types::ProfileRegistry = serde_json::from_str(
            r#"{"profiles":{"fast":{"models":[{"id":"a","n_ctx":1}]},"big":{"models":[{"id":"b","n_ctx":2}]}},
                "default_profile":"fast"}"#,
        )
        .unwrap();
        let name = |req: Option<&str>, mapped: Option<&str>| {
            super::run_profile_name(req, Some("coder"), mapped.map(str::to_string), &reg, std::path::Path::new("profiles.json"))
        };
        assert_eq!(name(None, Some("big")).unwrap(), "big");
        assert_eq!(name(Some("fast"), Some("big")).unwrap(), "fast");
        assert_eq!(name(None, None).unwrap(), "fast");
        assert!(format!("{:#}", name(None, Some("ghost")).unwrap_err()).contains("ghost"));
    }

    use super::*;
    use tempfile::TempDir;

    /// Restores the cwd on unwind too; every caller needs `#[serial_test::serial]`. Why: #2553.
    struct CwdGuard {
        prev: std::path::PathBuf,
    }

    impl CwdGuard {
        fn new(dir: &Path) -> Self {
            let prev = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            Self { prev }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.prev);
        }
    }

    /// Isolates every write destination, then re-points this fixture's own at `dir`. Why: #2718.
    pub(super) struct HomeGuard {
        _isolated: darkmux_types::test_isolation::IsolatedState,
    }

    impl HomeGuard {
        pub(super) fn set(dir: &Path) -> Self {
            let isolated = darkmux_types::test_isolation::IsolatedState::new();
            // SAFETY: every caller holds `#[serial_test::serial]`.
            unsafe {
                std::env::set_var("DARKMUX_HOME", dir);
                // `lab_dir()` reads this ahead of the darkmux root.
                std::env::set_var("DARKMUX_LAB_DIR", dir.join("runs"));
            }
            Self { _isolated: isolated }
        }
    }

    /// Moves the real home and clears the darkmux home override, which would win over it. Why: #2613.
    struct RealHomeGuard {
        prev_home: Option<std::ffi::OsString>,
        prev_darkmux_home: Option<std::ffi::OsString>,
    }

    impl RealHomeGuard {
        fn set(dir: &Path) -> Self {
            let prev_home = std::env::var_os("HOME");
            let prev_darkmux_home = std::env::var_os("DARKMUX_HOME");
            unsafe {
                std::env::set_var("HOME", dir);
                std::env::remove_var("DARKMUX_HOME");
            }
            Self {
                prev_home,
                prev_darkmux_home,
            }
        }
    }

    impl Drop for RealHomeGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev_home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
                match &self.prev_darkmux_home {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    // Serial because the workload user tier reads a process-global. Why: #2590.
    #[serial_test::serial]
    #[test]
    fn workloads_returns_strings_without_panicking() {
        let _ = lab_workloads();
    }

    /// Why: #2590.
    #[serial_test::serial]
    #[test]
    fn workload_listing_ignores_a_cwd_local_darkmux_dir() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join(".darkmux").join("workloads")).unwrap();
        std::fs::write(
            project
                .path()
                .join(".darkmux")
                .join("workloads")
                .join("cwd-only-ghost.json"),
            r#"{"workload":{"id":"cwd-only-ghost","provider":"prompt","prompt":"hi"}}"#,
        )
        .unwrap();

        let home = TempDir::new().unwrap();
        let _home_guard = RealHomeGuard::set(home.path());
        let _cwd_guard = CwdGuard::new(project.path());

        let ids = lab_workloads();

        assert!(
            !ids.contains(&"cwd-only-ghost".to_string()),
            "a cwd-local .darkmux/workloads/<id>.json must not resolve as a \
             workload — the user tier is forced home (#2590); ids={ids:?}"
        );
        assert!(
            ids.contains(&"quick-q".to_string()),
            "the embedded built-ins must still be listed; ids={ids:?}"
        );
    }

    /// Why: #2590.
    #[serial_test::serial]
    #[test]
    fn run_ignores_a_cwd_local_darkmux_dir_for_workload_lookup() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join(".darkmux").join("workloads")).unwrap();
        std::fs::write(
            project
                .path()
                .join(".darkmux")
                .join("workloads")
                .join("cwd-only-ghost.json"),
            r#"{"workload":{"id":"cwd-only-ghost","provider":"prompt","prompt":"hi"}}"#,
        )
        .unwrap();

        let home = TempDir::new().unwrap();
        let _home_guard = RealHomeGuard::set(home.path());
        let _cwd_guard = CwdGuard::new(project.path());

        let err = lab_run(RunOpts {
            workload_id: "cwd-only-ghost".into(),
            profile_name: None,
            runs: 1,
            config_path: None,
            quiet: true,
            loop_override: None,
            inject_context: None,
            loop_caps: Vec::new(),
        })
        .unwrap_err();

        assert!(
            err.to_string().contains("not found"),
            "lab_run must not resolve a cwd-only workload id — the user tier \
             is forced home (#2590); got: {err}"
        );
    }


    /// Why: #488.
    #[test]
    fn per_run_sandbox_dirs_are_isolated() {
        use crate::lab::cow_clone::cow_clone_dir;

        let tmp = TempDir::new().unwrap();
        let source_sandbox = tmp.path().join("source-sandbox");
        std::fs::create_dir_all(&source_sandbox).unwrap();
        std::fs::write(source_sandbox.join("baseline.txt"), "baseline").unwrap();
        std::fs::create_dir_all(source_sandbox.join("tests")).unwrap();
        std::fs::write(source_sandbox.join("tests/a.test.js"), "test('a')").unwrap();

        let runs_dir = tmp.path().join("runs");
        std::fs::create_dir_all(&runs_dir).unwrap();
        let run_1_dir = runs_dir.join("run-1");
        let run_2_dir = runs_dir.join("run-2");
        std::fs::create_dir_all(&run_1_dir).unwrap();
        std::fs::create_dir_all(&run_2_dir).unwrap();

        let run_1_sandbox = run_1_dir.join("sandbox");
        let run_2_sandbox = run_2_dir.join("sandbox");

        cow_clone_dir(&source_sandbox, &run_1_sandbox).unwrap();
        cow_clone_dir(&source_sandbox, &run_2_sandbox).unwrap();

        assert_eq!(
            std::fs::read_to_string(run_1_sandbox.join("baseline.txt")).unwrap(),
            "baseline"
        );
        assert_eq!(
            std::fs::read_to_string(run_2_sandbox.join("baseline.txt")).unwrap(),
            "baseline"
        );

        std::fs::write(run_1_sandbox.join("baseline.txt"), "run-1-edit").unwrap();
        std::fs::write(run_1_sandbox.join("tests/a.test.js"), "test('a-modified')").unwrap();

        assert_eq!(
            std::fs::read_to_string(run_2_sandbox.join("baseline.txt")).unwrap(),
            "baseline",
            "run 2's sandbox got run 1's edit — isolation broken"
        );
        assert_eq!(
            std::fs::read_to_string(run_2_sandbox.join("tests/a.test.js")).unwrap(),
            "test('a')",
            "run 2's test file got run 1's edit — isolation broken"
        );

        assert_eq!(
            std::fs::read_to_string(source_sandbox.join("baseline.txt")).unwrap(),
            "baseline",
            "source sandbox got run 1's edit — COW invariant broken"
        );
    }

    #[test]
    fn resolver_falls_back_to_default_sandbox_when_no_requires_fixture() {
        use crate::workloads::types::{LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec};
        use std::collections::BTreeMap;
        let tmp = TempDir::new().unwrap();
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let loaded = LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "prompt".into(),
                    description: None,
                    role: None,
                    prompt: None,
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
                },
            },
            base_dir: tmp.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        let resolved = resolve_source_sandbox(&loaded, &paths).unwrap();
        assert_eq!(resolved, paths.sandboxes.join("demo"));
    }

    /// Why: #871.
    #[test]
    fn resolver_rejects_semver_operator_in_requires_fixture() {
        use crate::workloads::types::{LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec};
        use std::collections::BTreeMap;
        let tmp = TempDir::new().unwrap();
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let loaded = LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "prompt".into(),
                    description: None,
                    role: None,
                    prompt: None,
                    prompt_file: None,
                    sandbox_seed: None,
                    setup_content: BTreeMap::new(),
                    requires_external_sandbox: false,
                    requires_fixture: Some("demo-fixture@>=1.0".into()),
                    verify: None,
                    expected: None,
                    image: None,
                    trials: None,
                    task_timeout_seconds: None,
                    chain_depths: None,
                    reply_room: None,
                    seed: None,
                    extras: BTreeMap::new(),
                },
            },
            base_dir: tmp.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        let err = resolve_source_sandbox(&loaded, &paths)
            .expect_err("a semver range operator should be rejected");
        let msg = err.to_string();
        assert!(msg.contains("#496"), "error should point to #496: {msg}");
        assert!(
            msg.contains("range operator") || msg.contains("LITERAL"),
            "error should explain literal-matching: {msg}"
        );
    }

    /// `requires` defaults to `satisfies`.
    fn eval_fixture(dir: &Path, satisfies: &str, id: &str, requires: Option<&str>) {
        std::fs::create_dir_all(dir.join("eval/workloads")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join(".fixture.json"),
            format!(r#"{{"name": "x", "satisfies": "{satisfies}", "eval_dir": "eval"}}"#),
        )
        .unwrap();
        std::fs::write(dir.join("src/a.js"), "a").unwrap();
        std::fs::write(dir.join("eval/mutants.txt"), "secret").unwrap();
        std::fs::write(
            dir.join(format!("eval/workloads/{id}.json")),
            format!(
                r#"{{"workload":{{"id":"{id}","provider":"prompt","prompt":"from the eval","requires_fixture":"{}"}}}}"#,
                requires.unwrap_or(satisfies)
            ),
        )
        .unwrap();
    }

    fn register_all(root: &Path, dirs: &[(&str, &Path)]) {
        use crate::lab::registry::{default_registry_path, LabRegistry};
        let mut registry = LabRegistry::default();
        for (name, d) in dirs {
            registry.register(d, Some((*name).to_string()), false).unwrap();
        }
        registry.save(&default_registry_path(&paths::DarkmuxPaths::under_root(root.to_path_buf()))).unwrap();
    }

    /// Why: #3396.
    #[test]
    #[serial_test::serial]
    fn a_workload_of_an_unreadable_registered_fixture_names_the_fixture_not_not_found() {
        let cases = [
            (r#"{"schema_version": " 1.2", "name": "x", "satisfies": "pg@2.1", "eval_dir": "eval"}"#, "` 1.2`"),
            (r#"{"schema_version": "1.2", "name": "x", "satisfies": "pg@2.1"}"#, "needs `eval_dir`"),
        ];
        for (manifest, problem) in cases {
            let tmp = TempDir::new().unwrap();
            let _home_guard = HomeGuard::set(tmp.path());
            let eval = tmp.path().join("eval-fx");
            eval_fixture(&eval, "pg@2.1", "pg", None);
            register_all(tmp.path(), &[("eval-fx", &eval)]);
            std::fs::write(eval.join(".fixture.json"), manifest).unwrap();
            let err = format!("{:#}", lab_run(one_run("pg")).unwrap_err());
            assert!(err.contains("eval-fx/.fixture.json") && err.contains(problem), "{problem}: {err}");
            assert!(err.contains("`eval-fx`"), "names the registered fixture: {err}");
        }
    }

    /// Why: #3994.
    #[test]
    fn a_harmless_edit_that_changes_nothing_is_refused_before_the_run() {
        let edit = |replace: &str| serde_json::json!({"description": "d", "file": "a", "find": "x", "replace": replace});
        let prepared = |replace: &str| {
            let doc = serde_json::json!({"workload": {"id": "w", "provider": "coding-task", "verify": {"grade": {
                "behaviors": {"asks": ["a"], "mutants": [], "harmless_edits": [edit(replace)]}}}}});
            prepare_workload(
                &mut crate::workloads::types::LoadedWorkload {
                    manifest: serde_json::from_value(doc).unwrap(),
                    base_dir: Default::default(),
                    source: crate::workloads::types::WorkloadSource::OnDisk,
                    lab_inputs: None,
                    image_runtimes: Default::default(),
                    placement: None,
                    eval_document: None,
                },
                None,
            )
        };
        prepared("y").unwrap();
        let err = format!("{:#}", prepared("x").unwrap_err());
        assert!(err.contains("workload \"w\"") && err.contains("harmless edit 1 (d) changes nothing"), "{err}");
    }

    /// Why: #3386.
    #[test]
    #[serial_test::serial]
    fn a_criterion_anchor_missing_from_the_fixture_is_refused_before_the_run() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        register_all(tmp.path(), &[("eval-fx", &eval)]);
        let write = |anchor: &str| {
            let doc = serde_json::json!({"workload": {"id": "pg", "provider": "coding-task", "prompt": "p",
                "requires_fixture": "pg@2.1", "verify": {"grade": {
                    "behaviors": {"asks": ["p"], "mutants": [
                        {"behavior": "a", "file": "src/a.js", "find": "a", "replace": "b", "criterion": "a-kept"}]},
                    "criteria": [{"id": "a-kept", "name": "A kept", "description": "a is kept",
                        "source": {"path": "src/a.js", "anchor": anchor}}]}}}});
            std::fs::write(eval.join("eval/workloads/pg.json"), doc.to_string()).unwrap();
        };
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        write("a");
        check_criteria_anchors(&load("pg", Some(tmp.path())).unwrap(), &paths).unwrap();
        write("not in the file");
        let err = check_criteria_anchors(&load("pg", Some(tmp.path())).unwrap(), &paths).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("workload \"pg\"") && err.contains("occurs 0 times in src/a.js"), "{err}");
    }

    fn declare_schema(dir: &Path, schema: &str) {
        let path = dir.join(".fixture.json");
        let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        doc["schema_version"] = serde_json::json!(schema);
        std::fs::write(&path, doc.to_string()).unwrap();
    }

    fn one_run(id: &str) -> RunOpts {
        RunOpts {
            workload_id: id.into(),
            profile_name: None,
            runs: 1,
            config_path: None,
            quiet: true,
            loop_override: None,
            inject_context: None,
            loop_caps: Vec::new(),
        }
    }

    /// Why: #3363.
    #[test]
    #[serial_test::serial]
    fn a_workload_whose_schema_1_2_eval_lacks_its_role_is_refused_before_the_run() {
        // The role is the provider's to name, so the real providers must be registered.
        let _ = crate::providers::register_builtins();
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        declare_schema(&eval, "1.2");
        register_all(tmp.path(), &[("eval-fx", &eval)]);

        let err = format!("{:#}", lab_run(one_run("pg")).unwrap_err());
        assert!(err.contains("eval-fx/eval/roles/code-reviewer.json is missing"), "names the missing role file: {err}");
        assert!(err.contains("the eval must carry its roles"), "{err}");
        assert!(!tmp.path().join("runs").exists(), "refused before a run directory is claimed");

        std::fs::create_dir_all(eval.join("eval/roles")).unwrap();
        let builtin = |file: &str| {
            std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/builtin/roles").join(file),
            )
            .unwrap()
        };
        std::fs::write(eval.join("eval/roles/code-reviewer.json"), builtin("code-reviewer.json")).unwrap();
        std::fs::write(eval.join("eval/roles/code-reviewer.md"), builtin("code-reviewer.md")).unwrap();
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let mut loaded = load("pg", Some(tmp.path())).unwrap();
        check_fixture_and_read_role(&mut loaded, &paths).expect("the eval carries its role");
        let inputs = loaded.lab_inputs.expect("read");
        assert_eq!(inputs.source(), darkmux_flow::payload::RoleInputSource::Eval);
    }

    /// Why: #3831.
    #[test]
    #[serial_test::serial]
    fn a_workload_declaring_a_runtime_darkmux_cannot_supply_is_refused_before_the_run() {
        let _ = crate::providers::register_builtins();
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        let doc = eval.join("eval/workloads/pg.json");
        let mut workload: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&doc).unwrap()).unwrap();
        workload["schema_version"] = serde_json::json!("1.3");
        workload["workload"]["runtimes"] = serde_json::json!({"node": "25"});
        std::fs::write(&doc, workload.to_string()).unwrap();
        register_all(tmp.path(), &[("eval-fx", &eval)]);
        let err = format!("{:#}", lab_run(one_run("pg")).unwrap_err());
        assert!(err.contains("workload \"pg\"") && err.contains("Node 25") && err.contains("it pins"), "{err}");
        assert!(!tmp.path().join("runs").exists(), "refused before a run directory is claimed");
    }

    /// The shape of pepper-grinder 2.2, which must keep running unchanged. Why: #3363.
    #[test]
    #[serial_test::serial]
    fn a_schema_1_1_eval_with_no_roles_runs_on_darkmuxs_builtin_role() {
        let _ = crate::providers::register_builtins();
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("pepper-grinder");
        eval_fixture(&eval, "node-pepper-grinder-js@2.1", "pepper-grinder", None);
        declare_schema(&eval, "1.1");
        std::fs::write(
            eval.join("eval/workloads/pepper-grinder.json"),
            r#"{"schema_version": "1.2", "workload": {"id": "pepper-grinder", "provider": "coding-task", "role": "coder",
                "prompt": "p", "requires_fixture": "node-pepper-grinder-js@2.1"}}"#,
        )
        .unwrap();
        register_all(tmp.path(), &[("pepper-grinder", &eval)]);

        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let mut loaded = load("pepper-grinder", Some(tmp.path())).unwrap();
        check_fixture_and_read_role(&mut loaded, &paths).expect("a legacy eval with no roles runs the built-in coder");
        assert_eq!(loaded.lab_inputs, Some(darkmux_crew::dispatch::LabInputs::Builtin));

        std::fs::create_dir_all(eval.join("roles")).unwrap();
        let builtin_json = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/builtin/roles/coder.json"),
        )
        .unwrap();
        std::fs::write(eval.join("roles/coder.json"), builtin_json).unwrap();
        std::fs::write(eval.join("roles/coder.md"), "# coder\n\nTHE EVAL'S CODER\n").unwrap();
        check_fixture_and_read_role(&mut loaded, &paths).expect("the root roles/ carries coder");
        let inputs = loaded.lab_inputs.expect("read");
        assert_eq!(inputs.source(), darkmux_flow::payload::RoleInputSource::LegacyRoot);
    }

    /// Why: #3363.
    #[test]
    #[serial_test::serial]
    fn a_schema_1_2_evals_role_files_never_reach_the_sandbox() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        declare_schema(&eval, "1.2");
        std::fs::create_dir_all(eval.join("eval/roles")).unwrap();
        std::fs::write(eval.join("eval/roles/coder.json"), "{}").unwrap();
        std::fs::write(eval.join("eval/roles/coder.md"), "EVAL-ROLE-PROMPT").unwrap();
        let per_run = tmp.path().join("run/sandbox");
        std::fs::create_dir_all(tmp.path().join("run")).unwrap();
        materialize_sandbox(&eval, &per_run, Some("eval"), true).unwrap();
        assert!(per_run.join("src/a.js").is_file(), "precondition: the clone ran");
        let reached: Vec<_> = walkdir_files(&per_run)
            .into_iter()
            .filter(|p| std::fs::read_to_string(p).is_ok_and(|t| t.contains("EVAL-ROLE-PROMPT")))
            .collect();
        assert!(reached.is_empty(), "the eval's role reached the model's sandbox: {reached:?}");
        assert!(!per_run.join("eval").exists());

        // The inverse: a legacy eval's root `roles/` is cloned like any file.
        let legacy = tmp.path().join("legacy-fx");
        eval_fixture(&legacy, "pg@2.0", "pg-legacy", None);
        declare_schema(&legacy, "1.1");
        std::fs::create_dir_all(legacy.join("roles")).unwrap();
        std::fs::write(legacy.join("roles/coder.md"), "LEGACY-ROOT-ROLE").unwrap();
        let legacy_run = tmp.path().join("run-legacy/sandbox");
        std::fs::create_dir_all(tmp.path().join("run-legacy")).unwrap();
        materialize_sandbox(&legacy, &legacy_run, Some("eval"), true).unwrap();
        assert_eq!(std::fs::read_to_string(legacy_run.join("roles/coder.md")).unwrap(), "LEGACY-ROOT-ROLE");
        assert!(!legacy_run.join("eval").exists(), "the eval folder is pruned at every schema");
    }

    /// Why: #3396.
    #[test]
    #[serial_test::serial]
    fn a_bound_fixtures_eval_dir_is_pinned_at_the_preflight_and_never_reread() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        register_all(tmp.path(), &[("eval-fx", &eval)]);
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let mut loaded = load("pg", Some(tmp.path())).unwrap();
        let prune = check_fixture_and_read_role(&mut loaded, &paths).unwrap();
        assert_eq!(prune, Prune::Pinned(Some("eval".into())));

        for (n, change) in ["missing", "unloadable"].iter().enumerate() {
            match *change {
                "missing" => std::fs::remove_file(eval.join(".fixture.json")).unwrap(),
                _ => std::fs::write(eval.join(".fixture.json"), r#"{"name": ""}"#).unwrap(),
            }
            let per_run = tmp.path().join(format!("run{n}/sandbox"));
            std::fs::create_dir_all(per_run.parent().unwrap()).unwrap();
            materialize_sandbox(&eval, &per_run, prune.eval_dir(&eval).as_deref(), true).unwrap();
            assert!(per_run.join("src/a.js").is_file(), "{change}: precondition: the clone ran");
            assert!(!per_run.join("eval").exists(), "{change}: the grader's folder reached the model's sandbox");
        }

        std::fs::remove_file(eval.join(".fixture.json")).unwrap();
        std::fs::create_dir_all(tmp.path().join("workloads")).unwrap();
        std::fs::write(
            tmp.path().join("workloads/bound.json"),
            r#"{"workload":{"id":"bound","provider":"prompt","prompt":"p","requires_fixture":"pg@2.1"}}"#,
        )
        .unwrap();
        let mut bound = load("bound", Some(tmp.path())).unwrap();
        let err = format!("{:#}", check_fixture_and_read_role(&mut bound, &paths).unwrap_err());
        assert!(err.contains(".fixture.json"), "{err}");
    }

    /// Why: #3396.
    #[test]
    #[serial_test::serial]
    fn a_run_bound_to_no_fixture_clones_past_a_stray_fixture_json() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let source = tmp.path().join("sandboxes/w");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join(".fixture.json"), r#"{"tool": "something-else"}"#).unwrap();
        std::fs::write(source.join("a.txt"), "a").unwrap();
        let per_run = tmp.path().join("run/sandbox");
        std::fs::create_dir_all(tmp.path().join("run")).unwrap();
        materialize_sandbox(&source, &per_run, Prune::Unbound.eval_dir(&source).as_deref(), true).unwrap();
        assert!(per_run.join("a.txt").is_file());
    }

    #[test]
    fn a_missing_source_materializes_an_empty_sandbox() {
        let tmp = TempDir::new().unwrap();
        let per_run = tmp.path().join("run/sandbox");
        assert_eq!(materialize_sandbox(&tmp.path().join("no-such-source"), &per_run, Some("eval"), true).unwrap(), None);
        assert!(per_run.is_dir());
    }

    #[test]
    fn a_run_on_a_linked_sandbox_folder_leaves_the_original_alone() {
        let tmp = TempDir::new().unwrap();
        let paths = paths::DarkmuxPaths::under_root(tmp.path().join("home"));
        let real = tmp.path().join("code/project");
        for dir in [".git", "target", "eval"] {
            std::fs::create_dir_all(real.join(dir)).unwrap();
            std::fs::write(real.join(dir).join("kept"), dir).unwrap();
        }
        std::fs::write(real.join("a.txt"), "a").unwrap();
        std::fs::create_dir_all(&paths.sandboxes).unwrap();
        std::os::unix::fs::symlink(&real, paths.sandboxes.join("w")).unwrap();
        let doc = serde_json::json!({"workload": {"id": "w", "provider": "prompt", "prompt": "p"}});
        std::fs::create_dir_all(paths.root.join("workloads")).unwrap();
        std::fs::write(paths.root.join("workloads/w.json"), doc.to_string()).unwrap();
        let loaded = load("w", Some(&paths.root)).unwrap();
        let source = resolve_source_sandbox(&loaded, &paths).unwrap();
        let per_run = tmp.path().join("run/sandbox");
        std::fs::create_dir_all(tmp.path().join("run")).unwrap();

        materialize_sandbox(&source, &per_run, Some("eval"), true).unwrap();
        std::fs::write(per_run.join("a.txt"), "edited by the model").unwrap();

        for dir in [".git", "target", "eval"] {
            assert!(real.join(dir).join("kept").is_file(), "the run deleted the original's {dir}");
            assert!(!per_run.join(dir).exists(), "{dir} reached the run's sandbox");
        }
        assert_eq!(std::fs::read_to_string(real.join("a.txt")).unwrap(), "a");
    }

    #[test]
    fn a_sandbox_link_that_leads_nowhere_is_refused_not_run_empty() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("w");
        std::os::unix::fs::symlink("moved-away", &source).unwrap();
        let per_run = tmp.path().join("run/sandbox");
        std::fs::create_dir_all(tmp.path().join("run")).unwrap();
        let err = format!("{:#}", materialize_sandbox(&source, &per_run, None, true).unwrap_err());
        assert!(err.contains("is a symlink") && err.contains("moved-away"), "{err}");
        assert!(!per_run.exists());
    }

    fn walkdir_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walkdir_files(&p));
            } else {
                out.push(p);
            }
        }
        out
    }

    #[test]
    #[serial_test::serial]
    fn an_eval_defined_workload_wins_over_a_user_copy_and_runs_on_its_own_fixture() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        // Satisfies the same requirement and sorts first by name.
        let other = tmp.path().join("a-other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(".fixture.json"), r#"{"name": "a", "satisfies": "pg@2.1"}"#).unwrap();
        let eval = tmp.path().join("b-eval");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        register_all(tmp.path(), &[("a-other", &other), ("b-eval", &eval)]);
        std::fs::create_dir_all(tmp.path().join("workloads")).unwrap();
        std::fs::write(
            tmp.path().join("workloads/pg.json"),
            r#"{"workload":{"id":"pg","provider":"prompt","prompt":"stale copy"}}"#,
        )
        .unwrap();

        let loaded = load("pg", Some(tmp.path())).unwrap();
        assert_eq!(loaded.source, crate::workloads::types::WorkloadSource::Eval);
        assert_eq!(loaded.manifest.workload.prompt.as_deref(), Some("from the eval"));
        let note = shadowed_note(&loaded, tmp.path()).expect("the user copy is named");
        assert!(note.contains("workloads/pg.json is ignored"), "{note}");
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        assert_eq!(resolve_source_sandbox(&loaded, &paths).unwrap(), eval.canonicalize().unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn an_eval_workload_must_bind_its_own_fixture() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", Some("pg@2.0"));
        register_all(tmp.path(), &[("eval-fx", &eval)]);
        let err = load("pg", Some(tmp.path())).unwrap_err().to_string();
        assert!(err.contains("must bind its own fixture") && err.contains("\"pg@2.1\""), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn two_evals_defining_one_workload_are_refused() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let (one, two) = (tmp.path().join("one"), tmp.path().join("two"));
        eval_fixture(&one, "pg@2.1", "pg", None);
        eval_fixture(&two, "pg@2.2", "pg", None);
        register_all(tmp.path(), &[("one", &one), ("two", &two)]);
        let err = load("pg", Some(tmp.path())).unwrap_err().to_string();
        assert!(err.contains("more than one registered fixture") && err.contains("`one`, `two`"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn the_sandbox_never_holds_the_eval_folder_and_the_run_names_the_workload_it_used() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        register_all(tmp.path(), &[("eval-fx", &eval)]);
        let per_run = tmp.path().join("run/sandbox");
        std::fs::create_dir_all(tmp.path().join("run")).unwrap();
        let baseline = materialize_sandbox(&eval, &per_run, Prune::Unbound.eval_dir(&eval).as_deref(), true).unwrap();
        // Why: #3312.
        let own = fs::read_to_string(eval.join(".fixture.json")).unwrap();
        let shown = fs::read_to_string(per_run.join(".fixture.json")).unwrap();
        assert!(own.contains("eval_dir") && !shown.contains("eval"), "the model's copy names the eval's folder: {shown}");
        assert_eq!(baseline.as_deref(), Some(crate::lab::sandbox_hash::hash_fixture_dir(&eval).unwrap().as_str()), "the hash is of the fixture's own files");
        assert!(per_run.join("src/a.js").is_file());
        assert!(!per_run.join("eval").exists(), "the grader's folder reached the model's sandbox");

        let run_dir = tmp.path().join("run");
        std::fs::write(run_dir.join(MANIFEST_FILE), r#"{"run_id": "r", "fixture": {"baseline_hash": "h"}}"#).unwrap();
        record_what_ran(&run_dir, &load("pg", None).unwrap(), Some(("eval/workloads/sandbox".into(), "blake3:s".into())), &[]).unwrap();
        assert_eq!(RunManifest::read(&run_dir).unwrap().fixture.unwrap().extras["eval_inputs"], serde_json::json!({"eval/workloads/sandbox": "blake3:s"}));
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(run_dir.join(MANIFEST_FILE)).unwrap()).unwrap();
        let doc = std::fs::read(eval.join("eval/workloads/pg.json")).unwrap();
        assert_eq!(written["fixture"]["eval_dir"], "eval");
        assert_eq!(written["fixture"]["workload_path"], "eval/workloads/pg.json");
        assert_eq!(written["fixture"]["workload_sha256"], crate::lab::submit::sha256::hex(&doc));
        assert_eq!(written["fixture"]["baseline_hash"], "h");
    }

    /// Why: #3312.
    #[cfg(unix)]
    #[test]
    fn a_linked_manifest_is_never_written_through() {
        let tmp = TempDir::new().unwrap();
        let (own, per_run) = (tmp.path().join("own.json"), tmp.path().join("sandbox"));
        fs::create_dir(&per_run).unwrap();
        fs::write(&own, r#"{"name": "x", "eval_dir": "eval"}"#).unwrap();
        std::os::unix::fs::symlink(&own, per_run.join(".fixture.json")).unwrap();
        hide_eval(&per_run, "eval").unwrap();
        assert!(fs::read_to_string(&own).unwrap().contains("eval_dir"), "the fixture's own manifest was rewritten");
        assert!(!fs::read_to_string(per_run.join(".fixture.json")).unwrap().contains("eval"));
    }

    /// Why: #3361.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn an_eval_cannot_reach_through_a_symlink() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let outside = tmp.path().join("outside.json");
        std::fs::write(&outside, r#"{"workload":{"id":"pg","provider":"prompt","prompt":"outside","requires_fixture":"pg@2.1"}}"#).unwrap();

        let linked_doc = tmp.path().join("linked-doc");
        eval_fixture(&linked_doc, "pg@2.1", "pg", None);
        std::fs::remove_file(linked_doc.join("eval/workloads/pg.json")).unwrap();
        symlink(&outside, linked_doc.join("eval/workloads/pg.json")).unwrap();
        register_all(tmp.path(), &[("linked-doc", &linked_doc)]);
        let loaded = load("pg", Some(tmp.path()));
        assert!(
            loaded.as_ref().map_or(true, |l| l.source != crate::workloads::types::WorkloadSource::Eval),
            "a symlinked document must not load as the eval's"
        );
        let home = crate::workloads::load::eval_homes().pop().unwrap();
        assert!(home.document("pg").is_none());
        for id in ["../outside", "/etc/passwd", "a/b", ""] {
            assert!(home.document(id).is_none(), "{id}");
        }

        let linked_dir = tmp.path().join("linked-dir");
        std::fs::create_dir_all(linked_dir.join("secret")).unwrap();
        std::fs::write(linked_dir.join("secret/mutant.txt"), "secret").unwrap();
        std::fs::write(linked_dir.join(".fixture.json"), r#"{"name": "x", "satisfies": "pg@2.1", "eval_dir": "eval"}"#).unwrap();
        symlink("secret", linked_dir.join("eval")).unwrap();
        let per_run = tmp.path().join("run2/sandbox");
        std::fs::create_dir_all(tmp.path().join("run2")).unwrap();
        let err = materialize_sandbox(&linked_dir, &per_run, Some("eval"), true).unwrap_err().to_string();
        assert!(err.contains("eval_dir") && err.contains("symlink"), "{err}");
        assert!(!per_run.join("secret").exists());
    }

    /// Why: #3361.
    #[test]
    #[serial_test::serial]
    fn an_eval_document_must_be_named_for_its_id() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        std::fs::write(
            eval.join("eval/workloads/pg.json"),
            r#"{"workload":{"id":"other","provider":"prompt","prompt":"x","requires_fixture":"pg@2.1"}}"#,
        )
        .unwrap();
        register_all(tmp.path(), &[("eval-fx", &eval)]);
        let err = load("pg", Some(tmp.path())).unwrap_err().to_string();
        assert!(err.contains("declares id \"other\"") && err.contains("named for \"pg\""), "{err}");
    }

    /// Why: #3361.
    #[test]
    #[serial_test::serial]
    fn the_preflight_checks_the_evals_own_fixture() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let other = tmp.path().join("a-other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(".fixture.json"), r#"{"name": "a", "satisfies": "pg@2.1", "bogus_key": 1}"#).unwrap();
        let eval = tmp.path().join("b-eval");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        register_all(tmp.path(), &[("a-other", &other), ("b-eval", &eval)]);
        let scope = darkmux_types::config_enum::Scope::LabRun;
        let loaded = load("pg", Some(tmp.path())).unwrap();
        assert_eq!(crate::user_files::preflight_workload(scope, None, Some(&loaded)), Ok(()), "a bad manifest on a fixture the run does not use refused it");

        std::fs::write(eval.join(".fixture.json"), r#"{"name": "x", "satisfies": "pg@2.1", "eval_dir": "eval", "bogus_key": 1}"#).unwrap();
        let refusal = crate::user_files::preflight_workload(scope, None, Some(&loaded)).unwrap_err().to_string();
        assert!(refusal.contains("bogus_key"), "the eval's own bad manifest went unchecked: {refusal}");
    }

    #[test]
    #[serial_test::serial]
    fn resolver_returns_registered_fixture_path_when_requires_matches() {
        use crate::lab::registry::{default_registry_path, LabRegistry};
        use crate::workloads::types::{
            LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec,
        };
        use std::collections::BTreeMap;
        let tmp = TempDir::new().unwrap();
        // The resolver reads the registry at the darkmux root, not from `paths`. Why: #2613.
        let _home_guard = HomeGuard::set(tmp.path());
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let fixture_dir = tmp.path().join("my-fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        std::fs::write(
            fixture_dir.join(".fixture.json"),
            r#"{"name": "my-fx", "satisfies": "demo-shape@1.0"}"#,
        )
        .unwrap();
        std::fs::write(fixture_dir.join("source.txt"), "baseline").unwrap();

        let mut registry = LabRegistry::default();
        registry.register(&fixture_dir, None, false).unwrap();
        registry.save(&default_registry_path(&paths)).unwrap();

        let loaded = LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "coding-task".into(),
                    description: None,
                    role: Some("coder".into()),
                    prompt: Some("do work".into()),
                    prompt_file: None,
                    sandbox_seed: None,
                    setup_content: BTreeMap::new(),
                    requires_external_sandbox: true,
                    requires_fixture: Some("demo-shape@1.0".into()),
                    verify: None,
                    expected: None,
                    image: None,
                    trials: None,
                    task_timeout_seconds: None,
                    chain_depths: None,
                    reply_room: None,
                    seed: None,
                    extras: BTreeMap::new(),
                },
            },
            base_dir: tmp.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };

        let resolved = resolve_source_sandbox(&loaded, &paths).unwrap();
        let expected = fixture_dir.canonicalize().unwrap();
        assert_eq!(resolved, expected);
    }

    /// Pins the gap: matching is literal until #496 lands, then this flips.
    #[test]
    #[serial_test::serial]
    fn resolver_does_not_match_semver_operator_yet() {
        use crate::lab::registry::{default_registry_path, LabRegistry};
        use crate::workloads::types::{
            LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec,
        };
        use std::collections::BTreeMap;
        let tmp = TempDir::new().unwrap();
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let fixture_dir = tmp.path().join("my-fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        std::fs::write(
            fixture_dir.join(".fixture.json"),
            r#"{"name": "my-fx", "satisfies": "shape@1.0"}"#,
        )
        .unwrap();
        std::fs::write(fixture_dir.join("s.txt"), "x").unwrap();
        let mut registry = LabRegistry::default();
        registry.register(&fixture_dir, None, false).unwrap();
        registry.save(&default_registry_path(&paths)).unwrap();

        let loaded = LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "coding-task".into(),
                    description: None,
                    role: Some("coder".into()),
                    prompt: Some("x".into()),
                    prompt_file: None,
                    sandbox_seed: None,
                    setup_content: BTreeMap::new(),
                    requires_external_sandbox: true,
                    requires_fixture: Some("shape@>=1.0".into()),
                    verify: None,
                    expected: None,
                    image: None,
                    trials: None,
                    task_timeout_seconds: None,
                    chain_depths: None,
                    reply_room: None,
                    seed: None,
                    extras: BTreeMap::new(),
                },
            },
            base_dir: tmp.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        let err = resolve_source_sandbox(&loaded, &paths).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("shape@>=1.0"),
            "expected error to name the unsatisfied requirement: {msg}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn resolver_errors_when_required_fixture_not_registered() {
        use crate::workloads::types::{LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec};
        use std::collections::BTreeMap;
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let loaded = LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "coding-task".into(),
                    description: None,
                    role: Some("coder".into()),
                    prompt: Some("do the thing".into()),
                    prompt_file: None,
                    sandbox_seed: None,
                    setup_content: BTreeMap::new(),
                    requires_external_sandbox: true,
                    requires_fixture: Some("never-registered@1.0".into()),
                    verify: None,
                    expected: None,
                    image: None,
                    trials: None,
                    task_timeout_seconds: None,
                    chain_depths: None,
                    reply_room: None,
                    seed: None,
                    extras: BTreeMap::new(),
                },
            },
            base_dir: tmp.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        let err = resolve_source_sandbox(&loaded, &paths).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("never-registered@1.0"), "got: {msg}");
        assert!(msg.contains("darkmux lab fixture register"), "got: {msg}");
        assert!(msg.contains("darkmux lab fixture list"), "got: {msg}");
        assert!(
            msg.contains(&paths.root.join("lab-registry.json").display().to_string()),
            "error must name the registry path actually consulted: got: {msg}"
        );
    }

    /// Why: #2613.
    #[test]
    #[serial_test::serial]
    fn resolver_fixture_registry_ignores_project_local_darkmux_in_cwd() {
        use crate::workloads::types::{LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec};
        use std::collections::BTreeMap;

        let real_home = TempDir::new().unwrap();
        let _real_home_guard = RealHomeGuard::set(real_home.path());

        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join(".darkmux")).unwrap();
        let _cwd_guard = CwdGuard::new(project.path());

        let auto_paths = paths::resolve(ResolveScope::ForceUser);
        assert_eq!(auto_paths.scope, paths::Scope::User, "cwd's .darkmux/ is not the root");

        let loaded = LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "coding-task".into(),
                    description: None,
                    role: Some("coder".into()),
                    prompt: Some("do the thing".into()),
                    prompt_file: None,
                    sandbox_seed: None,
                    setup_content: BTreeMap::new(),
                    requires_external_sandbox: true,
                    requires_fixture: Some("never-registered@1.0".into()),
                    verify: None,
                    expected: None,
                    image: None,
                    trials: None,
                    task_timeout_seconds: None,
                    chain_depths: None,
                    reply_room: None,
                    seed: None,
                    extras: BTreeMap::new(),
                },
            },
            base_dir: project.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        let err = resolve_source_sandbox(&loaded, &auto_paths).unwrap_err();
        let msg = format!("{err:#}");

        let home_registry = real_home.path().join(".darkmux").join("lab-registry.json");
        let bypassed_project_registry = project.path().join(".darkmux").join("lab-registry.json");

        assert!(
            msg.contains(&home_registry.display().to_string()),
            "must name the home-tier registry actually consulted: {msg}"
        );
        assert!(
            !msg.contains(&bypassed_project_registry.display().to_string()),
            "must not name the project-local registry — it was never consulted: {msg}"
        );
    }

    /// The positive twin: naming the right path in an error does not prove it was read. Why: #2613.
    #[test]
    #[serial_test::serial]
    fn resolver_fixture_registry_resolves_from_project_local_cwd_when_registered_at_home() {
        use crate::lab::registry::{default_registry_path, LabRegistry};
        use crate::workloads::types::{LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec};
        use std::collections::BTreeMap;

        let real_home = TempDir::new().unwrap();
        let _real_home_guard = RealHomeGuard::set(real_home.path());

        let fixture_dir = real_home.path().join("my-fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        std::fs::write(
            fixture_dir.join(".fixture.json"),
            r#"{"name": "my-fx", "satisfies": "demo-shape@1.0"}"#,
        )
        .unwrap();
        std::fs::write(fixture_dir.join("source.txt"), "baseline").unwrap();

        let home_paths = paths::resolve(ResolveScope::ForceUser);
        let mut registry = LabRegistry::default();
        registry.register(&fixture_dir, None, false).unwrap();
        registry.save(&default_registry_path(&home_paths)).unwrap();

        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join(".darkmux")).unwrap();
        let _cwd_guard = CwdGuard::new(project.path());

        let auto_paths = paths::resolve(ResolveScope::ForceUser);
        assert_eq!(auto_paths.scope, paths::Scope::User, "cwd's .darkmux/ is not the root");

        let loaded = LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "coding-task".into(),
                    description: None,
                    role: Some("coder".into()),
                    prompt: Some("do the thing".into()),
                    prompt_file: None,
                    sandbox_seed: None,
                    setup_content: BTreeMap::new(),
                    requires_external_sandbox: true,
                    requires_fixture: Some("demo-shape@1.0".into()),
                    verify: None,
                    expected: None,
                    image: None,
                    trials: None,
                    task_timeout_seconds: None,
                    chain_depths: None,
                    reply_room: None,
                    seed: None,
                    extras: BTreeMap::new(),
                },
            },
            base_dir: project.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };

        let resolved = resolve_source_sandbox(&loaded, &auto_paths).unwrap();
        let expected = fixture_dir.canonicalize().unwrap();
        assert_eq!(resolved, expected);
    }

    /// Why: #2613.
    #[test]
    #[serial_test::serial]
    fn resolver_fixture_registry_honors_darkmux_home_override() {
        use crate::workloads::types::{LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec};
        use std::collections::BTreeMap;

        let dark_home = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(dark_home.path());

        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join(".darkmux")).unwrap();
        let _cwd_guard = CwdGuard::new(project.path());

        let paths = paths::resolve(ResolveScope::ForceUser);
        assert_eq!(
            paths.root, dark_home.path(),
            "sanity: DARKMUX_HOME must win over the project-local .darkmux/ \
             in cwd, or this test isn't exercising the state under test"
        );

        let loaded = LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "coding-task".into(),
                    description: None,
                    role: Some("coder".into()),
                    prompt: Some("do the thing".into()),
                    prompt_file: None,
                    sandbox_seed: None,
                    setup_content: BTreeMap::new(),
                    requires_external_sandbox: true,
                    requires_fixture: Some("never-registered@1.0".into()),
                    verify: None,
                    expected: None,
                    image: None,
                    trials: None,
                    task_timeout_seconds: None,
                    chain_depths: None,
                    reply_room: None,
                    seed: None,
                    extras: BTreeMap::new(),
                },
            },
            base_dir: project.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        let err = resolve_source_sandbox(&loaded, &paths).unwrap_err();
        let msg = format!("{err:#}");

        let dark_home_registry = dark_home.path().join("lab-registry.json");
        let bypassed_project_registry = project.path().join(".darkmux").join("lab-registry.json");

        assert!(
            msg.contains(&dark_home_registry.display().to_string()),
            "must name the DARKMUX_HOME-rooted registry actually consulted: {msg}"
        );
        assert!(
            !msg.contains(&bypassed_project_registry.display().to_string()),
            "must not name the project-local registry that was never consulted: {msg}"
        );
    }

    /// Why: #3320.
    #[test]
    fn a_run_records_the_machine_it_ran_on() {
        let tmp = TempDir::new().unwrap();
        RunManifest { workload: Some("w".into()), ..Default::default() }.write(tmp.path()).unwrap();
        record_model_hardware(tmp.path(), &[]).unwrap();
        let got = RunManifest::read(tmp.path()).unwrap().hardware.expect("recorded with the run, not read at submit");
        assert_eq!(got, crate::lab::ran_with::RunHardware::of(darkmux_platform::current()));
    }

    /// Why: #2494.
    #[test]
    fn enrich_never_lowers_a_higher_schema_version_the_provider_wrote() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run-v5");
        std::fs::create_dir_all(&run_dir).unwrap();
        let source_sandbox = tmp.path().join("source-sandbox");
        std::fs::create_dir_all(&source_sandbox).unwrap();
        std::fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version": 5, "run_id": "r", "verify": {"passed": false, "details": "3 failing"}}"#,
        )
        .unwrap();

        enrich_manifest_with_fixture_info(&run_dir, Some("blake3:h"), &source_sandbox).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(run_dir.join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            parsed["schema_version"], 5,
            "the enricher must not stamp its own v4 over a provider's v5"
        );
        assert_eq!(
            parsed["verify"]["passed"], false,
            "the verify object must survive enrichment"
        );
        assert!(parsed.get("fixture").is_some(), "fixture still added");
    }

    /// Why: #489.
    #[test]
    fn enrich_adds_fixture_section_to_existing_manifest() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let source_sandbox = tmp.path().join("source-sandbox");
        std::fs::create_dir_all(&source_sandbox).unwrap();
        std::fs::write(
            run_dir.join("manifest.json"),
            r#"{
            "schema_version": 3,
                "run_id": "test-run-1",
                "workload": "demo",
                "final_hash": "blake3:abc"
            }"#,
        )
        .unwrap();

        enrich_manifest_with_fixture_info(
            &run_dir,
            Some("blake3:source-hash"),
            &source_sandbox,
        )
        .unwrap();

        let raw = std::fs::read_to_string(run_dir.join("manifest.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["schema_version"], 4);
        assert_eq!(parsed["run_id"], "test-run-1");
        assert_eq!(parsed["final_hash"], "blake3:abc");
        assert_eq!(parsed["fixture"]["baseline_hash"], "blake3:source-hash");
        assert!(parsed["fixture"]["source_path"].is_string());
    }

    #[test]
    fn enrich_records_the_darkmux_build_that_ran() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("manifest.json"), r#"{"schema_version": 6, "run_id": "r"}"#).unwrap();
        enrich_manifest_with_fixture_info(&run_dir, None, tmp.path()).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(parsed["darkmux"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            serde_json::from_value::<darkmux_types::BuildInfo>(parsed["darkmux"].clone()).unwrap(),
            darkmux_types::build_info()
        );
        let live = darkmux_platform::current().os_release().map(|r| r.name);
        assert_eq!(parsed["os"].as_str().map(str::to_string), live, "the OS name is recorded with the run");
    }

    #[test]
    fn enrich_records_null_when_baseline_hash_missing() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let source_sandbox = tmp.path().join("source-sandbox");
        std::fs::create_dir_all(&source_sandbox).unwrap();
        std::fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version": 3, "run_id": "r1"}"#,
        )
        .unwrap();

        enrich_manifest_with_fixture_info(&run_dir, None, &source_sandbox).unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(run_dir.join("manifest.json")).unwrap())
                .unwrap();
        assert!(parsed["fixture"]["baseline_hash"].is_null());
        assert!(parsed["fixture"]["source_path"].is_string());
    }

    /// Why: #496.
    #[test]
    fn enrich_records_null_source_path_when_source_missing() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let source_sandbox = tmp.path().join("does-not-exist");
        std::fs::write(
            run_dir.join("manifest.json"),
            r#"{"schema_version": 3, "run_id": "r1"}"#,
        )
        .unwrap();

        enrich_manifest_with_fixture_info(&run_dir, Some("blake3:x"), &source_sandbox).unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(run_dir.join("manifest.json")).unwrap())
                .unwrap();
        assert!(
            parsed["fixture"]["source_path"].is_null(),
            "source_path should be null when source is missing, got: {}",
            parsed["fixture"]["source_path"]
        );
    }

    #[test]
    fn enrich_errors_on_missing_manifest() {
        let tmp = TempDir::new().unwrap();
        let run_dir = tmp.path().join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let err = enrich_manifest_with_fixture_info(&run_dir, None, tmp.path()).unwrap_err();
        assert!(err.to_string().contains("manifest.json not present"), "got: {err}");
    }

    #[test]
    fn missing_source_sandbox_yields_empty_per_run_dir() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("does-not-exist");
        let runs_dir = tmp.path().join("runs");
        std::fs::create_dir_all(&runs_dir).unwrap();
        let run_dir = runs_dir.join("run-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let per_run_sandbox = run_dir.join("sandbox");

        // Copies `materialize_sandbox`'s branch rather than calling it.
        if source.exists() {
            crate::lab::cow_clone::cow_clone_dir(&source, &per_run_sandbox).unwrap();
        } else {
            std::fs::create_dir_all(&per_run_sandbox).unwrap();
        }

        assert!(per_run_sandbox.exists());
        assert!(per_run_sandbox.is_dir());
        let entries: Vec<_> = std::fs::read_dir(&per_run_sandbox).unwrap().collect();
        assert_eq!(entries.len(), 0, "per-run sandbox should be empty");
    }

    #[serial_test::serial]
    #[test]
    fn run_errors_when_no_default_profile_and_no_explicit() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("profiles.json");
        fs::write(
            &cfg,
            r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#,
        )
        .unwrap();
        // The workload user tier is the darkmux root, never the cwd. Why: #2590.
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("workloads")).unwrap();
        fs::write(
            home.join("workloads").join("q.json"),
            r#"{"workload":{"id":"q","provider":"prompt","prompt":"hi"}}"#,
        )
        .unwrap();
        let _home_guard = HomeGuard::set(&home);
        let err = lab_run(RunOpts {
            workload_id: "q".into(),
            profile_name: None,
            runs: 1,
            config_path: Some(cfg.to_str().unwrap().into()),
            quiet: true,
            loop_override: None,
            inject_context: None,
            loop_caps: Vec::new(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("Set `\"default_profile\": \"<name>\"`"), "{err}");
    }

    /// Covers the closure wiring inside `lab_run`, which the lifecycle and serve tests cannot. Why: #2511.
    #[test]
    #[serial_test::serial]
    fn lab_run_wires_the_providers_session_id_to_the_lifecycle_record() {
        use crate::workloads::types::{
            InspectionReport, LoadedWorkload, RunResult, VerifyOutcome, WorkloadProvider,
        };

        struct StubProvider2511;
        impl WorkloadProvider for StubProvider2511 {
            fn id(&self) -> &'static str {
                "stub-2511-session-join"
            }
            fn setup(&self, _: &LoadedWorkload, _: &Path, _: &Path) -> Result<()> {
                Ok(())
            }
            fn run(
                &self,
                _: &LoadedWorkload,
                _: &Path,
                _: &Path,
                _: &darkmux_types::Profile,
                _: &str,
                _: Option<&str>,
                _: Option<&crate::lab::loop_report::LoopCompactionOverride>,
                run: &darkmux_types::session_id::RunId,
                on_session_id: &mut dyn FnMut(&darkmux_types::session_id::SessionId),
            ) -> Result<RunResult> {
                on_session_id(&darkmux_types::session_id::SessionId::adhoc(run.clone(), "stub", "darkmux-stub-2511-session-join-test"));
                Ok(RunResult {
                    escalation: None,
                    ok: true,
                    duration_ms: 1,
                    verify: Some(VerifyOutcome { passed: true, details: "stub".into() }),
                    error: None,
                    placement: None,
                    sandbox_changed: None,
                })
            }
            fn inspect(&self, _: &LoadedWorkload, _: &Path) -> Result<InspectionReport> {
                Ok(InspectionReport::default())
            }
        }
        // Registration is process-global and refuses a second call.
        let _ = crate::workloads::registry::register(Box::new(StubProvider2511));

        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("profiles.json");
        fs::write(
            &cfg,
            r#"{"default_profile":"fast","profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#,
        )
        .unwrap();

        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("workloads")).unwrap();
        fs::write(
            home.join("workloads").join("stub-2511-workload.json"),
            r#"{"workload":{"id":"stub-2511-workload","provider":"stub-2511-session-join","prompt":"hi"}}"#,
        )
        .unwrap();
        let _home_guard = HomeGuard::set(&home);

        let outcomes = lab_run(RunOpts {
            workload_id: "stub-2511-workload".into(),
            profile_name: None,
            runs: 1,
            config_path: Some(cfg.to_str().unwrap().into()),
            quiet: true,
            loop_override: None,
            inject_context: None,
            loop_caps: Vec::new(),
        })
        .unwrap();

        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        let rec = lifecycle::read(&outcomes[0].run_dir).expect("lifecycle record must exist");
        assert_eq!(rec.status, lifecycle::LifecycleStatus::Complete);
        assert_eq!(
            rec.session_id.as_deref(),
            Some(darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::lab(rec.run_id.clone()).unwrap(), "stub", "darkmux-stub-2511-session-join-test").wire().as_str()),
            "lab_run must wire the provider's on_session_id callback through to the \
             lifecycle record: {rec:?}"
        );
    }

    /// Why: #3775.
    #[test]
    #[serial_test::serial]
    fn an_eval_whose_runs_could_not_be_shared_is_named_before_the_run() {
        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        register_all(tmp.path(), &[("eval-fx", &eval)]);
        let paths = paths::DarkmuxPaths::under_root(tmp.path().to_path_buf());
        let mut loaded = load("pg", Some(tmp.path())).unwrap();
        assert_eq!(unshareable_reason(&loaded, &paths), None, "not a git checkout");
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&eval).status().unwrap().success());
        assert!(unshareable_reason(&loaded, &paths).unwrap().contains("uncommitted changes"));
        loaded.eval_document = None;
        assert_eq!(unshareable_reason(&loaded, &paths), None, "a workload of no eval is never shared");
    }

    /// The provider edits the document while the run goes on, and the next run of the batch loads nothing again.
    /// Why: #3776.
    #[test]
    #[serial_test::serial]
    fn every_run_of_a_batch_names_the_eval_document_that_was_loaded_not_one_edited_since() {
        use crate::workloads::types::{InspectionReport, LoadedWorkload, RunResult, WorkloadProvider};

        struct EditsTheEval3776;
        impl WorkloadProvider for EditsTheEval3776 {
            fn id(&self) -> &'static str {
                "stub-3776-edits"
            }
            fn dispatch_role(&self, loaded: &LoadedWorkload) -> Option<String> {
                loaded.manifest.workload.role.clone()
            }
            fn setup(&self, _: &LoadedWorkload, _: &Path, _: &Path) -> Result<()> {
                Ok(())
            }
            fn run(
                &self,
                loaded: &LoadedWorkload,
                run_dir: &Path,
                _: &Path,
                _: &darkmux_types::Profile,
                _: &str,
                _: Option<&str>,
                _: Option<&crate::lab::loop_report::LoopCompactionOverride>,
                _: &darkmux_types::session_id::RunId,
                _: &mut dyn FnMut(&darkmux_types::session_id::SessionId),
            ) -> Result<RunResult> {
                fs::write(run_dir.join(MANIFEST_FILE), r#"{"run_id": "r"}"#)?;
                fs::write(loaded.base_dir.join("pg.json"), "edited while the run went on")?;
                fs::write(loaded.base_dir.join("../roles/judge.md"), "edited while the run went on")?;
                Ok(RunResult { escalation: None, ok: true, duration_ms: 1, verify: None, error: None, placement: None, sandbox_changed: None })
            }
            fn inspect(&self, _: &LoadedWorkload, _: &Path) -> Result<InspectionReport> {
                Ok(InspectionReport::default())
            }
        }
        // Registration is process-global and refuses a second call.
        let _ = crate::workloads::registry::register(Box::new(EditsTheEval3776));

        let tmp = TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(tmp.path());
        let eval = tmp.path().join("eval-fx");
        eval_fixture(&eval, "pg@2.1", "pg", None);
        let doc = eval.join("eval/workloads/pg.json");
        let loaded = fs::read_to_string(&doc).unwrap().replace(r#""prompt","prompt""#, r#""stub-3776-edits","role":"judge","prompt""#);
        fs::write(&doc, &loaded).unwrap();
        fs::write(eval.join(".fixture.json"), r#"{"schema_version":"1.2","name":"x","satisfies":"pg@2.1","eval_dir":"eval"}"#).unwrap();
        let role = [("json", r#"{"id":"judge","description":"d","skills":[],"tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#), ("md", "Judge it.")];
        fs::create_dir_all(eval.join("eval/roles")).unwrap();
        for (ext, text) in role {
            fs::write(eval.join(format!("eval/roles/judge.{ext}")), text).unwrap();
        }
        register_all(tmp.path(), &[("eval-fx", &eval)]);
        let cfg = tmp.path().join("profiles.json");
        fs::write(&cfg, r#"{"default_profile":"fast","profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#).unwrap();

        let outcomes =
            lab_run(RunOpts { runs: 2, config_path: Some(cfg.to_str().unwrap().into()), ..one_run("pg") }).unwrap();

        assert_eq!(outcomes.len(), 2);
        for o in &outcomes {
            let written = RunManifest::read(&o.run_dir).unwrap().fixture.unwrap().extras;
            assert_eq!(written["workload_sha256"], crate::lab::submit::sha256::hex(loaded.as_bytes()), "{}", o.run_id);
            assert_eq!(written["workload_path"], "eval/workloads/pg.json");
            let read: serde_json::Map<_, _> = role
                .iter()
                .map(|(ext, text)| (format!("eval/roles/judge.{ext}"), crate::lab::submit::sha256::hex(text.as_bytes()).into()))
                .collect();
            assert_eq!(written["eval_inputs"], serde_json::Value::Object(read), "{}", o.run_id);
        }
    }

    /// Each `setup` flips the setting under the batch, so a fresh read would show here. Why: #3832.
    #[test]
    #[serial_test::serial]
    fn every_run_of_a_batch_gets_the_placement_the_preflight_read() {
        use crate::workloads::types::{InspectionReport, LoadedWorkload, RunResult, VerifyOutcome, WorkloadProvider};
        use std::sync::Mutex;

        static SEEN: Mutex<Vec<Option<std::result::Result<darkmux_sandbox::BackendKind, String>>>> = Mutex::new(Vec::new());
        SEEN.lock().unwrap().clear();
        struct PlacementStub3832;
        impl WorkloadProvider for PlacementStub3832 {
            fn id(&self) -> &'static str {
                "stub-3832-placement"
            }
            fn setup(&self, _: &LoadedWorkload, _: &Path, _: &Path) -> Result<()> {
                unsafe { std::env::set_var("DARKMUX_SANDBOX", "seatbelt") };
                Ok(())
            }
            fn run(
                &self,
                loaded: &LoadedWorkload,
                _: &Path,
                _: &Path,
                _: &darkmux_types::Profile,
                _: &str,
                _: Option<&str>,
                _: Option<&crate::lab::loop_report::LoopCompactionOverride>,
                _: &darkmux_types::session_id::RunId,
                _: &mut dyn FnMut(&darkmux_types::session_id::SessionId),
            ) -> Result<RunResult> {
                SEEN.lock().unwrap().push(loaded.placement.as_ref().map(|p| p.sandbox.clone()));
                Ok(RunResult {
                    escalation: None,
                    ok: true,
                    duration_ms: 1,
                    verify: Some(VerifyOutcome { passed: true, details: "stub".into() }),
                    error: None,
                    placement: None,
                    sandbox_changed: None,
                })
            }
            fn inspect(&self, _: &LoadedWorkload, _: &Path) -> Result<InspectionReport> {
                Ok(InspectionReport::default())
            }
        }
        let _ = crate::workloads::registry::register(Box::new(PlacementStub3832));

        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("profiles.json");
        fs::write(&cfg, r#"{"default_profile":"fast","profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#).unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("workloads")).unwrap();
        let workload_id = "stub-3832-placement-workload";
        fs::write(
            home.join("workloads").join(format!("{workload_id}.json")),
            format!(r#"{{"workload":{{"id":"{workload_id}","provider":"stub-3832-placement","prompt":"hi"}}}}"#),
        )
        .unwrap();
        let _home_guard = HomeGuard::set(&home);
        let prev = std::env::var("DARKMUX_SANDBOX").ok();
        unsafe { std::env::set_var("DARKMUX_SANDBOX", "docker") };
        let outcome = lab_run(RunOpts {
            workload_id: workload_id.into(),
            profile_name: None,
            runs: 2,
            config_path: Some(cfg.to_str().unwrap().to_string()),
            quiet: true,
            loop_override: None,
            inject_context: None,
            loop_caps: Vec::new(),
        });
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SANDBOX", v),
                None => std::env::remove_var("DARKMUX_SANDBOX"),
            }
        }
        outcome.unwrap();
        let seen = SEEN.lock().unwrap().clone();
        assert_eq!(seen, vec![Some(Ok(darkmux_sandbox::BackendKind::Docker)); 2], "the preflight's read, every run");
    }

    #[test]
    #[serial_test::serial]
    fn lab_run_wires_the_session_id_before_the_simulated_dispatch_completes_not_after() {
        use crate::workloads::types::{
            InspectionReport, LoadedWorkload, RunResult, VerifyOutcome, WorkloadProvider,
        };
        use std::sync::{Condvar, Mutex, OnceLock};
        use std::time::{Duration, Instant};

        // Process-global like the registry; reset at the top, since a failed run may leave it released.
        static GATE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
        fn gate() -> &'static (Mutex<bool>, Condvar) {
            GATE.get_or_init(|| (Mutex::new(false), Condvar::new()))
        }
        *gate().0.lock().unwrap() = false;

        struct OrderingStubProvider2511;
        impl WorkloadProvider for OrderingStubProvider2511 {
            fn id(&self) -> &'static str {
                "stub-2511-session-join-ordering"
            }
            fn setup(&self, _: &LoadedWorkload, _: &Path, _: &Path) -> Result<()> {
                Ok(())
            }
            fn run(
                &self,
                _: &LoadedWorkload,
                _: &Path,
                _: &Path,
                _: &darkmux_types::Profile,
                _: &str,
                _: Option<&str>,
                _: Option<&crate::lab::loop_report::LoopCompactionOverride>,
                run: &darkmux_types::session_id::RunId,
                on_session_id: &mut dyn FnMut(&darkmux_types::session_id::SessionId),
            ) -> Result<RunResult> {
                // The wait stands in for the dispatch: a report moved after it would time out below. Why: #2511.
                on_session_id(&darkmux_types::session_id::SessionId::adhoc(run.clone(), "stub", "darkmux-stub-2511-ordering-test"));
                let (lock, cvar) = gate();
                let released = lock.lock().unwrap();
                let (_released, timeout) =
                    cvar.wait_timeout_while(released, Duration::from_secs(5), |r| !*r).unwrap();
                assert!(!timeout.timed_out(), "test thread never released the ordering gate");
                Ok(RunResult {
                    escalation: None,
                    ok: true,
                    duration_ms: 1,
                    verify: Some(VerifyOutcome { passed: true, details: "stub".into() }),
                    error: None,
                    placement: None,
                    sandbox_changed: None,
                })
            }
            fn inspect(&self, _: &LoadedWorkload, _: &Path) -> Result<InspectionReport> {
                Ok(InspectionReport::default())
            }
        }
        let _ = crate::workloads::registry::register(Box::new(OrderingStubProvider2511));

        let tmp = TempDir::new().unwrap();
        let cfg = tmp.path().join("profiles.json");
        fs::write(
            &cfg,
            r#"{"default_profile":"fast","profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}}}"#,
        )
        .unwrap();

        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("workloads")).unwrap();
        let workload_id = "stub-2511-ordering-workload";
        fs::write(
            home.join("workloads").join(format!("{workload_id}.json")),
            format!(
                r#"{{"workload":{{"id":"{workload_id}","provider":"stub-2511-session-join-ordering","prompt":"hi"}}}}"#
            ),
        )
        .unwrap();
        let _home_guard = HomeGuard::set(&home);

        let cfg_str = cfg.to_str().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            lab_run(RunOpts {
                workload_id: workload_id.into(),
                profile_name: None,
                runs: 1,
                config_path: Some(cfg_str),
                quiet: true,
                loop_override: None,
                inject_context: None,
                loop_caps: Vec::new(),
            })
        });

        // Bounded polls, so a regression fails instead of hanging; the run dir's name holds a clock stamp.
        let lab_dir = darkmux_types::config_access::lab_dir();
        let prefix = format!("{workload_id}-fast-");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut run_dir = None;
        while run_dir.is_none() && Instant::now() < deadline {
            if let Ok(entries) = std::fs::read_dir(&lab_dir) {
                for e in entries.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.starts_with(&prefix) && name.ends_with("-1") && e.path().join("lifecycle.json").is_file()
                    {
                        run_dir = Some(e.path());
                        break;
                    }
                }
            }
            if run_dir.is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let run_dir = run_dir.expect("run directory with a lifecycle record must appear");

        let mid_flight_deadline = Instant::now() + Duration::from_secs(5);
        let mut mid_flight = None;
        while mid_flight.is_none() && Instant::now() < mid_flight_deadline {
            if let Some(rec) = lifecycle::read(&run_dir) {
                if rec.session_id.is_some() {
                    mid_flight = Some(rec);
                }
            }
            if mid_flight.is_none() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let mid_flight = mid_flight.expect(
            "the session id must land on the lifecycle record WHILE the simulated dispatch is \
             still blocked — a regression that reports it only at the terminal write would \
             time out here instead",
        );
        assert_eq!(
            mid_flight.status,
            lifecycle::LifecycleStatus::Running,
            "the record must still read Running at the moment the session id is observed: {mid_flight:?}"
        );
        assert_eq!(mid_flight.session_id.as_deref(), Some(darkmux_types::session_id::SessionId::adhoc(darkmux_types::session_id::RunId::lab(mid_flight.run_id.clone()).unwrap(), "stub", "darkmux-stub-2511-ordering-test").wire().as_str()));

        *gate().0.lock().unwrap() = true;
        gate().1.notify_all();

        let outcomes = handle.join().unwrap().unwrap();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    }

    /// Why: #1004.
    #[test]
    fn apply_inject_context_prepends_or_noops() {
        use crate::workloads::types::{
            LoadedWorkload, WorkloadManifest, WorkloadSource, WorkloadSpec,
        };
        use std::collections::BTreeMap;
        let tmp = TempDir::new().unwrap();
        let mk = || LoadedWorkload {
            manifest: WorkloadManifest {
                schema_version: None,
                workload: WorkloadSpec {
                    runtimes: Default::default(),
                    id: "demo".into(),
                    provider: "prompt".into(),
                    description: None,
                    role: None,
                    prompt: Some("Do the task.".into()),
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
                },
            },
            base_dir: tmp.path().to_path_buf(),
            source: WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };

        let mut w = mk();
        let dir = w.base_dir.clone();
        apply_inject_context(&mut w, Some("<lessons>\n- rule\n</lessons>"), &dir);
        let p = w.manifest.workload.prompt.as_deref().unwrap();
        assert!(p.starts_with("<lessons>"), "context goes first: {p:?}");
        assert!(p.ends_with("Do the task."), "original prompt preserved: {p:?}");

        let mut w2 = mk();
        let dir2 = w2.base_dir.clone();
        apply_inject_context(&mut w2, None, &dir2);
        assert_eq!(w2.manifest.workload.prompt.as_deref(), Some("Do the task."));
        apply_inject_context(&mut w2, Some("   "), &dir2);
        assert_eq!(w2.manifest.workload.prompt.as_deref(), Some("Do the task."));
    }

    #[test]
    fn keys_only_the_prompt_provider_applies_are_refused_elsewhere() {
        let doc = |provider: &str| -> crate::workloads::types::LoadedWorkload {
            let text = serde_json::json!({"workload": {"id": "w", "provider": provider, "prompt": "x",
                "replyRoom": "context", "verify": {"expect": {"a": "1"}}}})
            .to_string();
            crate::workloads::types::LoadedWorkload {
                manifest: serde_json::from_str(&text).unwrap(),
                base_dir: std::path::PathBuf::from("/nonexistent"),
                source: crate::workloads::types::WorkloadSource::OnDisk,
                lab_inputs: None,
                image_runtimes: Default::default(),
                placement: None,
                eval_document: None,
            }
        };
        assert!(refuse_keys_another_provider_ignores(&doc("prompt")).is_ok());
        let err = refuse_keys_another_provider_ignores(&doc("coding-task")).unwrap_err().to_string();
        assert!(err.contains("replyRoom and verify.expect applies only to the `prompt` provider"), "{err}");
    }

    /// Why: #3353.
    #[test]
    fn a_grader_is_refused_outside_the_coding_task_provider() {
        let doc = |provider: &str| -> crate::workloads::types::LoadedWorkload {
            let text = serde_json::json!({"workload": {"id": "w", "provider": provider, "prompt": "x",
                "verify": {"grade": {"reply": {"asks": ["x"], "required": true}}}}})
            .to_string();
            crate::workloads::types::LoadedWorkload {
                manifest: serde_json::from_str(&text).unwrap(),
                base_dir: std::path::PathBuf::from("/nonexistent"),
                source: crate::workloads::types::WorkloadSource::OnDisk,
                lab_inputs: None,
                image_runtimes: Default::default(),
                placement: None,
                eval_document: None,
            }
        };
        assert!(refuse_keys_another_provider_ignores(&doc("coding-task")).is_ok());
        for provider in ["prompt", "tool-bench"] {
            let err = refuse_keys_another_provider_ignores(&doc(provider)).unwrap_err().to_string();
            assert!(err.contains("verify.grade is graded for the `coding-task` provider only so far"), "{err}");
        }
    }

    #[test]
    fn apply_inject_context_reads_the_prompt_file_where_it_is_told() {
        let tmp = TempDir::new().unwrap();
        let fixture = tmp.path().join("fixture");
        std::fs::create_dir_all(&fixture).unwrap();
        std::fs::write(fixture.join("in.txt"), "from the fixture").unwrap();
        let text = serde_json::json!({"workload": {"id": "w", "provider": "prompt", "promptFile": "in.txt",
            "requiresFixture": "f@1.0"}})
        .to_string();
        let mut w = crate::workloads::types::LoadedWorkload {
            manifest: serde_json::from_str(&text).unwrap(),
            base_dir: tmp.path().join("doc"),
            source: crate::workloads::types::WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        apply_inject_context(&mut w, Some("CTX"), &fixture);
        assert_eq!(w.manifest.workload.prompt.as_deref(), Some("CTX\n\nfrom the fixture"));
    }

    #[test]
    fn the_context_arm_reads_the_run_copy_only_for_a_fixture_bound_prompt_workload() {
        let tmp = TempDir::new().unwrap();
        let (doc, sandbox) = (tmp.path().join("doc"), tmp.path().join("run/sandbox"));
        std::fs::create_dir_all(&doc).unwrap();
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(doc.join("in.txt"), "beside the document").unwrap();
        std::fs::write(sandbox.join("in.txt"), "the run's copy").unwrap();
        let load = |provider: &str| crate::workloads::types::LoadedWorkload {
            manifest: serde_json::from_value(serde_json::json!({"workload": {"id": "w", "provider": provider,
                "promptFile": "in.txt", "requires_fixture": "f@1.0"}}))
            .unwrap(),
            base_dir: doc.clone(),
            source: crate::workloads::types::WorkloadSource::OnDisk,
            lab_inputs: None,
            image_runtimes: Default::default(),
            placement: None,
            eval_document: None,
        };
        let mut coding = load("coding-task");
        prepare_workload(&mut coding, Some("CTX")).unwrap();
        assert_eq!(coding.manifest.workload.prompt.as_deref(), Some("CTX\n\nbeside the document"));

        let mut prompt = load("prompt");
        prepare_workload(&mut prompt, Some("CTX")).unwrap();
        assert_eq!(prompt.manifest.workload.prompt, None, "nothing to read until the run's copy exists");
        let run = workload_for_run(&prompt, Some("CTX"), &sandbox);
        assert_eq!(run.manifest.workload.prompt.as_deref(), Some("CTX\n\nthe run's copy"));
        assert!(matches!(workload_for_run(&prompt, None, &sandbox), std::borrow::Cow::Borrowed(_)));
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
pub(crate) mod run_tests;
