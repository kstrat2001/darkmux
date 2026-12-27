//! `darkmux init`: skills, the optional SessionStart hook and doc merges. A re-run refreshes a `darkmux-*` skill
//! only when its installed copy is unmodified; `--force` overwrites an edit. Why: #1426, #1927.

use crate::init_detect::{Confirm, TerminalConfirm};
use crate::init_engine::{self, Outcome};
use crate::init_registry_text::{
    Fill, fill_placeholder_models, placeholder_profiles, remove_utility_binding, set_utility_binding, utility_n_ctx_span,
    utility_value_span,
};
use crate::skills;
use anyhow::{Context, Result, anyhow};
use darkmux_profiles::engine;
use darkmux_types::url_authority::redact_url;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct InitOptions {
    pub with_hook: bool,
    pub with_claude_md: Option<PathBuf>,
    pub with_agents_md: Option<PathBuf>,
    pub force: bool,
    pub dry_run: bool,
    pub engine_url: Option<String>,
    pub add_engine: Option<String>,
    pub engine_model: Option<String>,
    pub n_ctx: Option<u32>,
}

#[derive(Debug, Default)]
pub struct InitReport {
    pub profile_registry_path: Option<PathBuf>,
    pub profile_registry_created: bool,
    pub profile_registry_already_present: bool,
    /// Set when `init` left a registry it would have changed, or one it does not own.
    pub registry_left: Option<RegistryLeft>,
    /// Chosen from what LM Studio has, in place of `<your-worker-model-id>`. Why: #2038.
    pub worker_model_filled: Option<String>,
    /// The profiles that model was put in. Why: #3962.
    pub worker_profiles_filled: Vec<String>,
    pub worker_model_unfilled_reason: Option<String>,
    /// In place of a utility id LM Studio does not have. Why: #2053.
    pub utility_model_filled: Option<String>,
    pub utility_model_unfilled_reason: Option<String>,
    /// Sized from the machine's AI headroom, when it changed the shipped one. Why: #3020.
    pub utility_model_n_ctx: Option<u32>,
    pub utility_model_unregistered_reason: Option<String>,
    /// Set only when the engine is not LM Studio: an OpenAI-compatible server's endpoint id or URL. Why: #316.
    pub models_engine: Option<String>,
    pub engine: Option<Outcome>,
    pub engine_unrecorded: Option<String>,
    pub engine_set: Option<String>,
    pub engine_offer: Vec<String>,
    /// The engines darkmux starts servers for that are installed here. Why: #3569.
    pub detected: Option<darkmux_profiles::engine::detect::Detected>,
    pub engine_add: Option<(crate::init_detect::AddOutcome, PathBuf)>,
    pub config_path: Option<PathBuf>,
    pub config_created: bool,
    pub config_already_present: bool,
    pub config_gap: Option<ConfigGap>,
    pub skills_targets: Vec<PathBuf>,
    pub skills_installed: Vec<String>,
    pub skills_overwritten: Vec<String>,
    pub skills_skipped: Vec<String>,
    /// Locally modified (or unrecorded) skills, not refreshed; `--force` overwrites them. Why: #1927.
    pub skills_protected: Vec<String>,
    /// Always a subset of `skills_overwritten`. Why: #1927.
    pub skills_force_overwrote_modified: Vec<String>,
    /// Outside the `darkmux-*` namespace: never installed, even with `--force`. Why: #3795.
    pub skills_ignored: Vec<String>,
    pub hook_added: Option<PathBuf>,
    pub hook_already_present: bool,
    /// An entry Claude Code skips was replaced with one it runs. Why: #3983.
    pub hook_repaired: bool,
    pub claude_md_path: Option<PathBuf>,
    pub claude_md_appended: bool,
    pub claude_md_already_present: bool,
    pub agents_md_path: Option<PathBuf>,
    pub agents_md_appended: bool,
    pub agents_md_already_present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigGap {
    pub missing: Vec<String>,
    pub outcome: GapOutcome,
}

impl ConfigGap {
    fn without_the_engine(mut self) -> Option<Self> {
        self.missing.retain(|k| k != darkmux_types::default_engine::KEY);
        (!self.missing.is_empty()).then_some(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapOutcome {
    Added,
    Declined,
    NoTerminal,
    DryRun,
    ChangedMeanwhile,
}

const EXAMPLE_PROFILES_JSON: &str = include_str!("../profiles.example.json");

/// Test only: drift-guards the committed `config.example.json` against `with_defaults()`. Why: #661.
#[cfg(test)]
const EXAMPLE_CONFIG: &str = include_str!("../config.example.json");

pub fn init(opts: &InitOptions) -> Result<InitReport> {
    init_asking(opts, &mut TerminalConfirm)
}

fn init_asking(opts: &InitOptions, confirm: &mut dyn Confirm) -> Result<InitReport> {
    let mut report = InitReport::default();

    // Refuse a bad input before the first write. Why: #3143.
    preflight(opts)?;

    let registry_path = bootstrap_registry(opts.dry_run, &mut report)?;

    // Before any question, so a Ctrl-C there leaves them refreshed. Why: #3962.
    install_integrations(opts, &mut report)?;

    // An existing config changes only after a yes. Why: #661, #3962.
    let (config_path, config_created, config_gap) = bootstrap_config(opts.dry_run, confirm)?;
    report.config_already_present = !config_created;
    report.config_path = Some(config_path.clone());
    report.config_created = config_created;
    report.config_gap = config_gap;

    let owned = registry_path == user_profile_registry_path()?;

    // Recorded only while none was chosen, or with `--engine-url`. Why: #316.
    settle_engine(opts, &registry_path, owned, &config_path, &mut report, confirm)?;

    // Also on a re-run that still holds the placeholder; a registry without it is never touched. Why: #2038.
    settle_models(opts.dry_run, owned, &registry_path, &config_path, &mut report, confirm);

    detect_and_add(opts, &registry_path, &mut report, confirm);

    Ok(report)
}

/// The merges run as dry runs, so the check is the same code that refuses later.
fn preflight(opts: &InitOptions) -> Result<()> {
    preflight_engine_flags(opts)?;
    // A relative skills source would make the repository `init` runs in the source. Why: #3795.
    if let Some(problem) = darkmux_types::config_access::relative_skills_dir_problem() {
        return Err(anyhow!(problem));
    }
    if opts.with_hook {
        ensure_session_start_hook(&claude_settings_path()?, true, opts.force)?;
    }
    if let Some(target) = opts.with_claude_md.as_ref() {
        ensure_claude_md_section(target, true, opts.force)?;
    }
    if let Some(target) = opts.with_agents_md.as_ref() {
        ensure_agents_md_section(target, true, opts.force)?;
    }
    Ok(())
}

fn preflight_engine_flags(opts: &InitOptions) -> Result<()> {
    named_engine_url(opts)?;
    if let Some(word) = opts.add_engine.as_deref() {
        crate::init_detect::parse_engine(word)?;
    }
    Ok(())
}

/// Never overwrites, even with `--force`: the user's profile edits outrank a re-run. A registry the search
/// already finds is the one in use, so no example is written over it. Why: #3725.
fn bootstrap_registry(dry_run: bool, report: &mut InitReport) -> Result<PathBuf> {
    let registry_path = match darkmux_profiles::profiles::default_locations().into_iter().find(|p| p.exists()) {
        Some(in_use) => in_use,
        None => user_profile_registry_path()?,
    };
    report.profile_registry_path = Some(registry_path.clone());
    if registry_path.exists() {
        report.profile_registry_already_present = true;
    } else if !dry_run {
        if let Some(parent) = registry_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        write_registry(&registry_path, None, EXAMPLE_PROFILES_JSON).map_err(|e| anyhow!(e))?;
        report.profile_registry_created = true;
    } else {
        report.profile_registry_created = true;
    }
    Ok(registry_path)
}

fn install_skills_step(opts: &InitOptions, report: &mut InitReport) -> Result<()> {
    // Refreshes only an unmodified `darkmux-*` skill, and installs only `darkmux-*` names from a source
    // the operator placed or named, never the working directory. Why: #1927, #3795.
    let skills_report = skills::install_skills(&skills::InstallOptions {
        target: None,
        force: opts.force,
        dry_run: opts.dry_run,
        refresh_darkmux: true,
    })?;
    report.skills_targets = skills_report.targets;
    report.skills_installed = skills_report.installed;
    report.skills_overwritten = skills_report.overwritten;
    report.skills_skipped = skills_report.skipped;
    report.skills_protected = skills_report.protected;
    report.skills_force_overwrote_modified = skills_report.force_overwrote_modified;
    report.skills_ignored = skills_report.ignored;
    Ok(())
}

fn install_integrations(opts: &InitOptions, report: &mut InitReport) -> Result<()> {
    install_skills_step(opts, report)?;

    if opts.with_hook {
        let settings = claude_settings_path()?;
        let outcome = ensure_session_start_hook(&settings, opts.dry_run, opts.force)?;
        report.hook_added = Some(settings);
        report.hook_already_present = outcome == HookOutcome::AlreadyPresent;
        report.hook_repaired = outcome == HookOutcome::Repaired;
    }

    // `--force` refreshes a stale block in place; without it an existing block is a no-op. Why: #1449.
    if let Some(target) = opts.with_claude_md.as_ref() {
        let appended = ensure_claude_md_section(target, opts.dry_run, opts.force)?;
        report.claude_md_path = Some(target.clone());
        report.claude_md_appended = appended;
        report.claude_md_already_present = !appended;
    }

    if let Some(target) = opts.with_agents_md.as_ref() {
        let appended = ensure_agents_md_section(target, opts.dry_run, opts.force)?;
        report.agents_md_path = Some(target.clone());
        report.agents_md_appended = appended;
        report.agents_md_already_present = !appended;
    }
    Ok(())
}

fn named_engine_url(opts: &InitOptions) -> Result<Option<String>> {
    opts.engine_url.as_deref().map(init_engine::engine_url).transpose().map_err(|e| anyhow!("--engine-url: {e}"))
}

/// An engine already chosen is kept unless the operator passed `--engine-url`. Why: #316.
fn settle_engine(
    opts: &InitOptions,
    registry_path: &Path,
    owned: bool,
    config_path: &Path,
    report: &mut InitReport,
    confirm: &mut dyn Confirm,
) -> Result<()> {
    let explicit = named_engine_url(opts)?;
    let files = EngineFiles::read(registry_path, config_path, owned, explicit.is_some());
    let (engine, from) = init_engine::configured(config_path);
    if explicit.is_none() && !init_engine::may_detect(files.registry_text(), &engine, from) {
        report.engine = Some(Outcome::Kept { engine, from });
        return Ok(());
    }
    let (answering, probed, error) = init_engine::detect(&init_engine::LiveProbe, files.registry_text(), explicit.as_deref());
    let mut terminal = init_engine::TerminalAsk { writes: &|found| writes_if_picked(found, &files) };
    let ask: Option<&mut dyn init_engine::Ask> = if opts.dry_run { None } else { Some(&mut terminal) };
    let mut outcome = init_engine::decide(answering, probed, explicit.as_deref(), error, ask);
    let given = explicit.is_some() || outcome.was_picked();
    let mut consent = |outcome: &Outcome, planned: &str| match existing_file_changed(outcome, planned, &files, report) {
        Some(existing) if !given => ask_to_record(outcome, planned, &files, existing, opts.dry_run, confirm),
        _ => Ok(()),
    };
    let recorded = record_engine(&mut outcome, &files, opts.dry_run, &mut consent);
    report_engine(report, outcome, recorded);
    Ok(())
}

/// Each file has its own consent: one `init` creates in this run needs none. Why: #3962.
fn existing_file_changed(outcome: &Outcome, planned: &str, files: &EngineFiles, report: &InitReport) -> Option<&'static str> {
    if report.config_already_present {
        return Some("config.json");
    }
    let changed = report.profile_registry_already_present && !registry_writes(outcome, planned, files).is_empty();
    changed.then_some("profiles.json")
}

fn report_engine(report: &mut InitReport, outcome: Outcome, recorded: std::result::Result<Option<String>, NotRecorded>) {
    let offered = recorded.as_ref().is_err_and(|e| e.url_records_it);
    report.engine_offer = outcome.unrecorded_urls(offered);
    report.engine = Some(outcome);
    match recorded {
        Ok(None) => {}
        Ok(Some(id)) => {
            report.engine_set = Some(id);
            report.config_gap = report.config_gap.take().and_then(ConfigGap::without_the_engine);
        }
        Err(e) => report.engine_unrecorded = Some(e.why),
    }
}

#[derive(Debug)]
struct NotRecorded {
    why: String,
    url_records_it: bool,
}

impl From<String> for NotRecorded {
    fn from(why: String) -> Self {
        Self { why, url_records_it: false }
    }
}

/// Both files as they were before any engine question. Why: #3962.
struct EngineFiles<'a> {
    registry: &'a Path,
    config: &'a Path,
    registry_read: Option<String>,
    config_read: Option<Vec<u8>>,
    /// False for a registry `init` did not create. Why: #3725.
    owned: bool,
    /// `--engine-url` named the endpoint.
    named: bool,
}

impl<'a> EngineFiles<'a> {
    fn read(registry: &'a Path, config: &'a Path, owned: bool, named: bool) -> Self {
        let (registry_read, config_read) = (fs::read_to_string(registry).ok(), fs::read(config).ok());
        Self { registry, config, registry_read, config_read, owned, named }
    }

    fn may_add_an_endpoint(&self) -> bool {
        self.owned || self.named
    }

    fn registry_text(&self) -> &str {
        self.registry_read.as_deref().unwrap_or(EXAMPLE_PROFILES_JSON)
    }

    fn refuse_a_change(&self) -> std::result::Result<(), NotRecorded> {
        let config_changed = fs::read(self.config).ok() != self.config_read;
        if !config_changed && fs::read_to_string(self.registry).ok() == self.registry_read {
            return Ok(());
        }
        let changed = if config_changed { "config.json" } else { "profiles.json" };
        let why = format!("{changed} changed while `init` ran, so nothing was written. Run `darkmux init` again.");
        // A changed config.json may name the operator's own engine. Why: #3962.
        Err(NotRecorded { why, url_records_it: !config_changed })
    }
}

/// `None` when a pick would be refused, so the menu promises no write. Why: #3962.
fn writes_if_picked(found: &init_engine::Found, files: &EngineFiles) -> Option<String> {
    let mut picked = Outcome::picked(found.clone());
    let planned = init_engine::plan_record(&mut picked, files.registry_text()).ok()?;
    if planned.is_some() && !files.may_add_an_endpoint() {
        return None;
    }
    let planned = planned.as_deref().unwrap_or(files.registry_text());
    let Outcome::Chosen { endpoint: Some(id), .. } = &picked else { return None };
    if init_engine::record_blocker(planned, id, files.registry).is_some() {
        return None;
    }
    engine_writes(&picked, planned, files)
}

fn engine_writes(outcome: &Outcome, planned: &str, files: &EngineFiles) -> Option<String> {
    let Outcome::Chosen { endpoint: Some(id), .. } = outcome else { return None };
    let in_registry = registry_writes(outcome, planned, files);
    let config = format!("set `default_engine` to `{id}` in {}", files.config.display());
    Some(match in_registry.is_empty() {
        true => config,
        false => format!("{config}, and in profiles.json {}", listed(&in_registry)),
    })
}

/// Planned by the same fills that then run, so the question cannot name less. Why: #3962.
fn registry_writes(outcome: &Outcome, planned: &str, files: &EngineFiles) -> Vec<String> {
    let Outcome::Chosen { endpoint: Some(id), added, .. } = outcome else { return Vec::new() };
    let Some((_, models)) = outcome.server() else { return Vec::new() };
    let mut plan = InitReport::default();
    if files.owned {
        let mut draft = RegistryEdit::draft_of(files.registry, planned);
        fill_models_on_server(&mut draft, id, &Ok(models.to_vec()), &mut plan);
    }
    [
        added.then(|| "add that endpoint".to_string()),
        plan.worker_model_filled.map(|m| worker_change(&m, &plan.worker_profiles_filled)),
        plan.utility_model_filled.map(|m| format!("set the utility model to `{m}`")),
        plan.utility_model_unregistered_reason
            .map(|_| "remove the utility model binding (it does not list that model; compaction is then off)".to_string()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn worker_change(id: &str, profiles: &[String]) -> String {
    format!("name `{id}` as the worker model in place of `{PLACEHOLDER_MODEL_ID}` in {}", named_profiles(profiles))
}

pub fn named_profiles(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    format!("{} {}", if names.len() == 1 { "profile" } else { "profiles" }, listed(&quoted))
}

fn listed(items: &[String]) -> String {
    match items.split_last() {
        None => String::new(),
        Some((only, [])) => only.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

fn engine_question(url: &str, writes: &str) -> String {
    darkmux_types::user_files::escape_text_strict(&format!("an engine answers at {url}. Should init {writes}?"))
}

fn ask_to_record(
    outcome: &Outcome,
    planned: &str,
    files: &EngineFiles,
    existing: &str,
    dry_run: bool,
    confirm: &mut dyn Confirm,
) -> std::result::Result<(), NotRecorded> {
    let (Some(url), Some(writes)) = (outcome.shown_url(), engine_writes(outcome, planned, files)) else {
        return Ok(());
    };
    let question = engine_question(&url, &writes);
    let refused = |why| Err(NotRecorded { why, url_records_it: true });
    if dry_run {
        return refused(format!("a run on a terminal would ask first: {question}"));
    }
    let why = match confirm.confirm(&format!("darkmux init: {question}")) {
        Some(true) => return Ok(()),
        Some(false) => "not confirmed".to_string(),
        None => format!("it changes an existing {existing}, and there is no terminal to ask on"),
    };
    refused(format!("{why}. `darkmux init --engine-url {url}` records it without asking."))
}

/// Everything that could refuse is checked first, and a failed config write puts the registry back,
/// so a refusal never leaves half a record.
fn record_engine(
    outcome: &mut Outcome,
    files: &EngineFiles,
    dry_run: bool,
    consent: &mut dyn FnMut(&Outcome, &str) -> std::result::Result<(), NotRecorded>,
) -> std::result::Result<Option<String>, NotRecorded> {
    let new_text = init_engine::plan_record(outcome, files.registry_text())?;
    if new_text.is_some() && !files.may_add_an_endpoint() {
        return Err(NotRecorded { why: endpoint_left_out(outcome, files.registry), url_records_it: true });
    }
    let planned = new_text.as_deref().unwrap_or(files.registry_text());
    let Outcome::Chosen { endpoint: Some(id), .. } = &*outcome else {
        return Ok(None);
    };
    if let Some(blocker) = init_engine::record_blocker(planned, id, files.registry) {
        return Err(blocker.into());
    }
    consent(outcome, planned)?;
    if dry_run {
        return Ok(None);
    }
    files.refuse_a_change()?;
    write_record(files, id, new_text.as_deref())?;
    Ok(Some(id.clone()))
}

fn write_record(files: &EngineFiles, id: &str, new_text: Option<&str>) -> std::result::Result<(), String> {
    let previous = files.registry_read.as_deref();
    if let Some(t) = new_text {
        write_registry(files.registry, previous, t)?;
    }
    crate::config_cmd::set_at(files.config, darkmux_types::default_engine::KEY, id).map(|_| ()).map_err(|e| {
        let undone = new_text.map(|written| format!(" ({})", put_back(files.registry, previous, written)));
        format!("{e:#}{}", undone.unwrap_or_default())
    })
}

/// LM Studio's reason would send a machine without it to install it. Why: #3962.
fn prefer_the_engine_found(report: &mut InitReport) {
    if !report.engine_offer.is_empty() && report.worker_model_unfilled_reason.is_some() {
        report.worker_model_unfilled_reason =
            Some("an engine answers but is not recorded, so no model was chosen from it.".to_string());
    }
}

pub fn first_fix(report: &InitReport) -> Option<String> {
    if !report.engine_offer.is_empty() {
        let commands: Vec<String> =
            report.engine_offer.iter().map(|url| format!("`darkmux init --engine-url {url}`")).collect();
        return Some(format!("Record this machine's engine: {}", commands.join(" or ")));
    }
    report.worker_model_unfilled_reason.as_ref()?;
    let path = report.profile_registry_path.as_deref().map(|p| p.display().to_string());
    Some(format!(
        "Edit {} to point at a downloaded model (`lms ls` lists them)",
        path.unwrap_or_else(|| "the profile registry".to_string())
    ))
}

/// Why: #3725.
fn endpoint_left_out(outcome: &Outcome, registry_path: &Path) -> String {
    let url = match outcome {
        Outcome::Chosen { found: init_engine::Found::Server { url, .. }, .. } => url.as_str(),
        _ => "<url>",
    };
    format!(
        "it needs an endpoint for {url} in {}, which init did not create and leaves as it is. \
         `darkmux init --engine-url {url}` adds it.",
        registry_path.display()
    )
}

/// Plans against the registry dispatch reads (`DARKMUX_PROFILES`, else `init`'s own). Why: #3569.
fn detect_and_add(opts: &InitOptions, registry_path: &Path, report: &mut InitReport, confirm: &mut dyn Confirm) {
    let target = darkmux_profiles::profiles::registry_path(None).unwrap_or_else(|| registry_path.to_path_buf());
    let text = fs::read_to_string(&target).ok().or_else(|| opts.dry_run.then(|| EXAMPLE_PROFILES_JSON.to_string()));
    let registry = text.as_deref().and_then(|t| darkmux_profiles::profiles::parse_registry_lenient(t).ok());
    let found = engine::detect::Detected::of(engine::detect::detect_servers(registry.as_ref()));
    if let Some(word) = opts.add_engine.as_deref() {
        let outcome = match (crate::init_detect::parse_engine(word), text) {
            (Err(e), _) => crate::init_detect::AddOutcome::Refused(format!("{e:#}")),
            (Ok(_), None) => crate::init_detect::AddOutcome::Refused(format!(
                "there is no profile registry at {} to add it to; run `darkmux init` first",
                target.display()
            )),
            (Ok(kind), Some(text)) => {
                let req = engine::add::AddRequest { engine: kind, model: opts.engine_model.clone(), n_ctx: opts.n_ctx };
                crate::init_detect::add_engine(&req, &found, &target, &text, opts.dry_run, confirm)
            }
        };
        report.engine_add = Some((outcome, target));
    }
    report.detected = Some(found);
}

/// Through the shared `profiles.json` write path: its lock, a compare with `expected`, an atomic replace.
/// Why: #3569.
fn write_registry(path: &Path, expected: Option<&str>, text: &str) -> std::result::Result<(), String> {
    darkmux_profiles::registry_write::replace(path, expected, text).map_err(|e| format!("writing {}: {e}", path.display()))
}

/// The registry `init` fills: the file itself, or a draft of a file `init` does not own. Why: #3725.
struct RegistryEdit<'a> {
    path: &'a Path,
    draft: Option<String>,
}

impl<'a> RegistryEdit<'a> {
    fn in_place(path: &'a Path) -> Self {
        Self { path, draft: None }
    }

    fn draft_of(path: &'a Path, text: &str) -> Self {
        Self { path, draft: Some(text.to_string()) }
    }

    fn read(&self) -> std::result::Result<String, String> {
        match &self.draft {
            Some(text) => Ok(text.clone()),
            None => fs::read_to_string(self.path).map_err(|e| format!("reading {}: {e}", self.path.display())),
        }
    }

    /// Every fill is written here, and only when it changed what `fill` names and nothing else. Why: #3962.
    fn write(&mut self, expected: &str, text: &str, fill: Fill<'_>) -> std::result::Result<(), String> {
        fill.check(expected, text)?;
        match &mut self.draft {
            Some(draft) => *draft = text.to_string(),
            None => write_registry(self.path, Some(expected), text)?,
        }
        Ok(())
    }
}

/// What the models step would write, planned on a draft. Why: #3725, #3962.
struct FillPlan {
    before: String,
    after: String,
    changes: Vec<String>,
    outcome: InitReport,
}

impl FillPlan {
    fn of(registry_path: &Path, engine: &ModelsEngine) -> std::result::Result<Self, String> {
        let before = RegistryEdit::in_place(registry_path).read()?;
        let mut edit = RegistryEdit::draft_of(registry_path, &before);
        let mut outcome = InitReport::default();
        fill_models(&mut edit, engine, &mut outcome);
        let after = edit.draft.unwrap_or_default();
        let changes = registry_changes(&before, outcome.worker_model_filled.as_deref(), &after);
        Ok(Self { before, after, changes, outcome })
    }

    fn report_unfilled(&self, report: &mut InitReport) {
        report.models_engine = self.outcome.models_engine.clone();
        report.worker_model_unfilled_reason = self.outcome.worker_model_unfilled_reason.clone();
        report.utility_model_unfilled_reason = self.outcome.utility_model_unfilled_reason.clone();
    }

    fn write(self, registry_path: &Path, report: &mut InitReport) {
        self.report_unfilled(report);
        let utility = utility_filled(&self.outcome);
        let fill = Fill { worker: self.outcome.worker_model_filled.as_deref(), utility: Some(&utility) };
        if let Err(reason) = RegistryEdit::in_place(registry_path).write(&self.before, &self.after, fill) {
            match self.outcome.worker_model_filled {
                Some(_) => report.worker_model_unfilled_reason = Some(reason),
                None => report.utility_model_unfilled_reason = Some(reason),
            }
            return;
        }
        report.worker_model_filled = self.outcome.worker_model_filled;
        report.worker_profiles_filled = self.outcome.worker_profiles_filled;
        report.utility_model_filled = self.outcome.utility_model_filled;
        report.utility_model_n_ctx = self.outcome.utility_model_n_ctx;
        report.utility_model_unregistered_reason = self.outcome.utility_model_unregistered_reason;
    }
}

/// The utility change `report` tells the operator about.
fn utility_filled(report: &InitReport) -> UtilityPlan {
    match (&report.utility_model_unregistered_reason, &report.utility_model_filled, report.utility_model_n_ctx) {
        (Some(reason), _, _) => UtilityPlan::Unbind(reason.clone()),
        (None, None, None) => UtilityPlan::Keep,
        (None, id, n_ctx) => UtilityPlan::Bind { id: id.clone(), n_ctx },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryLeft {
    pub why: LeftWhy,
    pub changes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftWhy {
    NotCreatedByInit,
    Declined,
    NoTerminal,
    WouldAsk,
    /// `--engine-url` is the yes.
    WouldFill,
}

/// A registry `init` made in this run, or whose fills the engine question already named, is filled. Why: #3962.
fn settle_models(
    dry_run: bool,
    owned: bool,
    registry_path: &Path,
    config_path: &Path,
    report: &mut InitReport,
    confirm: &mut dyn Confirm,
) {
    if dry_run {
        report.registry_left = left_by_a_dry_run(owned, registry_path, report);
        return;
    }
    let engine = models_engine(report, registry_path, config_path);
    if owned && (report.profile_registry_created || report.engine_set.is_some()) {
        fill_models(&mut RegistryEdit::in_place(registry_path), &engine, report);
    } else {
        match FillPlan::of(registry_path, &engine) {
            Ok(plan) => settle_plan(plan, owned, registry_path, report, confirm),
            Err(reason) => report_unread(reason, &engine, report),
        }
    }
    prefer_the_engine_found(report);
}

fn report_unread(reason: String, engine: &ModelsEngine, report: &mut InitReport) {
    if !matches!(engine, ModelsEngine::Server { .. }) {
        report.utility_model_unfilled_reason = Some(reason.clone());
    }
    report.worker_model_unfilled_reason = Some(reason);
}

fn settle_plan(plan: FillPlan, owned: bool, registry_path: &Path, report: &mut InitReport, confirm: &mut dyn Confirm) {
    if owned && plan.changes.is_empty() {
        plan.report_unfilled(report);
        return;
    }
    let why = match owned.then(|| confirm.confirm(&fill_question(registry_path, &plan.changes))) {
        None => LeftWhy::NotCreatedByInit,
        Some(Some(true)) => return plan.write(registry_path, report),
        Some(Some(false)) => LeftWhy::Declined,
        Some(None) => LeftWhy::NoTerminal,
    };
    plan.report_unfilled(report);
    if let Some(id) = &plan.outcome.worker_model_filled {
        report.worker_model_unfilled_reason = Some(format!("`{id}` fits, but the registry was left as it is."));
    }
    report.registry_left = Some(RegistryLeft { why, changes: plan.changes });
}

fn fill_question(registry_path: &Path, changes: &[String]) -> String {
    let asked = format!("{} already exists. Should init {}?", registry_path.display(), listed(changes));
    format!("darkmux init: {}", darkmux_types::user_files::escape_text_strict(&asked))
}

/// Names the models only of a server a run would record, already asked for its list: no catalog is read here.
/// Why: #316, #3962.
fn left_by_a_dry_run(owned: bool, registry_path: &Path, report: &InitReport) -> Option<RegistryLeft> {
    let text = fs::read_to_string(registry_path).ok()?;
    if let Some(server) = recorded_server(report).filter(|_| owned) {
        let changes = FillPlan::of(registry_path, &server).ok()?.changes;
        return (!changes.is_empty()).then_some(RegistryLeft { why: LeftWhy::WouldFill, changes });
    }
    let why = match owned {
        false => LeftWhy::NotCreatedByInit,
        true if has_placeholder_slot(&text) || has_utility_slot(&text) => LeftWhy::WouldAsk,
        true => return None,
    };
    Some(RegistryLeft { why, changes: Vec::new() })
}

pub fn registry_lines(path: &Path, report: &InitReport) -> Vec<String> {
    let path = path.display();
    if let Some(left) = &report.registry_left {
        let changes = left.changes.iter().map(|c| match left.why {
            LeftWhy::WouldFill => format!("  it would {c}"),
            _ => format!("  init would {c}; edit the file to do it"),
        });
        return std::iter::once(left_line(path, left.why, endpoint_added(report))).chain(changes).collect();
    }
    if report.profile_registry_already_present {
        vec![format!("profile registry: already present at {path}")]
    } else if report.profile_registry_created {
        vec![format!("profile registry: created at {path}")]
    } else {
        Vec::new()
    }
}

fn endpoint_added(report: &InitReport) -> bool {
    matches!(report.engine, Some(Outcome::Chosen { added: true, .. })) && report.engine_unrecorded.is_none()
}

fn left_line(path: std::path::Display, why: LeftWhy, endpoint_added: bool) -> String {
    match why {
        LeftWhy::NotCreatedByInit if endpoint_added => format!(
            "profile registry: in use at {path}, which init did not create; only the `--engine-url` endpoint is added to it"
        ),
        LeftWhy::NotCreatedByInit => {
            format!("profile registry: in use at {path}, which init did not create; left as it is")
        }
        LeftWhy::Declined => format!("profile registry: left as it is at {path}: not confirmed"),
        LeftWhy::NoTerminal => {
            format!("profile registry: left as it is at {path}: it already existed, and there is no terminal to ask on")
        }
        LeftWhy::WouldAsk => {
            format!("profile registry: already present at {path}; a run on a terminal would ask before any change to its models")
        }
        LeftWhy::WouldFill => {
            format!("profile registry: already present at {path}; `--engine-url` is the yes, so a run would change its models without asking")
        }
    }
}

fn registry_changes(before: &str, worker: Option<&str>, after: &str) -> Vec<String> {
    let worker = worker.map(|id| worker_change(id, &placeholder_profiles(before)));
    worker.into_iter().chain(utility_changes(before, after)).collect()
}

fn utility_changes(before: &str, after: &str) -> Vec<String> {
    let id = |t: &str| utility_value_span(t).map(|(a, b)| t[a..b].to_string());
    let window = |t: &str| utility_n_ctx_span(t).map(|(a, b)| t[a..b].to_string());
    let Some(old) = id(before) else { return Vec::new() };
    let Some(new) = id(after) else {
        return vec![format!("remove the utility model binding (`{old}`): this machine cannot serve it")];
    };
    let rebound = (new != old).then(|| format!("bind the utility model `{new}` in place of `{old}`"));
    let resized = window(after)
        .filter(|n| Some(n) != window(before).as_ref())
        .map(|n| format!("size the utility model's window to {n} tokens"));
    rebound.into_iter().chain(resized).collect()
}

/// Put the registry back as it was before `record_engine` wrote `written`
/// (removed, when there was none), and say whether that worked.
fn put_back(registry_path: &Path, previous: Option<&str>, written: &str) -> &'static str {
    let restored = match previous {
        Some(p) => write_registry(registry_path, Some(written), p).is_ok(),
        None => darkmux_profiles::registry_write::remove(registry_path, written).is_ok(),
    };
    if restored { "profiles.json was put back" } else { "profiles.json could NOT be put back" }
}

#[derive(Debug)]
enum ModelsEngine {
    Lmstudio,
    Server { name: String, models: std::result::Result<Vec<String>, String> },
}

/// The server this run recorded, or on a dry run the one a run would record.
fn recorded_server(report: &InitReport) -> Option<ModelsEngine> {
    let (name, models) = report.engine.as_ref().filter(|_| report.engine_unrecorded.is_none())?.server()?;
    Some(ModelsEngine::Server { name, models: Ok(models.to_vec()) })
}

fn models_engine(report: &InitReport, registry_path: &Path, config_path: &Path) -> ModelsEngine {
    if let Some(server) = recorded_server(report) {
        return server;
    }
    // An engine found but not recorded is not the one dispatch will use.
    if report.engine_unrecorded.is_none() && matches!(report.engine, Some(Outcome::Chosen { .. })) {
        return ModelsEngine::Lmstudio;
    }
    let (name, _) = init_engine::configured(config_path);
    if name.trim().eq_ignore_ascii_case(darkmux_types::default_engine::LMSTUDIO) {
        return ModelsEngine::Lmstudio;
    }
    let text = fs::read_to_string(registry_path).unwrap_or_default();
    let models = match init_engine::endpoint_url(&text, &name) {
        Some(url) => init_engine::Probe::served(&init_engine::LiveProbe, &url).map_err(|e| {
            format!("the default engine `{name}` did not answer `GET /models` at {} ({e:#}). Start it, then re-run `darkmux init`.", redact_url(&url))
        }),
        None => Err(format!("the default engine `{name}` is not an endpoint in {}.", registry_path.display())),
    };
    ModelsEngine::Server { name, models }
}

fn fill_models(registry: &mut RegistryEdit<'_>, engine: &ModelsEngine, report: &mut InitReport) {
    if let ModelsEngine::Server { name, models } = engine {
        report.models_engine = Some(name.clone());
        fill_models_on_server(registry, name, models, report);
        return;
    }
    match fill_worker_model(registry) {
        Ok(Some((id, profiles))) => {
            report.worker_model_filled = Some(id);
            report.worker_profiles_filled = profiles;
        }
        Ok(None) => {}
        Err(reason) => report.worker_model_unfilled_reason = Some(reason),
    }
    // The utility binding ships a literal id and a window; a machine that cannot hold one registers none.
    // Why: #2053, #3020.
    match fill_utility_model(registry) {
        Ok(Some(UtilityPlan::Bind { id, n_ctx })) => {
            report.utility_model_filled = id;
            report.utility_model_n_ctx = n_ctx;
        }
        Ok(Some(UtilityPlan::Unbind(reason))) => report.utility_model_unregistered_reason = Some(reason),
        Ok(Some(UtilityPlan::Missing(reason))) => report.utility_model_unfilled_reason = Some(reason),
        Ok(Some(UtilityPlan::Keep)) | Ok(None) => {}
        Err(reason) => report.utility_model_unfilled_reason = Some(reason),
    }
}

/// `dispatch_internal::is_placeholder_model_id` catches any `<...>` id; this is the one `init` fills.
pub const PLACEHOLDER_MODEL_ID: &str = "<your-worker-model-id>";

/// A profile model whose `id` is it: the example's `_comment` mentions it too, so no substring test. Why: #316.
pub fn has_placeholder_slot(registry_json: &str) -> bool {
    darkmux_profiles::profiles::parse_registry_lenient(registry_json)
        .is_ok_and(|r| r.profiles.values().flat_map(|p| p.models.iter()).any(|m| m.id == PLACEHOLDER_MODEL_ID))
}

/// The OS, the KV cache and a utility model all need room beside the worker.
pub fn worker_model_budget_bytes(total_ram_gb: u32) -> u64 {
    u64::from(total_ram_gb) * 1_000_000_000 * 6 / 10
}

/// A loaded model wins (the operator chose it), else the largest downloaded LLM under the budget. The utility
/// model is darkmux's own load, so no choice. Why: #2038, #4010.
pub fn choose_worker_model(
    loaded: &[String],
    available: &[engine::ModelMeta],
    total_ram_gb: u32,
    utility: Option<&str>,
) -> Option<String> {
    let llms: Vec<&engine::ModelMeta> = available.iter().filter(|m| m.model_type == "llm").collect();
    for id in loaded {
        let key = darkmux_gestalt::bare_model_key(id);
        if let Some(m) = llms.iter().find(|m| m.model_key == key && utility.map(last_segment) != Some(last_segment(key))) {
            return Some(m.model_key.clone());
        }
    }
    let budget = worker_model_budget_bytes(total_ram_gb);
    llms.iter()
        .filter(|m| m.size_bytes <= budget)
        .max_by_key(|m| m.size_bytes)
        .map(|m| m.model_key.clone())
}

fn last_segment(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

/// The model chosen, and the profiles it was put in.
fn fill_worker_model(registry: &mut RegistryEdit<'_>) -> std::result::Result<Option<(String, Vec<String>)>, String> {
    let text = registry.read()?;
    if !has_placeholder_slot(&text) {
        return Ok(None);
    }
    let available = match engine::lmstudio().catalog() {
        Ok(v) => v,
        Err(e) => return Err(catalog_failure_reason(&format!("{e:#}"))),
    };
    let loaded: Vec<String> = engine::lmstudio().loaded()
        .map(|v| v.into_iter().map(|m| m.model).collect())
        .unwrap_or_default();
    let ram_gb = darkmux_hardware::detect().total_ram_gb;
    let utility = shipped_utility_binding(&text).map(|(id, _)| id);
    let Some(id) = choose_worker_model(&loaded, &available, ram_gb, utility.as_deref()) else {
        return Err(no_worker_model_reason(ram_gb));
    };
    let filled = fill_placeholder_models(&text, &id).expect("placeholder was present");
    registry.write(&text, &filled, Fill { worker: Some(&id), utility: None })?;
    Ok(Some((id, placeholder_profiles(&text))))
}

/// A missing-`lms` spawn error already names the fix, so the install line is said once, never twice.
fn catalog_failure_reason(error: &str) -> String {
    let fix = if error.contains("lms bootstrap") {
        ""
    } else {
        " Install LM Studio and enable its command-line tool (`~/.lmstudio/bin/lms bootstrap`), or point darkmux \
         at it: `darkmux config set lms_bin <path>`."
    };
    format!("could not ask LM Studio what is downloaded ({error}).{fix} Then download a model and re-run `darkmux init`.")
}

/// A server reports no sizes and loads whatever a request names, so with several models `init` cannot pick.
/// Why: #316.
pub fn choose_server_worker(name: &str, models: &[String]) -> std::result::Result<String, String> {
    match models {
        [only] => Ok(only.clone()),
        [] => Err(format!("`{name}` lists no models. Start it with the model you want, then re-run `darkmux init`.")),
        _ => Err(format!(
            "`{name}` lists {} models and loads whichever one a request names; it reports neither their sizes nor \
             what it holds, so init cannot pick one or a context to load it at. Put the one you want in place of \
             `{PLACEHOLDER_MODEL_ID}` in profiles.json: {}.",
            models.len(),
            init_engine::name_models(models)
        )),
    }
}

/// Sizes are unknown there, so there is no smallest-real-model fallback.
pub fn choose_server_utility(current: &str, models: &[String]) -> Option<String> {
    let metas: Vec<engine::ModelMeta> = models
        .iter()
        .map(|id| engine::ModelMeta {
            model_key: id.clone(),
            display_name: id.clone(),
            publisher: String::new(),
            size_bytes: 0,
            params_string: None,
            architecture: None,
            max_context_length: None,
            trained_for_tool_use: false,
            model_type: "llm".to_string(),
            load_names: Vec::new(),
        })
        .collect();
    choose_utility_model(current, &metas)
}

fn fill_models_on_server(
    registry: &mut RegistryEdit<'_>,
    name: &str,
    models: &std::result::Result<Vec<String>, String>,
    report: &mut InitReport,
) {
    let Ok(text) = registry.read() else {
        return;
    };
    let models = match models {
        Ok(m) => m,
        Err(reason) => {
            if has_placeholder_slot(&text) {
                report.worker_model_unfilled_reason = Some(reason.clone());
            }
            return;
        }
    };
    let read = text.clone();
    let text = fill_server_worker(text, name, models, report);
    let text = fill_server_utility(text, name, models, report);
    if text == read {
        return;
    }
    let utility = utility_filled(report);
    let fill = Fill { worker: report.worker_model_filled.as_deref(), utility: Some(&utility) };
    if let Err(e) = registry.write(&read, &text, fill) {
        report.worker_model_unfilled_reason = Some(e);
        report.worker_model_filled = None;
        report.worker_profiles_filled = Vec::new();
        report.utility_model_filled = None;
        report.utility_model_unregistered_reason = None;
    }
}

fn fill_server_worker(text: String, name: &str, models: &[String], report: &mut InitReport) -> String {
    if !has_placeholder_slot(&text) {
        return text;
    }
    match choose_server_worker(name, models) {
        Ok(id) => {
            let filled = fill_placeholder_models(&text, &id).expect("placeholder was present");
            report.worker_model_filled = Some(id);
            report.worker_profiles_filled = placeholder_profiles(&text);
            filled
        }
        Err(reason) => {
            report.worker_model_unfilled_reason = Some(reason);
            text
        }
    }
}

/// A hand-set binding, or one naming its own endpoint, is left alone.
fn fill_server_utility(text: String, name: &str, models: &[String], report: &mut InitReport) -> String {
    let Some((current, _)) = shipped_utility_binding(&text) else {
        return text;
    };
    if utility_on_unmanaged_endpoint(&text) {
        return text;
    }
    match choose_server_utility(&current, models) {
        Some(id) if id != current => rebind_server_utility(text, id, report),
        Some(_) => text,
        // Unbound, not kept: mlx_lm.server downloads a model it does not list on first use. Why: #316.
        None => unbind_server_utility(text, name, &current, report),
    }
}

fn rebind_server_utility(text: String, id: String, report: &mut InitReport) -> String {
    match set_utility_binding(&text, &id, None) {
        Some(t) => {
            report.utility_model_filled = Some(id);
            t
        }
        None => text,
    }
}

fn unbind_server_utility(text: String, name: &str, current: &str, report: &mut InitReport) -> String {
    match remove_utility_binding(&text) {
        Some(t) => {
            report.utility_model_unregistered_reason = Some(format!(
                "`{name}` does not list the registry's utility model `{current}`, so no utility model is \
                 bound (compaction is off). Set `internal.utility` in profiles.json to a small instruct \
                 model it serves."
            ));
            t
        }
        None => text,
    }
}

/// `ram_gb` is 0 when RAM could not be read; the reason says so rather than naming a 0 GB budget.
fn no_worker_model_reason(ram_gb: u32) -> String {
    if ram_gb == 0 {
        return "could not detect this machine's RAM, so no downloaded LLM could be sized against it. \
                Load the model you want in LM Studio (a loaded model is chosen whatever its size), then \
                re-run `darkmux init`."
            .to_string();
    }
    format!(
        "LM Studio has no downloaded LLM that fits in {ram_gb} GB. Download one in LM Studio, then \
         re-run `darkmux init`."
    )
}

/// Keeps a 0.5B experiment from becoming the compactor.
const UTILITY_MODEL_MIN_BYTES: u64 = 1_000_000_000;

/// The bare key wins when `current` differs only by a publisher prefix, the shape the example shipped.
/// Why: #2053.
pub fn choose_utility_model(current: &str, available: &[engine::ModelMeta]) -> Option<String> {
    let llms: Vec<&engine::ModelMeta> = available.iter().filter(|m| m.model_type == "llm").collect();
    if llms.iter().any(|m| m.model_key == current) {
        return Some(current.to_string());
    }
    let bare = current.rsplit('/').next().unwrap_or(current);
    if let Some(m) = llms.iter().find(|m| m.model_key == bare || m.model_key.rsplit('/').next() == Some(bare)) {
        return Some(m.model_key.clone());
    }
    llms.iter()
        .filter(|m| m.size_bytes >= UTILITY_MODEL_MIN_BYTES)
        .min_by_key(|m| m.size_bytes)
        .map(|m| m.model_key.clone())
}

#[derive(Debug, PartialEq, Eq)]
pub enum UtilityPlan {
    Keep,
    /// `id` and `n_ctx` are each `Some` only when that part changes.
    Bind { id: Option<String>, n_ctx: Option<u32> },
    Missing(String),
    Unbind(String),
}

/// Headroom after both models' weights, split evenly between their KV caches (both resident while a
/// dispatch compacts), at the ledger's KV rate, capped at `cap`. Why: #3020.
pub fn utility_window(headroom_bytes: u64, worker_bytes: u64, utility_bytes: u64, cap: u32) -> u32 {
    let kv_each = headroom_bytes.saturating_sub(worker_bytes).saturating_sub(utility_bytes) / 2;
    let rate = darkmux_profiles::model_ledger::fallback_kv_rate_for_size(utility_bytes).max(1);
    u32::try_from(kv_each / rate).unwrap_or(u32::MAX).min(cap)
}

/// `window` is `None` when the operator set it: never resized or removed. `floor` is the smallest worker
/// window, since the compactor takes in what a worker's context holds. Why: #3020.
pub fn plan_utility_binding(
    current: &str,
    window: Option<u32>,
    available: &[engine::ModelMeta],
    headroom: Option<u64>,
    worker_bytes: u64,
    floor: u32,
) -> UtilityPlan {
    let Some(id) = choose_utility_model(current, available) else {
        // A hand-set window makes the binding the operator's: keep it.
        if window.is_none() {
            return UtilityPlan::Missing(format!(
                "the registry's utility model `{current}` is not downloaded and no LLM of at least 1 GB is. \
                 Its binding has a hand-set window, so it is kept as written; download `{current}` in LM \
                 Studio, or edit `internal.utility` in profiles.json."
            ));
        }
        return UtilityPlan::Unbind(format!(
            "the registry's utility model `{current}` is not downloaded and no LLM of at least 1 GB is, so \
             no utility model is registered: compaction and radio routing are off. Download a small instruct model (a 4B \
             is ideal) in LM Studio, then add `\"utility\": {{ \"id\": \"<model>\", \"n_ctx\": <window> }}` \
             under `internal` in profiles.json."
        ));
    };
    let mut n_ctx = None;
    if let (Some(shipped), Some(headroom)) = (window, headroom) {
        let meta = available.iter().find(|m| m.model_type == "llm" && m.model_key == id).expect("chosen from available");
        let cap = meta.max_context_length.map_or(shipped, |max| max.min(shipped));
        let fits = utility_window(headroom, worker_bytes, meta.size_bytes, cap);
        if fits < floor.max(1) {
            let gb = headroom / (1024 * 1024 * 1024);
            return UtilityPlan::Unbind(format!(
                "this machine has {gb} GB available for AI (doctor's `RAM headroom`), room for a {fits}-token \
                 window for `{id}` (shipped as `{current}`) beside the worker, below the {floor} tokens worth \
                 registering. No utility model is registered, so compaction and radio routing are off here. This machine is best \
                 used as a fleet client: route work to a peer with `profile@machine`."
            ));
        }
        if fits != shipped {
            n_ctx = Some(fits);
        }
    }
    let id = (id != current).then_some(id);
    if id.is_none() && n_ctx.is_none() {
        return UtilityPlan::Keep;
    }
    UtilityPlan::Bind { id, n_ctx }
}

fn ai_headroom_bytes() -> Option<u64> {
    #[cfg(test)]
    if let Some(v) = *AI_HEADROOM_OVERRIDE.lock().unwrap() {
        return v;
    }
    if let Some(v) = std::env::var(TEST_HEADROOM_HOOK).ok().and_then(|v| v.trim().parse().ok()) {
        return Some(v);
    }
    darkmux_doctor::ai_headroom_bytes()
}

/// A test hook, not an operator knob: a `vm_stat` stub pinned macOS only, and Linux CI read its own memory.
pub const TEST_HEADROOM_HOOK: &str = "DARKMUX_TEST_AI_HEADROOM_BYTES";

#[cfg(test)]
static AI_HEADROOM_OVERRIDE: std::sync::Mutex<Option<Option<u64>>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn set_ai_headroom_override(v: Option<Option<u64>>) {
    *AI_HEADROOM_OVERRIDE.lock().unwrap() = v;
}

fn worker_facts(registry_json: &str, available: &[engine::ModelMeta]) -> (u64, u32) {
    let Ok(reg) = serde_json::from_str::<darkmux_types::ProfileRegistry>(registry_json) else {
        return (0, 1);
    };
    let workers: Vec<&darkmux_types::ProfileModel> =
        reg.profiles.values().flat_map(|p| p.models.iter()).filter(|m| m.is_managed()).collect();
    let floor = workers.iter().filter_map(|m| m.n_ctx).min().unwrap_or(1);
    let bytes = workers
        .iter()
        .filter_map(|w| {
            let key = darkmux_gestalt::bare_model_key(&w.id);
            available.iter().find(|m| m.model_type == "llm" && darkmux_gestalt::bare_model_key(&m.model_key) == key)
        })
        .map(|m| m.size_bytes)
        .max()
        .unwrap_or(0);
    (bytes, floor)
}

fn shipped_utility_binding(text: &str) -> Option<(String, Option<u32>)> {
    let (vs, ve) = utility_value_span(text)?;
    let current = &text[vs..ve];
    // Only the shipped id is init's to change; a hand-set one is kept, downloaded or not.
    let shipped = utility_value_span(EXAMPLE_PROFILES_JSON).map(|(a, b)| &EXAMPLE_PROFILES_JSON[a..b]);
    if shipped != Some(current) {
        return None;
    }
    // Likewise only the shipped window is init's to size. Why: #3020.
    let window_of = |t: &str| utility_n_ctx_span(t).and_then(|(a, b)| t[a..b].parse::<u32>().ok());
    let shipped_window = window_of(EXAMPLE_PROFILES_JSON);
    Some((current.to_string(), window_of(text).filter(|w| Some(*w) == shipped_window)))
}

/// A utility binding the fills may change. Why: #3207, #3962.
fn has_utility_slot(text: &str) -> bool {
    shipped_utility_binding(text).is_some() && !utility_on_unmanaged_endpoint(text)
}

fn apply_utility_plan(text: &str, current: &str, plan: &UtilityPlan) -> Option<String> {
    match plan {
        UtilityPlan::Keep | UtilityPlan::Missing(_) => None,
        UtilityPlan::Bind { id, n_ctx } => set_utility_binding(text, id.as_deref().unwrap_or(current), *n_ctx),
        UtilityPlan::Unbind(_) => remove_utility_binding(text),
    }
}

/// Parsed as the loader parses it, so a broken profile elsewhere cannot switch this guard off. Why: #3207, #1282.
fn utility_on_unmanaged_endpoint(text: &str) -> bool {
    darkmux_profiles::profiles::parse_registry_lenient(text).is_ok_and(|mut r| {
        r.materialize_endpoints();
        r.utility_is_unmanaged()
    })
}

fn fill_utility_model(registry: &mut RegistryEdit<'_>) -> std::result::Result<Option<UtilityPlan>, String> {
    let text = registry.read()?;
    let Some((current, window)) = shipped_utility_binding(&text) else {
        return Ok(None);
    };
    // Served there, not by LM Studio: its downloads and headroom say nothing about it. Why: #3207.
    if utility_on_unmanaged_endpoint(&text) {
        return Ok(None);
    }
    // An unreachable lms was already reported by the worker fill.
    let Ok(available) = engine::lmstudio().catalog() else {
        return Ok(None);
    };
    let (worker_bytes, floor) = worker_facts(&text, &available);
    let headroom = if window.is_some() { ai_headroom_bytes() } else { None };
    let plan = plan_utility_binding(&current, window, &available, headroom, worker_bytes, floor);
    if let Some(filled) = apply_utility_plan(&text, &current, &plan) {
        registry.write(&text, &filled, Fill { worker: None, utility: Some(&plan) })?;
    } else if !matches!(plan, UtilityPlan::Missing(_)) {
        return Ok(None);
    }
    Ok(Some(plan))
}

/// The same root `config.json` uses, honoring `DARKMUX_HOME`: the two once split one install across two
/// roots. Why: #2450.
fn user_profile_registry_path() -> Result<PathBuf> {
    use darkmux_types::paths::{ResolveScope, resolve};
    Ok(resolve(ResolveScope::ForceUser).profiles)
}

/// The full self-documenting default, `machine_id` personalized; an existing file is only offered what it lacks.
/// Why: #661, #3962.
fn bootstrap_config(dry_run: bool, confirm: &mut dyn Confirm) -> Result<(PathBuf, bool, Option<ConfigGap>)> {
    use darkmux_types::paths::{ResolveScope, resolve};

    let config_path = resolve(ResolveScope::ForceUser).config;
    if config_path.exists() {
        let gap = offer_missing_settings(&config_path, dry_run, confirm)?;
        return Ok((config_path, false, gap));
    }
    if dry_run {
        return Ok((config_path, true, None));
    }
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let (created, gap) = create_config(&config_path, confirm)?;
    Ok((config_path, created, gap))
}

/// Another writer may have made the file first; then it is theirs, as one found already there is. Why: #3722.
fn create_config(path: &Path, confirm: &mut dyn Confirm) -> Result<(bool, Option<ConfigGap>)> {
    match crate::config_cmd::replace_config(path, None, &default_config()?)? {
        true => Ok((true, None)),
        false => Ok((false, offer_missing_settings(path, false, confirm)?)),
    }
}

/// The defaults, a seeded `machine_id`, and the hooks and audit directories under a non-default `DARKMUX_HOME`.
fn default_config() -> Result<Value> {
    use darkmux_types::config::DarkmuxConfig;
    use darkmux_types::paths::{ResolveScope, resolve};

    let mut cfg = DarkmuxConfig::with_defaults();
    if let Some(name) = computer_name() {
        cfg.machine_id = Some(name);
    }
    let resolved_paths = resolve(ResolveScope::ForceUser);
    let is_default_home = dirs::home_dir().map(|h| h.join(".darkmux")) == Some(resolved_paths.root.clone());
    if !is_default_home {
        if let Some(hooks) = cfg.hooks.as_mut() {
            hooks.outbox_dir = Some(resolved_paths.root.join("hooks").display().to_string());
        }
        if let Some(audit) = cfg.audit.as_mut() {
            audit.dir = Some(resolved_paths.root.join("audit").display().to_string());
        }
    }
    serde_json::to_value(&cfg).context("serializing config.json")
}

pub fn config_line(report: &InitReport) -> Option<String> {
    let path = report.config_path.as_deref()?;
    let set = report.engine_set.is_some();
    let shown = path.display();
    Some(match &report.config_gap {
        Some(gap) => config_gap_line(path, gap, set),
        None if report.config_created => {
            format!("config: created at {shown} (machine_id seeded — edit to set Redis, dirs, runtime knobs)")
        }
        None if set => format!("config: set `default_engine` at {shown}; your other values were kept"),
        None => format!("config: already present at {shown}"),
    })
}

fn config_gap_line(path: &Path, gap: &ConfigGap, engine_set: bool) -> String {
    let path = path.display();
    let count = count_settings(gap.missing.len());
    let kept = if engine_set { format!("set only `default_engine` at {path}") } else { format!("left as it is at {path}") };
    match gap.outcome {
        GapOutcome::Added if engine_set => format!(
            "config: completed at {path}: added {count} it was missing and set `default_engine`; your other values were kept"
        ),
        GapOutcome::Added => {
            format!("config: completed at {path}: added {count} it was missing; your own values were kept")
        }
        GapOutcome::Declined => format!("config: {kept}; {count} not added"),
        GapOutcome::NoTerminal => format!(
            "config: {kept}. It lacks {count}, and there is no terminal to ask on; `darkmux init --dry-run` lists them. \
             Run `darkmux init` on a terminal to add them, or `darkmux config set <key> <value>` for one"
        ),
        GapOutcome::DryRun => format!(
            "config: already present at {path}. It lacks {count}; a run on a terminal would ask before adding them: {}",
            name_settings(&gap.missing)
        ),
        GapOutcome::ChangedMeanwhile => format!(
            "config: {kept}: the file changed while the question was open, so {count} not added. Run `darkmux init` again"
        ),
    }
}

fn count_settings(n: usize) -> String {
    if n == 1 { "1 default setting".to_string() } else { format!("{n} default settings") }
}

fn name_settings(keys: &[String]) -> String {
    keys.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", ")
}

fn missing_settings_question(path: &Path, missing: &[String]) -> String {
    darkmux_types::user_files::escape_text_strict(&format!(
        "darkmux init: {} lacks {}: {}. Add them, keeping your own values?",
        path.display(),
        count_settings(missing.len()),
        name_settings(missing)
    ))
}

fn offer_missing_settings(path: &Path, dry_run: bool, confirm: &mut dyn Confirm) -> Result<Option<ConfigGap>> {
    let before = fs::read_to_string(path).ok();
    let Some((completed, missing)) = plan_completion(path)? else { return Ok(None) };
    let outcome = if dry_run {
        GapOutcome::DryRun
    } else {
        match confirm.confirm(&missing_settings_question(path, &missing)) {
            None => GapOutcome::NoTerminal,
            Some(false) => GapOutcome::Declined,
            Some(true) => match crate::config_cmd::replace_config(path, before.as_deref(), &completed)? {
                true => GapOutcome::Added,
                false => GapOutcome::ChangedMeanwhile,
            },
        }
    };
    Ok(Some(ConfigGap { missing, outcome }))
}

/// `None` when nothing is missing, or when `config set` would refuse to rewrite the file: doctor names that problem.
fn plan_completion(path: &Path) -> Result<Option<(Value, Vec<String>)>> {
    let Ok(mut existing) = crate::config_cmd::load_object_for_write(path) else {
        return Ok(None);
    };
    let mut defaults = default_config()?;
    for key in NEVER_COMPLETED {
        remove_dotted(&mut defaults, key);
    }
    let missing = add_missing_keys(&mut existing, &defaults, "");
    Ok((!missing.is_empty()).then_some((existing, missing)))
}

/// Keys whose absence darkmux reads differently: `machine_id` falls back to `hostname(1)`, `redis.host`
/// assembles no URL, and the two dirs derive from the root. `init_completion_tests` pins the list. Why: #3656.
const NEVER_COMPLETED: &[&str] = &["machine_id", "redis.host", "audit.dir", "hooks.outbox_dir"];

fn remove_dotted(root: &mut Value, key: &str) {
    let (parent, leaf) = match key.rsplit_once('.') {
        Some((parent, leaf)) => (parent.split('.').try_fold(&mut *root, |v, seg| v.get_mut(seg)), leaf),
        None => (Some(root), key),
    };
    if let Some(obj) = parent.and_then(Value::as_object_mut) {
        obj.remove(leaf);
    }
}

/// A key `target` holds with any other value is the operator's and is left alone.
fn add_missing_keys(target: &mut Value, defaults: &Value, prefix: &str) -> Vec<String> {
    let (Some(target), Some(defaults)) = (target.as_object_mut(), defaults.as_object()) else {
        return Vec::new();
    };
    let mut added = Vec::new();
    for (key, default) in defaults {
        let path = if prefix.is_empty() { key.clone() } else { format!("{prefix}.{key}") };
        match target.get_mut(key) {
            None => {
                target.insert(key.clone(), default.clone());
                let block = default.as_object().is_some_and(|o| !o.is_empty());
                added.push(if block { format!("{path}.*") } else { path });
            }
            Some(own) => added.extend(add_missing_keys(own, default, &path)),
        }
    }
    added
}

/// macOS `scutil --get LocalHostName` (friendly and identifier-safe), else `hostname` minus `.local`.
/// A visible seed the operator will likely rename.
fn computer_name() -> Option<String> {
    fn run(cmd: &str, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new(cmd).args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if name.is_empty() { None } else { Some(name) }
    }

    #[cfg(target_os = "macos")]
    if let Some(name) = run("scutil", &["--get", "LocalHostName"]) {
        return Some(name);
    }
    // A host named `.local` trims to empty, which must stay `None`, never `machine_id: ""`.
    run("hostname", &[]).and_then(|h| {
        let trimmed = h.trim_end_matches(".local");
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

const HOOK_MARKER: &str = "darkmux:session-start";
const CLAUDE_MD_HEADER: &str = "<!-- darkmux:integration:start -->";
const CLAUDE_MD_FOOTER: &str = "<!-- darkmux:integration:end -->";
const AGENTS_MD_HEADER: &str = "<!-- darkmux:integration:agents:start -->";
const AGENTS_MD_FOOTER: &str = "<!-- darkmux:integration:agents:end -->";

/// One body for both templates, so they cannot drift. Why: #1449.
const INTEGRATION_SECTION_BODY: &str = r#"# darkmux

This project uses [darkmux](https://github.com/kstrat2001/darkmux), a mission orchestrator and lab for local AI. You dispatch roles and launch missions to a crew of local-AI seats; each seat runs on the model its profile names: one of your own local models, or a hosted endpoint when a role needs frontier weights. darkmux keeps the right models resident at the right context under your RAM budget — you don't manage residency by hand.

## Available skills

- `/darkmux-status` — what's currently loaded
- `/darkmux-list-stacks` — see all available profiles
- `/darkmux-list-workloads` / `/darkmux-lab-run` — execute lab workloads
- `/darkmux-list-runs` / `/darkmux-analyze-run` / `/darkmux-compare-runs` — inspect run history

## Dispatch policy

Launch a config-defined mission with `darkmux mission launch <config>` and watch it run as a live task graph, gated on your sign-off; each run finalizes into a typed envelope. For a single turn, `darkmux dispatch <role> "<text>"` sends work to one seat. Before relying on a config, measure it with `darkmux lab run <workload>` (wall clock, compaction events, verify outcome) so your choices rest on numbers, not guesses."#;

fn claude_settings_path() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("could not resolve home directory"))?;
    Ok(home.join(".claude").join("settings.json"))
}

fn claude_settings_error(path: &Path, e: darkmux_profiles::registry_write::WriteError) -> anyhow::Error {
    use darkmux_profiles::registry_write::WriteError;
    match e {
        WriteError::Changed => {
            anyhow!("{} changed while darkmux was editing it, so nothing was written; run {HOOK_COMMAND} again", path.display())
        }
        WriteError::Failed(why) => anyhow!(why),
    }
}

/// Bare `darkmux init` writes no hook.
const HOOK_COMMAND: &str = "`darkmux init --with-hook`";

/// The file's text and what it says; a missing or blank file holds no settings to lose. Why: #3982.
fn read_claude_settings(path: &Path) -> Result<(Option<String>, Value)> {
    let raw = darkmux_profiles::registry_write::read_now(path).map_err(|e| claude_settings_error(path, e))?;
    let value = match raw.as_deref().filter(|t| !t.trim().is_empty()) {
        None => Value::Object(Default::default()),
        Some(text) => serde_json::from_str(text).with_context(|| {
            format!("{} is not valid JSON, so darkmux left it as it is; fix it, then run {HOOK_COMMAND} again", path.display())
        })?,
    };
    Ok((raw, value))
}

fn write_claude_settings(path: &Path, read: Option<&str>, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    darkmux_profiles::registry_write::replace_locked(path, read, text).map_err(|e| claude_settings_error(path, e))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookOutcome {
    Added,
    AlreadyPresent,
    Repaired,
}

fn runs_darkmux_hook(handler: &Value) -> bool {
    handler.get("command").and_then(Value::as_str).is_some_and(|c| c.contains(HOOK_MARKER))
}

/// `SessionStart` holds groups of handlers. An older darkmux wrote its handler where a group goes, which Claude
/// Code skips. Why: #3983.
fn group_handlers(group: &Value) -> &[Value] {
    group.get("hooks").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Takes out darkmux's own handlers and leaves everyone else's; a group goes only when that empties it. Why: #3983.
fn remove_darkmux_hooks(groups: &mut Vec<Value>) {
    groups.retain_mut(|group| {
        let misplaced = runs_darkmux_hook(group);
        let grouped = group_handlers(group).iter().any(runs_darkmux_hook);
        if let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) {
            handlers.retain(|h| !runs_darkmux_hook(h));
        }
        !(misplaced || grouped) || keeps_others(group, misplaced)
    });
}

fn keeps_others(group: &mut Value, misplaced: bool) -> bool {
    if let Some(fields) = group.as_object_mut().filter(|_| misplaced) {
        fields.remove("type");
        fields.remove("command");
    }
    !group_handlers(group).is_empty()
}

/// Edits the groups in place, except for [`HookOutcome::AlreadyPresent`].
fn place_darkmux_hook(groups: &mut Vec<Value>, force: bool) -> HookOutcome {
    let misplaced = groups.iter().any(runs_darkmux_hook);
    let grouped = groups.iter().flat_map(group_handlers).any(runs_darkmux_hook);
    if grouped && !misplaced && !force {
        return HookOutcome::AlreadyPresent;
    }
    remove_darkmux_hooks(groups);
    groups.push(serde_json::json!({
        "hooks": [{
            "type": "command",
            "command": format!("# {HOOK_MARKER}\n/usr/bin/env -S sh -c 'darkmux machine status 2>/dev/null || true'")
        }]
    }));
    if misplaced { HookOutcome::Repaired } else { HookOutcome::Added }
}

fn ensure_session_start_hook(settings_path: &Path, dry_run: bool, force: bool) -> Result<HookOutcome> {
    let (raw, mut value) = read_claude_settings(settings_path)?;
    let refused = |why: &str| {
        anyhow!("{}: {why}, so darkmux left it as it is; fix it, then run {HOOK_COMMAND} again", settings_path.display())
    };

    let hooks = value
        .as_object_mut()
        .ok_or_else(|| refused("the file is not a JSON object"))?
        .entry("hooks".to_string())
        .or_insert(Value::Object(Default::default()));
    let hooks_obj = hooks
        .as_object_mut()
        .ok_or_else(|| refused("`hooks` is not an object"))?;
    let groups = hooks_obj
        .entry("SessionStart".to_string())
        .or_insert(Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| refused("`hooks.SessionStart` is not an array"))?;

    let outcome = place_darkmux_hook(groups, force);
    if outcome != HookOutcome::AlreadyPresent && !dry_run {
        let pretty = serde_json::to_string_pretty(&value)? + "\n";
        write_claude_settings(settings_path, raw.as_deref(), &pretty)?;
    }
    Ok(outcome)
}

/// Idempotent via the marker comments; with `--force` the marked block is refreshed and the user's prose
/// outside it kept. Why: #1449.
fn ensure_claude_md_section(target: &Path, dry_run: bool, force: bool) -> Result<bool> {
    let existing = if target.exists() {
        fs::read_to_string(target)?
    } else {
        String::new()
    };

    let has_block = existing.contains(CLAUDE_MD_HEADER);
    if has_block && !force {
        return Ok(false);
    }

    let section = darkmux_claude_md_section();
    let new_contents = if has_block {
        replace_marked_section(target, &existing, CLAUDE_MD_HEADER, CLAUDE_MD_FOOTER, &section)?
    } else if existing.is_empty() {
        section
    } else {
        format!("{}\n\n{}", existing.trim_end(), section)
    };

    if !dry_run {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, new_contents)?;
    }
    Ok(true)
}

/// Bails rather than corrupt the file on a missing end marker or markers out of order. Why: #1449.
fn replace_marked_section(
    doc: &Path,
    existing: &str,
    header: &str,
    footer: &str,
    section: &str,
) -> Result<String> {
    let start = existing
        .find(header)
        .ok_or_else(|| anyhow!("darkmux start marker `{header}` unexpectedly absent"))?;
    let end = existing.find(footer).ok_or_else(|| {
        anyhow!(
            "darkmux start marker `{header}` is present but the end marker `{footer}` is missing \
             in {}, so darkmux will not rewrite the block. Fix the markers by hand, or remove \
             the darkmux block entirely and re-run.",
            doc.display()
        )
    })?;
    if end < start {
        return Err(anyhow!(
            "darkmux markers are out of order in {} (`{footer}` appears before `{header}`), \
             so darkmux will not rewrite the block. Fix the markers by hand and re-run.",
            doc.display()
        ));
    }
    let end_idx = end + footer.len();
    let before = &existing[..start];
    let after = &existing[end_idx..];
    // Drop the section's trailing newline so no blank line lands ahead of the user's prose.
    let block = section.trim_end_matches('\n');
    let mut out = String::with_capacity(before.len() + block.len() + after.len() + 1);
    out.push_str(before);
    out.push_str(block);
    out.push_str(after);
    // Preserve a trailing newline when the block sat at end-of-file.
    if after.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn darkmux_claude_md_section() -> String {
    format!(
        "{header}\n\n{body}\n\n{footer}\n",
        header = CLAUDE_MD_HEADER,
        body = INTEGRATION_SECTION_BODY,
        footer = CLAUDE_MD_FOOTER,
    )
}

/// Same marker-replace semantics as `ensure_claude_md_section`. Why: #1449.
fn ensure_agents_md_section(target: &Path, dry_run: bool, force: bool) -> Result<bool> {
    let existing = if target.exists() {
        fs::read_to_string(target)?
    } else {
        String::new()
    };

    let has_block = existing.contains(AGENTS_MD_HEADER);
    if has_block && !force {
        return Ok(false);
    }

    let section = darkmux_agents_md_section();
    let new_contents = if has_block {
        replace_marked_section(target, &existing, AGENTS_MD_HEADER, AGENTS_MD_FOOTER, &section)?
    } else if existing.is_empty() {
        section
    } else {
        format!("{}\n\n{}", existing.trim_end(), section)
    };

    if !dry_run {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, new_contents)?;
    }
    Ok(true)
}

fn darkmux_agents_md_section() -> String {
    format!(
        "{header}\n\n{body}\n\n{footer}\n",
        header = AGENTS_MD_HEADER,
        body = INTEGRATION_SECTION_BODY,
        footer = AGENTS_MD_FOOTER,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // Why: #316.
    #[test]
    fn a_server_that_does_not_list_the_shipped_utility_unbinds_it() {
        let mut report = InitReport::default();
        let models = vec!["mlx-community/Muse-Glimmer-30B-8bit".to_string()];
        let text = fill_server_utility(EXAMPLE_PROFILES_JSON.to_string(), "local-8080", &models, &mut report);
        assert!(utility_value_span(&text).is_none(), "the binding was kept:\n{text}");
        serde_json::from_str::<serde_json::Value>(&text).expect("still valid JSON");
        let reason = report.utility_model_unregistered_reason.expect("a reason");
        assert!(reason.contains("local-8080") && reason.contains("internal.utility"), "{reason}");
        assert_eq!(report.utility_model_unfilled_reason, None);
    }

    /// Why: #3287.
    #[test]
    fn a_server_utility_is_rebound_kept_or_left_alone() {
        let shipped = {
            let (a, b) = utility_value_span(EXAMPLE_PROFILES_JSON).unwrap();
            EXAMPLE_PROFILES_JSON[a..b].to_string()
        };
        let bare = shipped.rsplit('/').next().unwrap();
        let prefixed = format!("mlx-community/{bare}");

        let mut report = InitReport::default();
        let listed = std::slice::from_ref(&prefixed);
        let text = fill_server_utility(EXAMPLE_PROFILES_JSON.to_string(), "mlx", listed, &mut report);
        let (a, b) = utility_value_span(&text).expect("still bound");
        assert_eq!(&text[a..b], prefixed, "moved to the key the server lists");
        assert_eq!(report.utility_model_filled.as_deref(), Some(prefixed.as_str()));
        assert_eq!(report.utility_model_unregistered_reason, None);

        let mut report = InitReport::default();
        let listed = std::slice::from_ref(&shipped);
        let text = fill_server_utility(EXAMPLE_PROFILES_JSON.to_string(), "mlx", listed, &mut report);
        assert_eq!(text, EXAMPLE_PROFILES_JSON, "listed as bound: unchanged");
        assert_eq!((report.utility_model_filled, report.utility_model_unregistered_reason), (None, None));

        let mut v: serde_json::Value = serde_json::from_str(EXAMPLE_PROFILES_JSON).unwrap();
        v["endpoints"]["mlx-local"] = serde_json::json!({ "url": "http://127.0.0.1:8080/v1" });
        v["internal"]["utility"]["endpoint"] = serde_json::json!("mlx-local");
        let unmanaged = serde_json::to_string_pretty(&v).unwrap();
        let hand_set = EXAMPLE_PROFILES_JSON.replace(&shipped, "operator/own-utility");
        for text in [unmanaged, hand_set] {
            let mut report = InitReport::default();
            let out = fill_server_utility(text.clone(), "mlx", &["other/model".to_string()], &mut report);
            assert_eq!(out, text, "left alone");
            assert_eq!((report.utility_model_filled, report.utility_model_unregistered_reason), (None, None));
        }
    }

    /// Why: #3287.
    #[test]
    fn put_back_restores_or_removes_the_registry_and_says_whether_it_could() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        fs::write(&path, "changed").unwrap();
        // A registry someone else changed since is not ours to put back. Why: #3569.
        assert_eq!(put_back(&path, Some("before"), "what this run wrote"), "profiles.json could NOT be put back");
        assert_eq!(fs::read_to_string(&path).unwrap(), "changed");
        assert_eq!(put_back(&path, Some("before"), "changed"), "profiles.json was put back");
        assert_eq!(fs::read_to_string(&path).unwrap(), "before");
        // With no registry before, removed only while it holds what this run wrote. Why: #3569.
        assert_eq!(put_back(&path, None, "what this run wrote"), "profiles.json could NOT be put back");
        assert_eq!(fs::read_to_string(&path).unwrap(), "before");
        assert_eq!(put_back(&path, None, "before"), "profiles.json was put back");
        assert!(!path.exists(), "no registry before, none after");
        assert_eq!(put_back(&path, None, "before"), "profiles.json could NOT be put back");
        let unwritable = dir.path().join("no-such-dir").join("profiles.json");
        assert_eq!(put_back(&unwritable, Some("before"), "x"), "profiles.json could NOT be put back");
    }

    #[test]
    fn example_config_matches_with_defaults() {
        // The drift guard: a changed default fails until `config.example.json` is regenerated.
        use darkmux_types::config::DarkmuxConfig;
        let expected = format!(
            "{}\n",
            serde_json::to_string_pretty(&DarkmuxConfig::with_defaults()).unwrap()
        );
        assert_eq!(
            EXAMPLE_CONFIG, expected,
            "config.example.json drifted from DarkmuxConfig::with_defaults() — regenerate it"
        );
        let cfg: DarkmuxConfig = serde_json::from_str(EXAMPLE_CONFIG).unwrap();
        assert_eq!(cfg.redis.as_ref().and_then(|r| r.enabled), Some(false));
        assert_eq!(cfg.audit.as_ref().and_then(|a| a.enabled), Some(false));
        assert_eq!(cfg.hooks.as_ref().and_then(|h| h.enabled), Some(false));
        assert_eq!(cfg.hooks.as_ref().and_then(|h| h.outbox_dir.as_deref()), Some("~/.darkmux/hooks"));
        assert_eq!(cfg.hooks.as_ref().and_then(|h| h.rules.as_ref().map(|r| r.is_empty())), Some(true));
        assert!(cfg.extras.is_empty(), "example must use only documented keys");
    }

    #[test]
    fn add_missing_keys_adds_only_what_is_absent_and_names_each() {
        let mut own = serde_json::json!({ "a": 1, "b": { "x": "mine" }, "c": "not-an-object" });
        let defaults = serde_json::json!({ "a": 9, "b": { "x": "d", "y": 2 }, "c": { "z": 3 }, "d": false, "e": { "f": 1 }, "g": {} });
        let added = add_missing_keys(&mut own, &defaults, "");
        assert_eq!(added, ["b.y", "d", "e.*", "g"]);
        assert_eq!(
            own,
            serde_json::json!({ "a": 1, "b": { "x": "mine", "y": 2 }, "c": "not-an-object", "d": false, "e": { "f": 1 }, "g": {} })
        );
    }

    #[test]
    fn the_config_gap_line_says_what_happened_and_what_to_do() {
        let line = |outcome, missing: &[&str]| {
            let missing = missing.iter().map(|k| k.to_string()).collect();
            config_gap_line(Path::new("/c.json"), &ConfigGap { missing, outcome }, false)
        };
        let two = ["redis.*", "d"];
        assert_eq!(
            line(GapOutcome::Added, &two),
            "config: completed at /c.json: added 2 default settings it was missing; your own values were kept"
        );
        assert_eq!(line(GapOutcome::Declined, &["d"]), "config: left as it is at /c.json; 1 default setting not added");
        assert_eq!(
            line(GapOutcome::NoTerminal, &two),
            "config: left as it is at /c.json. It lacks 2 default settings, and there is no terminal to ask on; \
             `darkmux init --dry-run` lists them. Run `darkmux init` on a terminal to add them, or `darkmux config set \
             <key> <value>` for one"
        );
        assert_eq!(
            line(GapOutcome::DryRun, &two),
            "config: already present at /c.json. It lacks 2 default settings; a run on a terminal would ask before \
             adding them: `redis.*`, `d`"
        );
        assert_eq!(
            line(GapOutcome::ChangedMeanwhile, &two),
            "config: left as it is at /c.json: the file changed while the question was open, so 2 default settings not \
             added. Run `darkmux init` again"
        );
        let report = |gap: Option<ConfigGap>| InitReport {
            config_path: Some("/c.json".into()),
            config_already_present: true,
            engine_set: Some("local-8080".into()),
            config_gap: gap.and_then(ConfigGap::without_the_engine),
            ..Default::default()
        };
        let only_the_engine = ConfigGap { missing: vec!["default_engine".into()], outcome: GapOutcome::Declined };
        for gap in [None, Some(only_the_engine)] {
            assert_eq!(
                config_line(&report(gap)).unwrap(),
                "config: set `default_engine` at /c.json; your other values were kept"
            );
        }
        let changed = ConfigGap { missing: vec!["default_engine".into(), "d".into()], outcome: GapOutcome::ChangedMeanwhile };
        let line = config_line(&report(Some(changed))).unwrap();
        assert!(line.starts_with("config: set only `default_engine` at /c.json: the file changed"), "{line}");
        assert!(line.contains("so 1 default setting not added"), "{line}");
    }

    #[test]
    fn the_missing_settings_question_names_each_and_shows_a_mark_in_the_path_as_text() {
        let missing = ["redis.*".to_string(), "d".to_string()];
        assert_eq!(
            missing_settings_question(Path::new("/p/\u{200f}c.json"), &missing),
            "darkmux init: /p/\\u{200f}c.json lacks 2 default settings: `redis.*`, `d`. Add them, keeping your own values?"
        );
    }

    #[test]
    fn the_engine_question_shows_a_mark_in_what_it_names_as_text() {
        assert_eq!(
            engine_question("http://h/\u{200f}v1", "set `m\u{200f}`"),
            "an engine answers at http://h/\\u{200f}v1. Should init set `m\\u{200f}`?"
        );
    }

    #[serial_test::serial]
    #[test]
    fn bootstrap_config_writes_full_personalized_and_skips_if_exists() {
        use darkmux_types::config::{CONFIG_SCHEMA_VERSION, DarkmuxConfig};
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()); }

        let (path, created, _) = bootstrap_config(false, &mut TerminalConfirm).unwrap();
        assert!(created, "fresh config is created");
        assert_eq!(path, tmp.path().join("config.json"));
        let cfg: DarkmuxConfig = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(cfg.schema_version.as_deref(), Some(CONFIG_SCHEMA_VERSION));
        assert!(cfg.machine_id.is_some(), "machine_id seeded from the computer name");
        assert_eq!(cfg.redis.as_ref().and_then(|r| r.enabled), Some(false));
        assert_eq!(cfg.redis.as_ref().and_then(|r| r.maxlen), Some(10_000));
        assert_eq!(cfg.redis.as_ref().and_then(|r| r.telemetry_maxlen), Some(10_000));
        assert_eq!(cfg.audit.as_ref().and_then(|a| a.enabled), Some(false));
        assert_eq!(
            cfg.audit.as_ref().and_then(|a| a.dir.as_deref()),
            Some(tmp.path().join("audit").to_str().unwrap()),
            "audit dir must resolve under DARKMUX_HOME, not literal ~/.darkmux"
        );
        assert_eq!(
            cfg.hooks.as_ref().and_then(|h| h.outbox_dir.as_deref()),
            Some(tmp.path().join("hooks").to_str().unwrap()),
            "hooks outbox dir must resolve under DARKMUX_HOME, not literal ~/.darkmux"
        );
        assert_eq!(
            cfg.runtime.as_ref().and_then(|r| r.inactivity_timeout_seconds),
            Some(600)
        );
        assert_eq!(
            cfg.runtime.as_ref().and_then(|r| r.model_load_timeout_seconds),
            Some(600)
        );
        // Unbounded by default: an existing mission's behavior must not change until an operator opts in. Why: #2678.
        assert_eq!(
            cfg.runtime.as_ref().and_then(|r| r.mission_wall_clock_timeout_seconds),
            Some(0)
        );
        assert_eq!(
            cfg.runtime.as_ref().and_then(|r| r.host_sampler_interval_ms),
            Some(5000)
        );
        assert_eq!(cfg.hooks.as_ref().and_then(|h| h.enabled), Some(false));
        assert_ne!(cfg.machine_id.as_deref(), Some("my-machine"));
        assert!(cfg.dirs.is_none(), "derived dirs are surfaced by doctor, not frozen");

        let (path2, created2, gap2) = bootstrap_config(false, &mut TerminalConfirm).unwrap();
        assert_eq!(path2, path);
        assert!(!created2, "existing config is left untouched");
        assert_eq!(gap2, None, "a full config lacks nothing");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    /// Why: #3722.
    #[serial_test::serial]
    #[test]
    fn a_config_another_writer_made_first_is_kept_and_not_reported_as_created() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.json");
        let theirs = r#"{"machine_id":"theirs"}"#;
        fs::write(&path, theirs).unwrap();
        struct SaysNo;
        impl Confirm for SaysNo {
            fn confirm(&mut self, _: &str) -> Option<bool> {
                Some(false)
            }
        }
        let (created, gap) = create_config(&path, &mut SaysNo).unwrap();
        assert!(!created, "init reports only what it created");
        assert_eq!(gap.map(|g| g.outcome), Some(GapOutcome::Declined), "and offers what the file lacks");
        assert_eq!(fs::read_to_string(&path).unwrap(), theirs);
    }

    #[serial_test::serial]
    #[test]
    fn bootstrap_config_dry_run_does_not_write() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()); }

        let (path, created, _) = bootstrap_config(true, &mut TerminalConfirm).unwrap();
        assert!(created, "dry-run reports the intent to create");
        assert!(!path.exists(), "dry-run writes nothing");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    #[test]
    fn claude_md_section_includes_marker_comments() {
        let s = darkmux_claude_md_section();
        assert!(s.contains(CLAUDE_MD_HEADER));
        assert!(s.contains(CLAUDE_MD_FOOTER));
        assert!(s.contains(INTEGRATION_SECTION_BODY));
    }

    #[test]
    fn agents_md_section_includes_marker_comments() {
        let s = darkmux_agents_md_section();
        assert!(s.contains(AGENTS_MD_HEADER));
        assert!(s.contains(AGENTS_MD_FOOTER));
        assert!(s.contains(INTEGRATION_SECTION_BODY));
    }

    #[test]
    fn integration_section_body_teaches_current_identity() {
        // Both templates share this body, so one guard covers both.
        let s = INTEGRATION_SECTION_BODY;
        assert!(s.contains("/darkmux-status"));
        assert!(s.contains("mission orchestrator and lab"));
        assert!(s.contains("mission launch"));
        assert!(s.contains("lab run"));
        assert!(!s.contains("multiplex"));
        assert!(!s.contains("swap"));
    }

    #[test]
    fn ensure_claude_md_appends_to_existing() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        fs::write(&p, "# Project\n\nExisting content here.\n").unwrap();
        let appended = ensure_claude_md_section(&p, false, false).unwrap();
        assert!(appended);
        let after = fs::read_to_string(&p).unwrap();
        assert!(after.contains("Existing content here"));
        assert!(after.contains(CLAUDE_MD_HEADER));
        assert!(after.contains("# darkmux"));
    }

    #[test]
    fn ensure_claude_md_creates_when_missing() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let appended = ensure_claude_md_section(&p, false, false).unwrap();
        assert!(appended);
        assert!(p.exists());
    }

    #[test]
    fn ensure_claude_md_idempotent() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        ensure_claude_md_section(&p, false, false).unwrap();
        let second = ensure_claude_md_section(&p, false, false).unwrap();
        assert!(!second);
        let after = fs::read_to_string(&p).unwrap();
        assert_eq!(after.matches(CLAUDE_MD_HEADER).count(), 1);
    }

    #[test]
    fn ensure_agents_md_idempotent() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("AGENTS.md");
        ensure_agents_md_section(&p, false, false).unwrap();
        let second = ensure_agents_md_section(&p, false, false).unwrap();
        assert!(!second);
        let after = fs::read_to_string(&p).unwrap();
        assert_eq!(after.matches(AGENTS_MD_HEADER).count(), 1);
    }

    #[test]
    fn ensure_claude_md_force_refreshes_block_in_place() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let stale = format!(
            // drift-guard:allow darkmux swap — deliberate STALE fixture; the test proves --force strips this retired verb (#1469)
            "# My Project\n\nMy own notes above.\n\n{CLAUDE_MD_HEADER}\n\n# darkmux\n\nSTALE: multiplex local LLM stacks with `darkmux swap`.\n\n{CLAUDE_MD_FOOTER}\n\nMy own notes below.\n"
        );
        fs::write(&p, &stale).unwrap();

        let noop = ensure_claude_md_section(&p, false, false).unwrap();
        assert!(!noop);
        assert!(fs::read_to_string(&p).unwrap().contains("STALE"));

        let changed = ensure_claude_md_section(&p, false, true).unwrap();
        assert!(changed);
        let after = fs::read_to_string(&p).unwrap();
        assert!(!after.contains("STALE"), "stale block must be gone: {after}");
        assert!(!after.contains("multiplex"), "retired identity gone: {after}");
        assert!(!after.contains("darkmux swap"), "retired verb gone: {after}"); // drift-guard:allow darkmux swap — test asserts the retired verb is stripped (#1469)
        assert!(after.contains("mission orchestrator and lab"));
        assert!(after.contains("My own notes above."));
        assert!(after.contains("My own notes below."));
        assert_eq!(after.matches(CLAUDE_MD_HEADER).count(), 1);
        assert_eq!(after.matches(CLAUDE_MD_FOOTER).count(), 1);
    }

    #[test]
    fn ensure_claude_md_force_bails_on_missing_end_marker() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let malformed = format!("# Project\n\n{CLAUDE_MD_HEADER}\n\n# darkmux\n\nno end marker here.\n");
        fs::write(&p, &malformed).unwrap();

        let err = ensure_claude_md_section(&p, false, true).unwrap_err();
        assert!(
            err.to_string().contains("end marker"),
            "error names the missing end marker: {err}"
        );
        assert_eq!(fs::read_to_string(&p).unwrap(), malformed);
    }

    #[test]
    fn ensure_claude_md_force_bails_on_out_of_order_markers() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let malformed = format!("{CLAUDE_MD_FOOTER}\n\nbody\n\n{CLAUDE_MD_HEADER}\n");
        fs::write(&p, &malformed).unwrap();

        let err = ensure_claude_md_section(&p, false, true).unwrap_err();
        assert!(
            err.to_string().contains("out of order"),
            "error names the ordering problem: {err}"
        );
        assert_eq!(fs::read_to_string(&p).unwrap(), malformed);
    }

    #[test]
    fn ensure_claude_md_dry_run_does_not_write() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("CLAUDE.md");
        let appended = ensure_claude_md_section(&p, true, false).unwrap();
        assert!(appended);
        assert!(!p.exists());
    }

    #[test]
    fn ensure_session_start_hook_creates_settings() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join(".claude/settings.json");
        let added = ensure_session_start_hook(&p, false, false).unwrap();
        assert_eq!(added, HookOutcome::Added);
        let raw = fs::read_to_string(&p).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let arr = parsed["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert!(arr[0]["hooks"][0]["command"].as_str().unwrap().contains(HOOK_MARKER));
    }

    #[test]
    fn ensure_session_start_hook_idempotent() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join(".claude/settings.json");
        ensure_session_start_hook(&p, false, false).unwrap();
        let second = ensure_session_start_hook(&p, false, false).unwrap();
        assert_eq!(second, HookOutcome::AlreadyPresent);
        let raw = fs::read_to_string(&p).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let arr = parsed["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
    }

    #[test]
    fn ensure_session_start_hook_force_replaces() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join(".claude/settings.json");
        ensure_session_start_hook(&p, false, false).unwrap();
        let second = ensure_session_start_hook(&p, false, true).unwrap();
        assert_eq!(second, HookOutcome::Added);
        let arr = serde_json::from_str::<Value>(&fs::read_to_string(&p).unwrap()).unwrap()
            ["hooks"]["SessionStart"]
            .as_array()
            .cloned()
            .unwrap();
        assert_eq!(arr.len(), 1); // not duplicated
        assert!(arr[0]["hooks"][0]["command"].as_str().unwrap().contains(HOOK_MARKER));
    }

    fn darkmux_handler() -> Value {
        serde_json::json!({ "type": "command", "command": format!("# {HOOK_MARKER}\necho old") })
    }

    /// The `SessionStart` groups after a run over `before`, and what the run said it did.
    fn session_start_after(before: Value, force: bool) -> (Vec<Value>, HookOutcome) {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("settings.json");
        fs::write(&p, serde_json::json!({ "hooks": { "SessionStart": before } }).to_string()).unwrap();
        let outcome = ensure_session_start_hook(&p, false, force).unwrap();
        let after: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        (after["hooks"]["SessionStart"].as_array().unwrap().clone(), outcome)
    }

    fn is_the_current_group(group: &Value) -> bool {
        group["hooks"].as_array().is_some_and(|h| h.len() == 1)
            && group["hooks"][0]["command"].as_str().is_some_and(|c| c.contains("machine status"))
            && group.get("command").is_none()
    }

    /// Why: #3983.
    #[test]
    fn an_entry_claude_code_skips_is_replaced_without_force() {
        let theirs = serde_json::json!({ "matcher": "startup", "hooks": [{ "type": "command", "command": "mine.sh" }] });
        for force in [false, true] {
            let (after, outcome) = session_start_after(serde_json::json!([darkmux_handler(), theirs]), force);
            assert_eq!((outcome, &after[0], after.len()), (HookOutcome::Repaired, &theirs, 2));
            assert!(is_the_current_group(&after[1]), "{after:?}");
        }
        let both = serde_json::json!([darkmux_handler(), { "hooks": [darkmux_handler()] }]);
        let (after, outcome) = session_start_after(both, false);
        assert_eq!((outcome, after.len()), (HookOutcome::Repaired, 1), "one hook, not two");
        assert!(is_the_current_group(&after[0]), "{after:?}");
    }

    /// Why: #3983.
    #[test]
    fn force_takes_out_only_darkmux_own_handler() {
        let mine = serde_json::json!({ "type": "command", "command": "mine.sh" });
        let before = serde_json::json!([
            { "matcher": "startup", "hooks": [darkmux_handler(), mine] },
            { "matcher": "resume", "hooks": [darkmux_handler()] },
            { "matcher": "clear", "hooks": [] },
        ]);
        let (untouched, outcome) = session_start_after(before.clone(), false);
        assert_eq!((outcome, Value::from(untouched)), (HookOutcome::AlreadyPresent, before.clone()));

        let (after, outcome) = session_start_after(before, true);
        assert_eq!((outcome, after.len()), (HookOutcome::Added, 3), "{after:?}");
        assert_eq!(after[0], serde_json::json!({ "matcher": "startup", "hooks": [mine] }));
        assert_eq!(after[1], serde_json::json!({ "matcher": "clear", "hooks": [] }), "a group darkmux did not empty stays");
        assert!(is_the_current_group(&after[2]), "{after:?}");
    }

    /// Why: #3983.
    #[test]
    fn a_group_that_also_carries_the_misplaced_command_keeps_its_other_handlers() {
        let mine = serde_json::json!({ "type": "command", "command": "mine.sh" });
        let mut group = darkmux_handler();
        group["hooks"] = serde_json::json!([mine]);
        let (after, _) = session_start_after(serde_json::json!([group]), false);
        assert_eq!((&after[0], after.len()), (&serde_json::json!({ "hooks": [mine] }), 2));
    }

    /// Text-level and case-insensitive: the failure was prose in a `description`. Why: #2055.
    #[test]
    fn the_shipped_example_names_no_retired_subsystem() {
        let lowered = EXAMPLE_PROFILES_JSON.to_ascii_lowercase();
        // drift-guard:allow crew sync — this test ASSERTS the retirement; the
        // drift-guard:allow darkmux swap — names here are the needles, not prose.
        for retired in ["openclaw", "crew sync", "darkmux swap"] {
            assert!(
                !lowered.contains(retired),
                "the shipped example registry names the retired `{retired}` — \
                 a fresh `darkmux init` would hand the operator a file \
                 referencing a subsystem this binary does not have"
            );
        }
    }

    #[test]
    fn embedded_example_profiles_parses_as_json() {
        let parsed: serde_json::Value =
            serde_json::from_str(EXAMPLE_PROFILES_JSON).expect("profiles.example.json must parse");
        assert!(parsed.get("profiles").is_some(), "missing 'profiles' field");
    }

    /// Also drift-guards the example's `schema_version` against `PROFILES_SCHEMA_VERSION`.
    #[test]
    fn embedded_example_profiles_passes_full_registry_validation() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        fs::write(&p, EXAMPLE_PROFILES_JSON).unwrap();
        let loaded = darkmux_profiles::profiles::load_registry(Some(p.to_str().unwrap()))
            .expect("embedded example registry must pass load_registry's validation");
        // No declared crews map: staffing is derived from the profile roster. Why: #1426.
        assert!(
            !loaded.registry.extras.contains_key("crews"),
            "the shipped example must not reintroduce the retired `crews` map"
        );
        assert_eq!(
            loaded.registry.schema_version.as_deref(),
            Some(darkmux_types::PROFILES_SCHEMA_VERSION),
            "profiles.example.json schema_version must match PROFILES_SCHEMA_VERSION"
        );
        // Clean under the one registry validation, advice included. Why: #2902.
        let issues = loaded.registry.validate();
        assert!(issues.is_empty(), "the example registry must validate clean: {issues:?}");
        let hosted = &loaded.registry.profiles["hosted-frontier"].models[0];
        assert_eq!(hosted.endpoint.as_ref().and_then(|e| e.named_id()), Some("azure-openai"));
        assert!(hosted.endpoint_kind().unwrap_err().to_string().contains("<your-resource>"), "unusable until filled in: #4010");
    }

    #[test]
    fn ensure_session_start_hook_preserves_existing_settings() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join(".claude/settings.json");
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(
            &p,
            r#"{"theme":"dark","hooks":{"SessionStart":[{"type":"command","command":"echo prior"}]}}"#,
        )
        .unwrap();
        ensure_session_start_hook(&p, false, false).unwrap();
        let parsed: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(parsed["theme"], "dark");
        let arr = parsed["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(arr.len(), 2); // existing preserved + ours appended
    }

    #[test]
    fn ensure_session_start_hook_refuses_invalid_json_and_preserves_bytes() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join(".claude/settings.json");
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let invalid = "{\n  \"theme\": \"dark\",\n  // user comment or trailing comma\n}\n";
        fs::write(&p, invalid).unwrap();

        for dry_run in [true, false] {
            let err = ensure_session_start_hook(&p, dry_run, false)
                .expect_err("invalid JSON in settings.json must be refused");
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&p.display().to_string()),
                "error should name the file path: {msg}"
            );
            assert!(msg.contains("`darkmux init --with-hook`"), "the command that was refused: {msg}");
            assert_eq!(
                fs::read_to_string(&p).unwrap(),
                invalid,
                "invalid settings.json bytes must remain untouched (dry_run={dry_run})"
            );
        }
    }

    /// Why: #3982.
    #[cfg(unix)]
    #[test]
    fn ensure_session_start_hook_keeps_a_linked_settings_file_and_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let (real, link) = (tmp.path().join("dotfiles.json"), tmp.path().join("settings.json"));
        fs::write(&real, " \n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert_eq!(ensure_session_start_hook(&link, false, false).unwrap(), HookOutcome::Added, "a blank file holds no settings to lose");

        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        let v: Value = serde_json::from_str(&fs::read_to_string(&real).unwrap()).unwrap();
        assert!(v["hooks"]["SessionStart"].is_array(), "{v}");
    }

    /// Bare `darkmux init` writes no hook, so every refusal names the flag.
    #[test]
    fn ensure_session_start_hook_refusals_name_the_command_to_run_again() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("settings.json");
        for (text, what) in [("[]", "not a JSON object"), (r#"{"hooks": []}"#, "`hooks` is not"), (r#"{"hooks": {"SessionStart": {}}}"#, "`hooks.SessionStart` is not")] {
            fs::write(&p, text).unwrap();
            let err = ensure_session_start_hook(&p, false, false).unwrap_err().to_string();
            assert!(err.contains(what) && err.contains("`darkmux init --with-hook`"), "{err}");
            assert_eq!(fs::read_to_string(&p).unwrap(), text);
        }
        let changed = claude_settings_error(&p, darkmux_profiles::registry_write::WriteError::Changed).to_string();
        assert!(changed.contains("`darkmux init --with-hook`"), "{changed}");
    }

    /// The preflight refuses what the write would. Why: #3982.
    #[cfg(unix)]
    #[test]
    fn ensure_session_start_hook_refuses_a_dangling_link_before_anything_is_written() {
        let tmp = TempDir::new().unwrap();
        let link = tmp.path().join("settings.json");
        std::os::unix::fs::symlink(tmp.path().join("gone.json"), &link).unwrap();
        for dry_run in [true, false] {
            let err = ensure_session_start_hook(&link, dry_run, false).unwrap_err().to_string();
            assert!(err.contains("gone.json"), "dry_run={dry_run}: {err}");
        }
    }

    // ── #2038: init fills the placeholder model from what LM Studio has ──

    fn meta(key: &str, size_gb: u64, kind: &str) -> engine::ModelMeta {
        engine::ModelMeta {
            model_key: key.to_string(),
            display_name: key.to_string(),
            publisher: String::new(),
            size_bytes: size_gb * 1_000_000_000,
            params_string: None,
            architecture: None,
            max_context_length: Some(32_768),
            trained_for_tool_use: true,
            model_type: kind.to_string(),
            load_names: Vec::new(),
        }
    }

    #[test]
    fn fill_replaces_every_placeholder_and_nothing_else() {
        let reg = r#"{"default_profile":"balanced","profiles":{"fast":{"models":[{"id":"<your-worker-model-id>","n_ctx":32000}]},"gpt":{"models":[{"id":"mlx-community/gpt-oss-120b","n_ctx":100000}]}}}"#;
        let out = fill_placeholder_models(reg, "qwen/qwen3.6-35b-a3b").expect("placeholder present");
        assert!(!out.contains(PLACEHOLDER_MODEL_ID), "{out}");
        assert!(out.contains(r#""id":"qwen/qwen3.6-35b-a3b","n_ctx":32000"#), "{out}");
        assert!(out.contains("mlx-community/gpt-oss-120b"), "a real id is never touched: {out}");
        assert_eq!(fill_placeholder_models(&out, "other"), None, "a registry without the placeholder is left alone");
    }

    #[test]
    fn choose_prefers_a_loaded_model_then_the_largest_llm_that_fits() {
        let avail = vec![meta("small-4b", 3, "llm"), meta("big-70b", 45, "llm"), meta("huge-120b", 70, "llm"), meta("embed", 1, "embedding")];
        assert_eq!(choose_worker_model(&["small-4b".to_string()], &avail, 128, None).as_deref(), Some("small-4b"));
        assert_eq!(choose_worker_model(&[], &avail, 128, None).as_deref(), Some("huge-120b"));
        assert_eq!(choose_worker_model(&[], &avail, 80, None).as_deref(), Some("big-70b"));
        assert_eq!(choose_worker_model(&[], &avail, 16, None).as_deref(), Some("small-4b"));
        assert_eq!(choose_worker_model(&[], &[meta("embed", 1, "embedding")], 128, None), None);
        assert_eq!(choose_worker_model(&[], &[], 128, None), None);
        assert_eq!(choose_worker_model(&["small-4b".to_string()], &avail, 128, Some("maker/small-4b")).as_deref(), Some("huge-120b"));
        assert_eq!(choose_worker_model(&["small-4b".to_string()], &avail[..1], 128, Some("small-4b")).as_deref(), Some("small-4b"));
        // A loaded id that is not in the catalog (a namespaced identifier) still counts.
        assert_eq!(choose_worker_model(&["darkmux:big-70b".to_string()], &avail, 128, None).as_deref(), Some("big-70b"));
    }

    #[test]
    fn worker_model_budget_leaves_headroom() {
        assert!(worker_model_budget_bytes(32) < 32 * 1_000_000_000);
        assert!(worker_model_budget_bytes(32) >= 16 * 1_000_000_000);
    }

    // ── #2053: init verifies the utility binding against LM Studio ────────

    #[test]
    fn utility_model_keeps_a_present_key_and_otherwise_picks_the_smallest_real_llm() {
        let avail = vec![meta("qwen3-4b-instruct-2507", 2, "llm"), meta("big-70b", 45, "llm"), meta("tiny-0.5b", 0, "llm"), meta("embed", 1, "embedding")];
        assert_eq!(choose_utility_model("big-70b", &avail).as_deref(), Some("big-70b"));
        assert_eq!(choose_utility_model("qwen/qwen3-4b-instruct-2507", &avail).as_deref(), Some("qwen3-4b-instruct-2507"));
        assert_eq!(choose_utility_model("nobody/4b", &avail).as_deref(), Some("qwen3-4b-instruct-2507"));
        assert_eq!(choose_utility_model("nobody/4b", &[meta("embed", 1, "embedding")]), None);
    }

    #[test]
    fn set_utility_binding_ignores_a_bare_string() {
        let reg = r#"{"internal":{"utility":"qwen/qwen3-4b-instruct-2507"},"profiles":{}}"#;
        assert_eq!(set_utility_binding(reg, "x", None), None);
    }

    /// Why: #2914.
    #[test]
    fn set_utility_binding_rewrites_the_id_inside_the_object_form() {
        let reg = r#"{"internal":{"utility":{"id":"qwen/qwen3-4b-instruct-2507","n_ctx":120000}},"profiles":{"fast":{"models":[{"id":"qwen/qwen3-4b-instruct-2507","n_ctx":32000}]}}}"#;
        let out = set_utility_binding(reg, "qwen3-4b-instruct-2507", None).expect("binding present");
        assert!(out.contains(r#""utility":{"id":"qwen3-4b-instruct-2507","n_ctx":120000}"#), "{out}");
        assert!(out.contains(r#""models":[{"id":"qwen/qwen3-4b-instruct-2507""#), "the profile model keeps its id: {out}");
        assert_eq!(utility_value_span(r#"{"internal":{"utility":{"n_ctx":1}}}"#), None);
    }

    /// Compared against the real shipped string, not a copy that could drift.
    #[test]
    fn the_shipped_utility_binding_is_readable_from_the_example() {
        let (a, b) = utility_value_span(EXAMPLE_PROFILES_JSON).expect("example registry declares internal.utility");
        assert_eq!(&EXAMPLE_PROFILES_JSON[a..b], "qwen/qwen3-4b-instruct-2507");
        let reg: darkmux_types::ProfileRegistry = serde_json::from_str(EXAMPLE_PROFILES_JSON).unwrap();
        assert_eq!(reg.utility_model_n_ctx(), Some(120_000), "the shipped binding declares its window");
    }

    // ── #3020: the utility window is sized from the machine's AI RAM ──────

    const GIB: u64 = 1024 * 1024 * 1024;

    fn util_meta() -> engine::ModelMeta {
        engine::ModelMeta { max_context_length: Some(262_144), ..meta("qwen3-4b-instruct-2507", 2, "llm") }
    }

    #[test]
    fn utility_window_splits_what_is_left_after_both_models_between_their_kv_caches() {
        let rate = darkmux_profiles::model_ledger::fallback_kv_rate_for_size(2 * GIB);
        // 2 GiB worker + 2 GiB utility, then 2 * 50_000 tokens of KV: 50_000 each.
        let headroom = 4 * GIB + 2 * 50_000 * rate;
        assert_eq!(utility_window(headroom, 2 * GIB, 2 * GIB, 120_000), 50_000);
        assert_eq!(utility_window(1024 * GIB, 2 * GIB, 2 * GIB, 120_000), 120_000);
        assert_eq!(utility_window(3 * GIB, 2 * GIB, 2 * GIB, 120_000), 0);
        assert_eq!(utility_window(0, 0, 2 * GIB, 120_000), 0);
    }

    #[test]
    fn plan_unbinds_on_a_machine_with_no_ai_headroom_and_names_the_fleet_route() {
        let avail = vec![util_meta()];
        let plan = plan_utility_binding("qwen/qwen3-4b-instruct-2507", Some(120_000), &avail, Some(0), 0, 32_000);
        let UtilityPlan::Unbind(reason) = plan else { panic!("expected Unbind, got {plan:?}") };
        assert!(reason.contains("0 GB available for AI"), "{reason}");
        assert!(reason.contains("profile@machine"), "{reason}");
        let plan = plan_utility_binding("qwen/qwen3-4b-instruct-2507", Some(120_000), &[meta("embed", 1, "embedding")], Some(500 * GIB), 0, 32_000);
        assert!(matches!(plan, UtilityPlan::Unbind(ref r) if r.contains("no LLM of at least 1 GB")), "{plan:?}");
        let plan = plan_utility_binding("qwen/qwen3-4b-instruct-2507", None, &[meta("embed", 1, "embedding")], Some(500 * GIB), 0, 32_000);
        assert!(matches!(plan, UtilityPlan::Missing(ref r) if r.contains("is not downloaded") && r.contains("kept")), "{plan:?}");
    }

    #[test]
    fn plan_shrinks_the_shipped_window_to_what_fits_and_keeps_a_hand_set_one() {
        let avail = vec![util_meta()];
        let size = 2 * 1_000_000_000;
        let rate = darkmux_profiles::model_ledger::fallback_kv_rate_for_size(size);
        let headroom = size + 2 * 60_000 * rate;
        assert_eq!(
            plan_utility_binding("qwen3-4b-instruct-2507", Some(120_000), &avail, Some(headroom), 0, 32_000),
            UtilityPlan::Bind { id: None, n_ctx: Some(60_000) }
        );
        let capped = vec![meta("qwen3-4b-instruct-2507", 2, "llm")];
        assert_eq!(
            plan_utility_binding("qwen3-4b-instruct-2507", Some(120_000), &capped, Some(1024 * GIB), 0, 32_000),
            UtilityPlan::Bind { id: None, n_ctx: Some(32_768) }
        );
        let tight = size + 2 * 10_000 * rate;
        let plan = plan_utility_binding("qwen3-4b-instruct-2507", Some(120_000), &avail, Some(tight), 0, 32_000);
        assert!(matches!(plan, UtilityPlan::Unbind(ref r) if r.contains("10000")), "{plan:?}");
        assert_eq!(plan_utility_binding("qwen3-4b-instruct-2507", Some(120_000), &avail, Some(1024 * GIB), 0, 32_000), UtilityPlan::Keep);
        assert_eq!(plan_utility_binding("qwen3-4b-instruct-2507", None, &avail, Some(0), 0, 32_000), UtilityPlan::Keep);
        assert_eq!(plan_utility_binding("qwen3-4b-instruct-2507", Some(120_000), &avail, None, 0, 32_000), UtilityPlan::Keep);
        assert_eq!(
            plan_utility_binding("qwen/qwen3-4b-instruct-2507", Some(120_000), &avail, Some(1024 * GIB), 0, 32_000),
            UtilityPlan::Bind { id: Some("qwen3-4b-instruct-2507".into()), n_ctx: None }
        );
    }

    #[test]
    fn set_and_remove_rewrite_only_the_utility_binding() {
        let reg = "{\n  \"profiles\": {\"fast\": {\"models\": [{\"id\": \"q\", \"n_ctx\": 120000}]}},\n  \"internal\": {\n    \"utility\": { \"id\": \"q\", \"n_ctx\": 120000 }\n  }\n}";
        let out = set_utility_binding(reg, "q2", Some(48_000)).expect("binding present");
        assert!(out.contains(r#""utility": { "id": "q2", "n_ctx": 48000 }"#), "{out}");
        assert!(out.contains(r#"[{"id": "q", "n_ctx": 120000}]"#), "the profile model is untouched: {out}");
        let out = remove_utility_binding(reg).expect("binding present");
        let v: Value = serde_json::from_str(&out).expect("still valid JSON");
        assert_eq!(v["internal"], serde_json::json!({}), "{out}");
        assert_eq!(v["profiles"]["fast"]["models"][0]["n_ctx"], 120_000);
        for reg in [r#"{"internal":{"x":1,"utility":{"id":"q","n_ctx":1}}}"#, r#"{"internal":{"utility":{"id":"q","n_ctx":1}, "x":1}}"#] {
            let v: Value = serde_json::from_str(&remove_utility_binding(reg).unwrap()).unwrap();
            assert_eq!(v["internal"], serde_json::json!({"x": 1}), "{reg}");
        }
        assert_eq!(remove_utility_binding(r#"{"profiles":{}}"#), None);
    }
}


#[cfg(test)]
#[path = "init_tests.rs"]
mod init_tests;

#[cfg(test)]
#[path = "init_completion_tests.rs"]
mod init_completion_tests;
