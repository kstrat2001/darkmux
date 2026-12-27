//! The `/mission` verbs of the ACP panel, on the CLI's own launch path, plus the in-process runner for procedural-only configs.
//! A panel invocation types no diff, so `prepare_launch` fills one from the cwd, keyed on declared inputs, never a name. Why: #2310.

use crate::crew::mission_config::{self, LaunchParams, MissionConfig};
use crate::crew::scheduler::SchedulerReport;
use crate::crew::step_kinds::{FixedEstimator, StepKindRegistry};
use crate::crew::types::{NodeStatus, Step, Task};
use darkmux_flow::payload::{GhVerbExecutedPayload, RunPayload};
use darkmux_types::session_id::{RunId, SessionId};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const MISSION_COMMAND: &str = "mission";

pub const MISSION_HINT: &str = "list | launch <config> [name=value ...] [text] | show <id>";

pub const MISSION_DESCRIPTION: &str =
    "List the launchable mission configs, launch one, or show a mission's phases, runs and tokens";

const MISSION_USAGE: &str = "Use `/mission list`, `/mission launch <config> [name=value ...] [text]` or `/mission show <id>`.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchableConfig {
    /// The registry-resolvable id, never the document body's own `id` field: they can differ on a hand-edited config.
    pub id: String,
    pub summary: String,
    pub accepts_args: bool,
}

const SUMMARY_CAP_CHARS: usize = 160;

pub fn config_summary(config: &MissionConfig) -> String {
    let description = config.description.as_deref().map(str::trim).unwrap_or("");
    if description.is_empty() {
        return config.name.clone();
    }
    crate::mission_status::cap_note(crate::mission_status::first_sentence(description), SUMMARY_CAP_CHARS)
}

/// Skips, with a stderr note, a config that cannot be launched, so one broken override never hides the rest.
/// `Err` is the refusal every launch runs first: one stale user-tier file blocks every launch.
pub fn list_launchable() -> Result<Vec<LaunchableConfig>> {
    crate::mission_launch::preflight_launch()?;
    let mut out = Vec::new();
    for row in crate::mission_config_cli::build_list() {
        if let Some(err) = &row.error {
            eprintln!("[darkmux-acp] skipping mission config \"{}\" while listing: {err}", row.id);
            continue;
        }
        if let Err(e) = crate::fleet::validate_identifier("config_id", &row.id) {
            eprintln!("[darkmux-acp] skipping mission config \"{}\" while listing: {e:#}", row.id);
            continue;
        }
        match mission_config::load(&row.id) {
            Ok(loaded) => out.push(LaunchableConfig {
                summary: config_summary(&loaded.config),
                accepts_args: free_text_input_key(&loaded.config).is_some(),
                id: row.id,
            }),
            Err(e) => eprintln!("[darkmux-acp] skipping mission config \"{}\" while listing: {e:#}", row.id),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MissionVerb {
    List,
    Launch { config_id: String, rest: String },
    Show { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelInvocation {
    Mission(MissionVerb),
    Refused(String),
}

fn split_first_word(text: &str) -> (&str, &str) {
    let text = text.trim();
    match text.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, rest.trim()),
        None => (text, ""),
    }
}

/// The verb word is matched case-insensitively; config and mission ids keep their case.
pub fn parse_mission_verb(args: &str) -> std::result::Result<MissionVerb, String> {
    let (verb, rest) = split_first_word(args);
    let (id, extra) = split_first_word(rest);
    match verb.to_ascii_lowercase().as_str() {
        "list" if rest.is_empty() => Ok(MissionVerb::List),
        "launch" if !id.is_empty() => Ok(MissionVerb::Launch { config_id: id.to_string(), rest: extra.to_string() }),
        "show" if !id.is_empty() && extra.is_empty() => Ok(MissionVerb::Show { id: id.to_string() }),
        "list" => Err(format!("`/mission list` takes no arguments. {MISSION_USAGE}")),
        "launch" => Err(format!("`/mission launch` needs a config id; `/mission list` shows them. {MISSION_USAGE}")),
        "show" => Err(format!("`/mission show` takes exactly one mission id. {MISSION_USAGE}")),
        "" => Err(format!("`/mission` needs a verb. {MISSION_USAGE}")),
        other => Err(format!("`/mission {other}` is not a verb. {MISSION_USAGE}")),
    }
}

pub fn parse_invocation(text: &str) -> Option<PanelInvocation> {
    let (name, args) = parse_command(text)?;
    if name != MISSION_COMMAND {
        return Some(PanelInvocation::Refused(not_a_command_message()));
    }
    Some(match parse_mission_verb(&args) {
        Ok(verb) => PanelInvocation::Mission(verb),
        Err(reply) => PanelInvocation::Refused(reply),
    })
}

pub fn not_a_command_message() -> String {
    format!("darkmux acp doesn't recognize that as a command. {}", command_listing())
}

/// No didn't-recognize preamble: it follows an answer that names a command, where the refusal would contradict itself.
pub fn command_listing() -> String {
    format!("Available commands: `/{MISSION_COMMAND}`. {MISSION_USAGE}")
}

pub fn mission_list_text() -> String {
    match list_launchable() {
        Ok(configs) => render_mission_list(&configs),
        Err(refusal) => format!("No mission config can be launched right now.\n{refusal:#}"),
    }
}

pub fn render_mission_list(configs: &[LaunchableConfig]) -> String {
    if configs.is_empty() {
        return "No mission configs are launchable (built-ins and ~/.darkmux/mission-configs/ are both empty).".to_string();
    }
    let lines: Vec<String> = configs.iter().map(|c| format!("- `{}`: {}", c.id, c.summary)).collect();
    format!("Launchable mission configs (`/mission launch <config>`):\n{}", lines.join("\n"))
}

/// The mode bit: only a literal leading `/` is a command; slash-less text goes to the radio channel. Why: #1698.
pub fn parse_command(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    let without_slash = trimmed.strip_prefix('/')?;
    if without_slash.is_empty() {
        return None;
    }
    let mut parts = without_slash.splitn(2, char::is_whitespace);
    let name = parts.next()?.to_ascii_lowercase();
    let args = parts.next().unwrap_or("").trim().to_string();
    Some((name, args))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchRoute {
    Ephemeral,
    Launch,
}

pub struct LaunchPlan {
    pub config_id: String,
    pub config: MissionConfig,
    pub route: LaunchRoute,
    pub params: Vec<String>,
    pub note: Option<String>,
    pub raw_args: String,
}

impl LaunchPlan {
    /// The only way to prepare a launch, so the plan's own note is never lost.
    pub fn prepare(&self, cwd: &Path) -> Result<Prepared> {
        Ok(match prepare_launch(&self.config, self.params.clone(), cwd)? {
            Prepared::Ready(ready) => {
                let notes: Vec<String> = self.note.iter().cloned().chain(ready.note).collect();
                Prepared::Ready(PreparedLaunch { note: (!notes.is_empty()).then(|| notes.join(" ")), ..ready })
            }
            nothing => nothing,
        })
    }
}

fn is_declared_input(config: &MissionConfig, name: &str) -> bool {
    config.inputs.iter().any(|i| i.name == name)
}

/// Free text for a config with a coder is the coder's `task`. Why: #4007.
fn free_text_input_key(config: &MissionConfig) -> Option<&'static str> {
    if mission_config::takes_panel_args(config) {
        Some("args")
    } else if crate::mission_launch::reads_coder_task(config) && is_declared_input(config, "task") {
        Some("task")
    } else {
        None
    }
}

/// `Some` when the text is the coder's `task`: only that is kept as typed, and only it may span lines. Why: #4007.
fn verbatim_text_key(config: &MissionConfig) -> Option<&'static str> {
    free_text_input_key(config).filter(|key| *key == "task")
}

fn no_free_text_refusal(config: &MissionConfig, text: &str) -> String {
    let declared: Vec<&str> =
        config.inputs.iter().filter(|i| !i.is_launcher_supplied()).map(|i| i.name.as_str()).collect();
    if declared.is_empty() {
        return format!("`{}` takes no arguments, so `{text}` was not passed on. Run `/mission launch {}` on its own.", config.id, config.id);
    }
    format!(
        "`{}` takes no free text, so `{text}` was not passed on. Its inputs are {}: pass them as `name=value`.",
        config.id,
        declared.join(", ")
    )
}

fn split_inputs(config: &MissionConfig, rest: &str) -> Result<(Vec<String>, String)> {
    if verbatim_text_key(config).is_none() {
        return inputs_among_words(config, rest);
    }
    let (params, text) = inputs_then_text(config, rest)?;
    refuse_launcher_option(config, first_word(text))?;
    Ok((params, text.to_string()))
}

fn first_word(text: &str) -> &str {
    text.split(char::is_whitespace).next().unwrap_or_default()
}

/// The rule for `args` configs: an input anywhere is an input, and the other words are joined with a space.
fn inputs_among_words(config: &MissionConfig, rest: &str) -> Result<(Vec<String>, String)> {
    let (mut params, mut words) = (Vec::new(), Vec::new());
    let mut tail = rest.trim();
    while !tail.is_empty() {
        let after = match leading_input(config, tail)? {
            Some((param, after)) => {
                params.push(param);
                after
            }
            None => {
                let word = first_word(tail);
                words.push(word);
                &tail[word.len()..]
            }
        };
        tail = after.trim_start();
    }
    Ok((params, words.join(" ")))
}

/// From the first word that is not a declared `name=value`, everything is text, as typed. Why: #4007.
fn inputs_then_text<'a>(config: &MissionConfig, rest: &'a str) -> Result<(Vec<String>, &'a str)> {
    let mut params = Vec::new();
    let mut tail = rest.trim();
    while let Some((param, after)) = leading_input(config, tail)? {
        params.push(param);
        tail = after.trim_start();
    }
    Ok((params, tail))
}

/// As task text, `dry_run=true` would start a real launch. Why: #4007.
fn refuse_launcher_option(config: &MissionConfig, word: &str) -> Result<()> {
    let Some(flag) = launcher_option(word) else { return Ok(()) };
    bail!(
        "`{}` is a terminal option: the panel and radio do not take it, so `{id}` was not launched. In a terminal, run \
         `darkmux mission launch {id} ... {flag}`. If it is part of the task, put the task in quotes: `task=\"...\"`.",
        darkmux_types::user_files::escape_text_strict(word),
        id = config.id
    )
}

/// The `mission launch` flag a word stands for, as the CLI defines it: `--dry-run`, or `dry_run=true`.
fn launcher_option(word: &str) -> Option<String> {
    let name = word.split('=').next().unwrap_or_default();
    let long = match name.strip_prefix("--") {
        Some(long) => long.to_string(),
        None if word.contains('=') && crate::mission_launch::LAUNCHER_FLAGS.contains(&name) => name.replace('_', "-"),
        None => return None,
    };
    let cli = <crate::cli::Cli as clap::CommandFactory>::command();
    let launch = cli.find_subcommand("mission")?.find_subcommand("launch")?;
    let arg = launch.get_arguments().find(|arg| arg.get_long() == Some(long.as_str()))?;
    let value = arg.get_value_names().and_then(|names| names.first()).filter(|_| arg.get_action().takes_values());
    Some(value.map_or_else(|| format!("--{long}"), |value| format!("--{long} <{value}>")))
}

fn declared_name<'a>(config: &MissionConfig, word: &'a str) -> Option<&'a str> {
    word.split_once('=').map(|(name, _)| name).filter(|name| is_declared_input(config, name))
}

fn leading_input<'a>(config: &MissionConfig, tail: &'a str) -> Result<Option<(String, &'a str)>> {
    let word = first_word(tail);
    let Some(name) = declared_name(config, word) else { return Ok(None) };
    let value = &tail[name.len() + 1..];
    let (value, after) = match value.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        Some(quote) => quoted_value(config, name, quote, &value[1..])?,
        None => (word[name.len() + 1..].to_string(), &tail[word.len()..]),
    };
    Ok(Some((format!("{name}={value}"), after)))
}

/// A declared input's value may be quoted to hold spaces; quotes elsewhere are ordinary characters.
/// No escapes, so a backslash before the closing quote is refused rather than guessed at.
fn quoted_value<'a>(config: &MissionConfig, name: &str, quote: char, opened: &'a str) -> Result<(String, &'a str)> {
    let Some((inside, after)) = opened.split_once(quote) else {
        bail!("`{name}=` opens a {quote} quote that never closes, so `{}` was not launched. Close the quote after the value.", config.id);
    };
    if inside.ends_with('\\') {
        bail!("`{name}=` has a backslash before a {quote} quote, but there are no escapes: the quote closes the value there, so `{}` was not launched. Use the other kind of quote around a value that holds this one.", config.id);
    }
    let suffix = first_word(after);
    Ok((format!("{inside}{suffix}"), &after[suffix.len()..]))
}

/// The refusals quote the text on one line, so a newline in it cannot pass for darkmux's own words.
fn add_free_text(config: &MissionConfig, mut params: Vec<String>, text: &str) -> Result<Vec<String>> {
    if text.is_empty() {
        return Ok(params);
    }
    let shown = darkmux_types::user_files::escape_text_strict(text);
    let Some(key) = free_text_input_key(config) else {
        bail!("{}", no_free_text_refusal(config, &shown));
    };
    if supplies(&params, key) {
        bail!(
            "`{shown}` is outside `{key}=`, so `{}` was not launched. Put the whole value in quotes: `{key}=\"...\"`.",
            config.id
        );
    }
    params.push(format!("{key}={text}"));
    Ok(params)
}

/// Says which words of the text look like inputs and set none. Why: #4007.
fn kept_as_text_note(config: &MissionConfig, text: &str) -> Option<String> {
    let names: BTreeSet<&str> = text.split_whitespace().filter_map(|word| declared_name(config, word)).collect();
    let key = verbatim_text_key(config).filter(|_| !names.is_empty())?;
    let listed = names.iter().map(|name| format!("`{name}=`")).collect::<Vec<_>>().join(", ");
    Some(format!(
        "`{key}` keeps these as part of your text, so they set no input: {listed}. To set an input, put it before the text."
    ))
}

/// `Err` carries the refusal text: the CLI's own for an unknown config.
pub fn plan_launch(config_id: &str, rest: &str) -> Result<LaunchPlan> {
    let loaded = crate::mission_launch::resolve_config(config_id)?;
    let (inputs, text) = split_inputs(&loaded.config, rest)?;
    let params = add_free_text(&loaded.config, inputs, &text)?;
    refuse_control_chars(config_id, verbatim_text_key(&loaded.config), &params)?;
    let note = kept_as_text_note(&loaded.config, &text);
    let route = if is_procedural_only(&loaded.config) { LaunchRoute::Ephemeral } else { LaunchRoute::Launch };
    Ok(LaunchPlan { config_id: config_id.to_string(), config: loaded.config, route, params, note, raw_args: rest.to_string() })
}

/// Unicode category Cf, which `char::is_control` misses: bidi controls, zero-width characters, the BOM.
fn is_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061c}'
            | '\u{06dd}'
            | '\u{070f}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

fn is_refused_char(c: char, breaks_allowed: bool) -> bool {
    (c.is_control() || is_format_char(c)) && !(breaks_allowed && matches!(c, '\n' | '\t'))
}

/// A router's escape sequence would reach the terminal, and a bidi override would reorder the command to confirm. Why: #3923.
/// A task may span lines: every place that shows it for a decision escapes the line breaks. Why: #4007.
fn refuse_control_chars(config_id: &str, text_key: Option<&str>, params: &[String]) -> Result<()> {
    for param in params {
        let (name, value) = param.split_once('=').unwrap_or((param.as_str(), ""));
        let breaks_allowed = text_key == Some(name);
        if value.chars().any(|c| is_refused_char(c, breaks_allowed)) {
            bail!("the value for `{name}` holds a control character or an invisible formatting character, so `{config_id}` was not launched. Retype the input without it.");
        }
    }
    Ok(())
}

/// Holds the tempdir of any synthesized input until dropped.
pub struct PreparedLaunch {
    pub params: Vec<String>,
    pub note: Option<String>,
    synth: Option<SynthesizedInputs>,
}

impl PreparedLaunch {
    pub fn synthesized_keys(&self) -> Vec<&str> {
        let Some(synth) = &self.synth else { return Vec::new() };
        synth.params().iter().filter_map(|p| p.split_once('=').map(|(k, _)| k)).collect()
    }
}

pub enum Prepared {
    Ready(PreparedLaunch),
    Nothing(String),
}

/// The operator supplying any one of them means none is synthesized.
const SYNTHESIZED_INPUTS: [&str; 3] = ["diff_file", "workspace", "head_sha"];

fn supplies(params: &[String], key: &str) -> bool {
    params.iter().any(|p| p.split_once('=').is_some_and(|(k, _)| k == key))
}

fn prepare_launch(config: &MissionConfig, mut params: Vec<String>, cwd: &Path) -> Result<Prepared> {
    if SYNTHESIZED_INPUTS.iter().any(|key| supplies(&params, key)) {
        return Ok(Prepared::Ready(PreparedLaunch { params, note: None, synth: None }));
    }
    match synthesize_diff_launch_inputs(config, cwd)? {
        DiffLaunchInputs::NotNeeded => Ok(Prepared::Ready(PreparedLaunch { params, note: None, synth: None })),
        DiffLaunchInputs::Nothing(msg) => Ok(Prepared::Nothing(msg)),
        DiffLaunchInputs::Ready(synth) => {
            params.extend(synth.params().iter().cloned());
            let note = synth.excluded_note.clone();
            Ok(Prepared::Ready(PreparedLaunch { params, note, synth: Some(synth) }))
        }
    }
}

/// Keyed on a required `diff_file`, never the config id, so a renamed copy still works. Why: #2310.
/// The diff is committed work only: the planner reads a materialized tree, which cannot hold uncommitted changes.
pub enum DiffLaunchInputs {
    NotNeeded,
    Nothing(String),
    Ready(SynthesizedInputs),
}

/// The tempdir is removed on `Drop`, on every exit path, a cancelled subprocess included.
pub struct SynthesizedInputs {
    params: Vec<String>,
    dir: std::path::PathBuf,
    /// Surfaced so the operator is never told a review covered work it could not read.
    pub excluded_note: Option<String>,
}

impl SynthesizedInputs {
    pub fn params(&self) -> &[String] {
        &self.params
    }
}

impl Drop for SynthesizedInputs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const DIFF_FILE_KEY: &str = "diff_file";
const WORKSPACE_KEY: &str = "workspace";
pub const SYNTHESIZED_FILE_KEYS: [&str; 2] = [DIFF_FILE_KEY, WORKSPACE_KEY];

/// Hardened host git: an earlier run may have written this checkout's `.git`. Why: #3457.
fn git_out(cwd: &Path, args: &[&str]) -> Option<String> {
    darkmux_types::host_git::HostGit::trusted(cwd).stdout(args)
}

pub fn synthesize_diff_launch_inputs(config: &MissionConfig, cwd: &Path) -> Result<DiffLaunchInputs> {
    let needs_diff = config
        .inputs
        .iter()
        .any(|i| i.name == "diff_file" && i.is_required_of_operator());
    if !needs_diff {
        return Ok(DiffLaunchInputs::NotNeeded);
    }
    let head = git_out(cwd, &["rev-parse", "HEAD"]).ok_or_else(|| {
        anyhow::anyhow!(
            "`{}` needs a diff, and {} is not a git repository with a commit to review",
            config.id,
            cwd.display()
        )
    })?;
    // Base candidates in order: the remote default, a local `main`/`master`, `init.defaultBranch`, then `HEAD~1`. Why: #2404.
    let mut fallback_to_last_commit = false;
    let default_branch_candidate = git_out(cwd, &["config", "init.defaultBranch"]);
    let mut candidates: Vec<String> =
        vec!["origin/HEAD".into(), "origin/main".into(), "origin/master".into(), "main".into(), "master".into()];
    if let Some(b) = &default_branch_candidate {
        if !b.trim().is_empty() {
            candidates.push(b.trim().to_string());
        }
    }
    let base = candidates
        .iter()
        .find_map(|r| git_out(cwd, &["merge-base", "HEAD", r]))
        // Rejects a merge-base equal to HEAD (running on the base branch), so the panel reviews the last commit instead of nothing.
        .filter(|b| b != &head)
        .or_else(|| {
            let h1 = git_out(cwd, &["rev-parse", "HEAD~1"]);
            if h1.is_some() {
                fallback_to_last_commit = true;
            }
            h1
        })
        .unwrap_or_else(|| head.clone());
    let diff = if base == head {
        String::new()
    } else {
        git_out(cwd, &["diff", &format!("{base}..{head}")]).unwrap_or_default()
    };
    if diff.trim().is_empty() {
        return Ok(DiffLaunchInputs::Nothing(format!(
            "Nothing committed to review in {} (no changes between {} and HEAD).",
            cwd.display(),
            &base[..base.len().min(12)]
        )));
    }

    let dir = std::env::temp_dir().join(format!(
        "darkmux-{}-{}-review",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating the synthesized-input dir {}", dir.display()))?;
    // Built before the writes, so an error on either still drops the guard and removes the directory.
    let mut synthesized = SynthesizedInputs { params: Vec::new(), dir: dir.clone(), excluded_note: None };

    let diff_path = dir.join("review.diff");
    std::fs::write(&diff_path, &diff)
        .with_context(|| format!("writing the synthesized diff {}", diff_path.display()))?;

    // One `path` source at this checkout, pinned to the diff's head: the same shape an operator writes by hand.
    let name = cwd.file_name().and_then(|s| s.to_str()).unwrap_or("workspace").to_string();
    let spec_path = dir.join("workspace.json");
    let spec = serde_json::json!({
        "name": name,
        "sources": [{ "id": name, "path": cwd.to_string_lossy(), "ref": head }],
    });
    std::fs::write(&spec_path, serde_json::to_vec_pretty(&spec)?)
        .with_context(|| format!("writing the synthesized workspace spec {}", spec_path.display()))?;

    // Only the inputs the config declares: a launch refuses an undeclared one.
    synthesized.params = [
        format!("{DIFF_FILE_KEY}={}", diff_path.display()),
        format!("{WORKSPACE_KEY}={}", spec_path.display()),
        format!("head_sha={head}"),
    ]
    .into_iter()
    .filter(|p| p.split_once('=').is_some_and(|(k, _)| is_declared_input(config, k)))
    .collect();
    let mut notes: Vec<String> = Vec::new();
    if fallback_to_last_commit {
        notes.push("no base branch found; reviewing only the last commit.".to_string());
    }
    notes.extend(uncommitted_note(cwd, &head));
    if !notes.is_empty() {
        synthesized.excluded_note = Some(notes.join(" "));
    }
    Ok(DiffLaunchInputs::Ready(synthesized))
}

/// Hardened helper: every filter driver the checkout's own config defines runs empty, since a run may have written it. Why: #3457.
fn uncommitted_note(cwd: &Path, head: &str) -> Option<String> {
    let Some(dirty) = darkmux_types::host_git::HostGit::trusted(cwd).stdout(&["status", "--porcelain"]) else {
        return Some("could not check this tree for uncommitted changes.".to_string());
    };
    if dirty.trim().is_empty() {
        return None;
    }
    let n = dirty.lines().count();
    Some(format!(
        "{n} uncommitted change{} in this tree {} NOT part of this review — it reads the \
         committed tree at {}.",
        if n == 1 { "" } else { "s" },
        if n == 1 { "is" } else { "are" },
        &head[..head.len().min(12)]
    ))
}

/// A declared-kind test, not a runtime guarantee: a shell step could still dispatch a model.
/// An unknown kind routes to `Launch`; a config with zero steps is not ephemeral. Why: #1684.
pub fn is_procedural_only(config: &MissionConfig) -> bool {
    let mut saw_step = false;
    for phase in &config.phases {
        for task in &phase.tasks {
            for step in &task.steps {
                saw_step = true;
                if !step.kind.starts_with("procedural.") {
                    return false;
                }
            }
        }
    }
    saw_step
}

/// No mission instance minted; steps still emit flow records. Blocking, so the caller runs it on `spawn_blocking`.
/// A `None` gate still fails closed: a gated step with no handler refuses itself. Why: #1684.
pub fn run_ephemeral(
    config: &MissionConfig,
    params: &[String],
    cwd: &Path,
    gate: Option<&mut crate::crew::gate::GateHandler<'_>>,
) -> Result<EphemeralOutcome> {
    // The allowlist gate runs first, so a blocked config never executes a single step. Why: #1685.
    if let Some(reason) = mission_config::check_cmd(config) {
        return Ok(EphemeralOutcome { text: format!("darkmux: command failed:\n\n{reason}"), success: false });
    }

    // The inputs resolve through the function `mission launch` calls, so a
    // missing required input is refused with the CLI's own text.
    let inputs = match crate::mission_launch::resolve_inputs(config, None, params) {
        Ok(resolved) => resolved.collected,
        Err(e) => return Ok(EphemeralOutcome { text: format!("darkmux: command failed:\n\n{e:#}"), success: false }),
    };
    let args = inputs.get("args").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut config = config.clone();
    mission_config::inject_panel_args_task_if_referenced(&mut config, &args);

    // The same `validate` pass `mission launch` runs: a zero-step task would otherwise wedge. Why: #1684.
    let errors: Vec<_> = config
        .validate_with(&crate::mission_launch::kind_catalog()?)
        .into_iter()
        .filter(|f| f.severity == mission_config::FindingSeverity::Error)
        .collect();
    if !errors.is_empty() {
        let msg = errors.iter().map(|f| f.to_string()).collect::<Vec<_>>().join("\n");
        anyhow::bail!("panel command config \"{}\" failed validation:\n{msg}", config.id);
    }

    let launch_params = LaunchParams { input_values: inputs, ..Default::default() };
    let (ordered_tasks, mut steps, interpret_warnings) =
        mission_config::interpret(&config, &launch_params).context("interpreting panel command graph")?;

    apply_default_cwd(&mut steps, cwd);

    let tasks: BTreeMap<String, Task> = ordered_tasks.iter().map(|t| (t.id.clone(), t.clone())).collect();
    let registry = StepKindRegistry::with_builtins();
    let facts = crate::crew::concurrent_dispatch::standing_facts(None);
    let est = FixedEstimator::default();

    // A per-invocation run, so two concurrent runs of one config stay apart in the viewer; no instance is minted. Why: #1684.
    let correlation = RunId::mission(mint_ephemeral_correlation_id(&config.id))?;

    // The run bookend `mission launch` opens: a panel run that hung would otherwise have no liveness signal. Why: #1877.
    let mut run_sink = |record: crate::flow::FlowRecord| {
        let _ = crate::flow::record(record);
    };
    let config_id_for_abort = config.id.clone();
    let correlation_for_abort = correlation.clone();
    // Drop writes `run.error` for an exit this function does not close explicitly (a panic).
    let mut bookend = crate::flow::BookendGuard::new(&mut run_sink, move |_id, _kind| {
        crate::mission_launch::run_bookend_record(
            crate::flow::Edge::Error,
            &config_id_for_abort,
            &correlation_for_abort,
            RunPayload::failed("ephemeral panel run terminated before completion (early return or panic)"),
        )
    });
    bookend.open(
        "run",
        "run",
        crate::mission_launch::run_bookend_record(crate::flow::Edge::Start, &config.id, &correlation, RunPayload::default()),
    );

    // `None` for the whole run when no gated step runs, so the audit records no gate rather than a made-up answer. Why: #1685.
    let gate_confirmed: std::rc::Rc<std::cell::Cell<Option<bool>>> =
        std::rc::Rc::new(std::cell::Cell::new(None));
    type BoxedGateHandler<'a> = Box<dyn FnMut(&Step, &BTreeMap<String, String>) -> crate::crew::gate::GateDecision + 'a>;
    let mut instrumented_gate: Option<BoxedGateHandler<'_>> = gate.map(|handler| {
        let flag = gate_confirmed.clone();
        Box::new(move |step: &Step, facts: &BTreeMap<String, String>| {
            let decision = handler(step, facts);
            flag.set(Some(matches!(decision, crate::crew::gate::GateDecision::Approved)));
            decision
        }) as BoxedGateHandler<'_>
    });

    let scheduler_result = crate::crew::scheduler::run_step_graph(
        &correlation,
        &mut steps,
        &tasks,
        &registry,
        &facts,
        &est,
        &crate::crew::concurrent_dispatch::lms_host_factory,
        // Every record already carries this run (`correlation`): the
        // scheduler and every step kind mint their sessions in it.
        &mut |record| {
            let _ = crate::flow::record(record);
        },
        &mut |_step: &Step| {
            // A no-op: ephemeral runs mint no mission instance to persist into.
        },
        instrumented_gate.as_deref_mut(),
        None,
        &[],
    );

    // Explicit close on every known exit; the guard's `Drop` covers only a panic. Why: #1877.
    let report = match scheduler_result {
        Ok(report) => report,
        Err(e) => {
            bookend.close(
                "run",
                crate::mission_launch::run_bookend_record(
                    crate::flow::Edge::Error,
                    &config.id,
                    &correlation,
                    RunPayload::failed(e.to_string()),
                ),
            );
            return Err(e.context("running panel command graph"));
        }
    };

    let outcome = match render_ephemeral_result(&ordered_tasks, &steps, &report, &interpret_warnings) {
        Ok(outcome) => outcome,
        Err(e) => {
            bookend.close(
                "run",
                crate::mission_launch::run_bookend_record(
                    crate::flow::Edge::Error,
                    &config.id,
                    &correlation,
                    RunPayload::failed(e.to_string()),
                ),
            );
            return Err(e);
        }
    };

    bookend.close(
        "run",
        crate::mission_launch::run_bookend_record(
            if outcome.success { crate::flow::Edge::Complete } else { crate::flow::Edge::Error },
            &config.id,
            &correlation,
            RunPayload::ended(outcome.success),
        ),
    );

    // One audit record per executed gated command, whatever the outcome; a config with no `cmd` emits none. Why: #1685.
    if let Some(verb) = config.cmd.as_deref() {
        emit_cmd_audit(verb, &args, cwd, gate_confirmed.get(), outcome.success, &correlation);
    }

    Ok(outcome)
}

/// Shared with `mission launch`, so a terminal `pr-merge` is audited too. Why: #1685.
/// `pr` is best-effort: the first token of the raw args, verbatim.
pub(crate) fn emit_cmd_audit(verb: &str, args: &str, cwd: &Path, gate_confirmed: Option<bool>, success: bool, run: &RunId) {
    let pr = args.split_whitespace().next().map(str::to_string);
    let handle = match &pr {
        Some(pr) => format!("{verb} {pr}"),
        None => verb.to_string(),
    };
    let record = crate::flow::FlowRecord {
        tier: crate::flow::Tier::Operator,
        source: Some(darkmux_flow::FlowSource::CmdGateAudit),
        ..crate::flow::FlowRecord::for_session_with(
            &SessionId::run(run.clone()),
            if success { crate::flow::Level::Info } else { crate::flow::Level::Warn },
            crate::flow::Category::Audit,
            crate::flow::Stage::Review,
            darkmux_flow::Payload::GhVerbExecuted(GhVerbExecutedPayload {
                verb: verb.to_string(),
                pr,
                worktree: cwd.to_string_lossy().into_owned(),
                confirmed: gate_confirmed,
                success,
            }),
            handle,
        )
    };
    let _ = crate::flow::record(record);
}

/// A nanosecond timestamp plus an in-process counter: unique for concurrent prompts in one process.
fn mint_ephemeral_correlation_id(config_id: &str) -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("acp-ephemeral-{config_id}-{nanos}-{n}")
}

/// Either `cwd` or `workdir` counts as the step's own directory: injecting over `workdir` pointed its tool at the panel's repository. Why: #2532.
fn apply_default_cwd(steps: &mut BTreeMap<String, Step>, cwd: &Path) {
    let cwd_str = cwd.to_string_lossy().to_string();
    for step in steps.values_mut() {
        if step.kind != "procedural.shell" {
            continue;
        }
        // An authored key counts even when empty: the resolver names that defect, and substituting would hide it.
        if darkmux_crew::step_config::shell_names_a_directory(&step.config) {
            continue;
        }
        match &mut step.config {
            serde_json::Value::Object(map) => {
                map.insert("cwd".to_string(), serde_json::Value::String(cwd_str.clone()));
            }
            serde_json::Value::Null => {
                let mut map = serde_json::Map::new();
                map.insert("cwd".to_string(), serde_json::Value::String(cwd_str.clone()));
                step.config = serde_json::Value::Object(map);
            }
            _ => {}
        }
    }
}

/// `success` is typed from scheduler state, never sniffed from the rendered text. Why: #1698.
#[derive(Debug)]
pub struct EphemeralOutcome {
    pub text: String,
    pub success: bool,
}

/// `ordered_tasks` must be in document order: a map's key order cannot substitute.
/// `success` is false when a side branch errored, even if the terminal step completed. Why: #1695, #1698.
fn render_ephemeral_result(
    ordered_tasks: &[Task],
    steps: &BTreeMap<String, Step>,
    report: &SchedulerReport,
    interpret_warnings: &[String],
) -> Result<EphemeralOutcome> {
    let referenced: BTreeSet<&str> = ordered_tasks
        .iter()
        .flat_map(|t| t.depends_on.iter().chain(t.reads.iter()))
        .map(|s| s.as_str())
        .collect();
    // Every sink is named; only the last in document order is the final message. Why: #1684.
    let sinks: Vec<&Task> = ordered_tasks.iter().filter(|t| !referenced.contains(t.id.as_str())).collect();
    let sink = sinks
        .last()
        .ok_or_else(|| anyhow::anyhow!("panel command graph has no terminal (sink) task"))?;
    let last_step_id = sink
        .step_ids
        .last()
        .ok_or_else(|| anyhow::anyhow!("panel command graph's terminal task `{}` has no steps", sink.id))?;
    let terminal = steps
        .get(last_step_id)
        .ok_or_else(|| anyhow::anyhow!("panel command graph's terminal step `{last_step_id}` vanished"))?;

    let output = terminal.output.clone().unwrap_or_default();
    if terminal.ended_as_failure() {
        return Ok(EphemeralOutcome {
            text: format!("darkmux: command failed:\n\n{output}"),
            success: false,
        });
    }
    if terminal.status != NodeStatus::Complete {
        // The terminal task never completed: name what errored rather than return an empty message.
        return Ok(EphemeralOutcome {
            text: format!(
                "darkmux: command did not reach its final step (status: {:?}) — step(s) errored: {}",
                terminal.status,
                if report.errored.is_empty() { "(none recorded)".to_string() } else { report.errored.join(", ") }
            ),
            success: false,
        });
    }

    // `report.errored` is scheduler-wide: a failed side branch flips `success`, even with a clean terminal step. Why: #1698.
    let mut warnings: Vec<String> = interpret_warnings.to_vec();
    let mut success = true;
    if !report.errored.is_empty() {
        warnings.push(format!("step(s) errored elsewhere in the graph: {}", report.errored.join(", ")));
        success = false;
    }
    if sinks.len() > 1 {
        let other_ids: Vec<&str> = sinks[..sinks.len() - 1].iter().map(|t| t.id.as_str()).collect();
        warnings.push(format!(
            "graph has {} terminal branches; only `{}`'s output is shown (also ran: {})",
            sinks.len(),
            sink.id,
            other_ids.join(", ")
        ));
    }
    if warnings.is_empty() {
        return Ok(EphemeralOutcome { text: output, success });
    }
    Ok(EphemeralOutcome {
        text: format!("{output}\n\n---\n⚠ {}", warnings.join("\n⚠ ")),
        success,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::crew::mission_config::{MissionInput, PhaseConfig, StepConfig, TaskConfig, PANEL_ARGS_TASK_ID};
    use std::collections::BTreeMap as Map;

    fn step(id: &str, kind: &str, config: serde_json::Value) -> StepConfig {
        StepConfig { id: id.to_string(), kind: kind.to_string(), config, gate: None, enabled: None, extras: Map::new() }
    }

    fn gated_step(id: &str, kind: &str, config: serde_json::Value, gate: &str) -> StepConfig {
        StepConfig { gate: Some(gate.to_string()), ..step(id, kind, config) }
    }

    fn task(id: &str, depends_on: &[&str], reads: &[&str], steps: Vec<StepConfig>) -> TaskConfig {
        TaskConfig {
            enabled: None,
            excludes: Vec::new(),
            id: id.to_string(),
            description: None,
            display_name: None,
            depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
            reads: reads.iter().map(|s| s.to_string()).collect(),
            role_id: None,
            run_on: None,
            steps,
            grow: None,
            extras: Map::new(),
        }
    }

    fn phase(id: &str, tasks: Vec<TaskConfig>) -> PhaseConfig {
        PhaseConfig { id: id.to_string(), description: None, display_name: None, tasks, enabled: None, extras: Map::new() }
    }

    fn config(id: &str, phases: Vec<PhaseConfig>) -> MissionConfig {
        MissionConfig {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            schema_version: None,
            inputs: Vec::new(),
            phases,
            cmd: None,
            outcome_from: None,
            source_input: None,
            ticket: None,
            extras: Map::new(),
        }
    }


    /// Why: #2532.
    #[test]
    fn apply_default_cwd_leaves_a_step_authored_workdir_alone() {
        let panel_dir = tempfile::tempdir().unwrap();
        let authored_dir = tempfile::tempdir().unwrap();

        let mut steps: BTreeMap<String, Step> = serde_json::from_value(serde_json::json!({
            "authored": {
                "id": "authored", "task_id": "t", "kind": "procedural.shell",
                "config": {"command": "pwd", "workdir": authored_dir.path().to_str().unwrap()},
            },
            "bare": {
                "id": "bare", "task_id": "t", "kind": "procedural.shell",
                "config": {"command": "pwd"},
            },
        }))
        .unwrap();

        apply_default_cwd(&mut steps, panel_dir.path());

        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "t", "phase_id": "p", "description": "", "step_ids": ["authored", "bare"],
        }))
        .unwrap();
        let registry = StepKindRegistry::with_builtins();
        let kind = registry.get("procedural.shell").unwrap();

        let ran_in = |id: &str| {
            let out = kind.run(&steps[id], &task, &BTreeMap::new(), &crate::crew::step_kinds::StepRunCtx::solo(crate::test_run())).unwrap();
            std::fs::canonicalize(out.output.trim()).unwrap()
        };
        // The behavioral claim first, so the mutation reds on where the command ran.
        assert_eq!(
            ran_in("authored"),
            std::fs::canonicalize(authored_dir.path()).unwrap(),
            "the authored `workdir` is where the command runs"
        );
        assert_eq!(
            ran_in("bare"),
            std::fs::canonicalize(panel_dir.path()).unwrap(),
            "and a step naming NO directory still gets the panel session's — the property pr-flow.html sells"
        );
        assert!(
            steps["authored"].config.get("cwd").is_none(),
            "a step that already names its own working directory must not be injected into"
        );
    }


    #[test]
    fn parse_command_strips_slash_and_splits_name_from_args() {
        assert_eq!(parse_command("/pr-view 42"), Some(("pr-view".to_string(), "42".to_string())));
        assert_eq!(parse_command("/review"), Some(("review".to_string(), String::new())));
        assert_eq!(parse_command("   "), None);
        assert_eq!(parse_command(""), None);
    }

    /// Why: #1698.
    #[test]
    fn parse_command_retires_bare_word_invocation() {
        assert_eq!(parse_command("pr-view 42"), None);
        assert_eq!(parse_command("review"), None);
        assert_eq!(
            parse_command("review this with me when you have a sec"),
            None,
            "the exact sentence this retirement's own live investigation confirmed \
             mis-fired under the pre-fix slash-optional parser"
        );
    }


    #[test]
    fn a_config_with_only_procedural_steps_is_ephemeral() {
        let cfg = config(
            "echo-test",
            vec![phase(
                "p1",
                vec![task("t1", &[], &[], vec![step("s1", "procedural.shell", serde_json::json!({"command": "echo hi"}))])],
            )],
        );
        assert!(is_procedural_only(&cfg));
    }

    #[test]
    fn a_config_with_a_dispatch_step_is_not_ephemeral() {
        // Asserts only the routing decision; never dispatches a model.
        let cfg = config(
            "coder-verb",
            vec![phase(
                "p1",
                vec![
                    task("t1", &[], &[], vec![step("s1", "procedural.shell", serde_json::json!({"command": "echo hi"}))]),
                    task("t2", &["t1"], &[], vec![step("s2", "dispatch.internal", serde_json::Value::Null)]),
                ],
            )],
        );
        assert!(!is_procedural_only(&cfg), "a graph with any dispatch.* step must not be ephemeral");
    }

    #[test]
    fn a_config_with_zero_steps_is_not_ephemeral() {
        let cfg = config("freeform", vec![phase("p1", vec![])]);
        assert!(!is_procedural_only(&cfg));
    }


    #[test]
    fn parse_mission_verb_reads_each_verb_and_keeps_id_case() {
        assert_eq!(parse_mission_verb("list"), Ok(MissionVerb::List));
        assert_eq!(parse_mission_verb("  LIST  "), Ok(MissionVerb::List), "the verb word is case-insensitive");
        assert_eq!(
            parse_mission_verb("launch Pr-View 42 head=abc"),
            Ok(MissionVerb::Launch { config_id: "Pr-View".to_string(), rest: "42 head=abc".to_string() }),
            "a config id keeps its case; everything after it is the raw rest"
        );
        assert_eq!(
            parse_mission_verb("launch review"),
            Ok(MissionVerb::Launch { config_id: "review".to_string(), rest: String::new() })
        );
        assert_eq!(parse_mission_verb("show m-1"), Ok(MissionVerb::Show { id: "m-1".to_string() }));
    }

    #[test]
    fn parse_mission_verb_refuses_malformed_input_naming_the_usage() {
        for bad in ["", "launch", "show", "show a b", "list extra", "finalize m-1", "abort"] {
            let reply = parse_mission_verb(bad).expect_err(bad);
            assert!(reply.contains("/mission launch <config>"), "`{bad}` must name the usage: {reply}");
        }
    }

    #[test]
    fn parse_invocation_accepts_only_the_mission_command() {
        assert_eq!(parse_invocation("/mission list"), Some(PanelInvocation::Mission(MissionVerb::List)));
        assert_eq!(parse_invocation("/MISSION list"), Some(PanelInvocation::Mission(MissionVerb::List)));
        assert_eq!(parse_invocation("   "), None);
        assert_eq!(parse_invocation("/"), None);
        assert_eq!(parse_invocation("mission list"), None, "no slash is never a command");
    }

    #[test]
    fn a_retired_per_config_command_is_refused_naming_mission_launch() {
        match parse_invocation("/review") {
            Some(PanelInvocation::Refused(reply)) => {
                assert!(reply.contains("/mission launch <config>"), "{reply}");
                assert!(reply.contains("`/mission`"), "{reply}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }


    fn map_launch_args(config: &MissionConfig, rest: &str) -> Result<Vec<String>> {
        let (inputs, text) = split_inputs(config, rest)?;
        add_free_text(config, inputs, &text)
    }

    fn input(name: &str) -> MissionInput {
        MissionInput { name: name.to_string(), description: None, required: Some(false), default: None, ignored: None, ignored_reason: None, whole_number: None, extras: Map::new() }
    }

    fn config_with(inputs: &[&str], reads_args: bool) -> MissionConfig {
        let reads: &[&str] = if reads_args { &[PANEL_ARGS_TASK_ID] } else { &[] };
        let mut cfg = config(
            "mapped",
            vec![phase("p1", vec![task("t1", &[], reads, vec![step("s1", "procedural.noop", serde_json::Value::Null)])])],
        );
        cfg.inputs = inputs.iter().map(|n| input(n)).collect();
        cfg
    }

    #[test]
    fn a_declared_name_value_token_becomes_a_param_and_the_rest_is_free_text() {
        let cfg = config_with(&["rules"], true);
        assert_eq!(
            map_launch_args(&cfg, "rules=a,b 42 --squash").unwrap(),
            vec!["rules=a,b".to_string(), "args=42 --squash".to_string()]
        );
    }

    #[test]
    fn a_quoted_declared_value_may_hold_spaces_and_loses_its_quotes() {
        let cfg = config_with(&["test_command", "rules"], true);
        assert_eq!(
            map_launch_args(&cfg, r#"test_command="cargo test -p x" rules='a b' 42"#).unwrap(),
            vec!["test_command=cargo test -p x".to_string(), "rules=a b".to_string(), "args=42".to_string()]
        );
        // The value itself may hold the other quote, and text may follow the close.
        assert_eq!(
            map_launch_args(&cfg, r#"test_command="echo 'hi there'"x"#).unwrap(),
            vec!["test_command=echo 'hi there'x".to_string()]
        );
    }

    #[test]
    fn an_unclosed_quote_on_a_declared_value_is_refused_naming_it() {
        let cfg = config_with(&["test_command"], true);
        let err = map_launch_args(&cfg, r#"test_command="cargo test"#).unwrap_err().to_string();
        assert!(err.contains("`test_command=`") && err.contains("never closes"), "{err}");
    }

    #[test]
    fn a_backslash_before_a_quote_in_a_quoted_value_is_refused_naming_the_input() {
        let cfg = config_with(&["name"], true);
        let err = map_launch_args(&cfg, r#"name="say \"hi\" now""#).unwrap_err().to_string();
        assert!(err.contains("`name=`") && err.contains("no escapes"), "{err}");
        // The inverse: a backslash elsewhere in the value is ordinary text.
        assert_eq!(map_launch_args(&cfg, r#"name="a\b c""#).unwrap(), vec![r"name=a\b c".to_string()]);
    }

    #[test]
    #[serial_test::serial]
    fn a_control_character_in_a_planned_input_is_refused_naming_it() {
        let err = plan_launch("review", "rules=a\u{1b}[31mb").err().expect("refused").to_string();
        assert!(err.contains("`rules`") && err.contains("control character"), "{err}");
        // The inverse: a plain value plans.
        assert!(plan_launch("review", "rules=a,b").is_ok());
    }

    #[test]
    #[serial_test::serial]
    fn a_format_character_in_a_planned_input_is_refused_naming_it() {
        for (label, ch) in [("bidi override", '\u{202e}'), ("zero-width space", '\u{200b}'), ("BOM", '\u{feff}')] {
            let err = plan_launch("review", &format!("rules=a{ch}b")).err().unwrap_or_else(|| panic!("{label} accepted")).to_string();
            assert!(err.contains("`rules`") && err.contains("control character"), "{label}: {err}");
        }
        // The inverse: ordinary non-ASCII text plans.
        assert!(plan_launch("review", "rules=caf\u{e9},\u{65e5}\u{672c}").is_ok());
    }

    #[test]
    fn quotes_in_free_text_or_an_undeclared_value_are_left_alone() {
        let cfg = config_with(&["rules"], true);
        assert_eq!(map_launch_args(&cfg, "fix don't crash").unwrap(), vec!["args=fix don't crash".to_string()]);
        assert_eq!(map_launch_args(&cfg, r#"title="a b""#).unwrap(), vec![r#"args=title="a b""#.to_string()]);
    }

    #[test]
    fn an_undeclared_name_value_token_is_free_text_not_a_param() {
        // A token with `=` is a param only when the config declares that input.
        let cfg = config_with(&["rules"], true);
        assert_eq!(map_launch_args(&cfg, "title=x").unwrap(), vec!["args=title=x".to_string()]);
    }

    #[test]
    fn free_text_for_a_config_that_reads_no_args_is_refused_naming_its_inputs() {
        let cfg = config_with(&["rules", "draws"], false);
        let err = map_launch_args(&cfg, "please look closely").unwrap_err().to_string();
        assert!(err.contains("takes no free text"), "{err}");
        assert!(err.contains("rules, draws"), "the refusal names the declared inputs: {err}");
        let bare = config_with(&[], false);
        assert!(map_launch_args(&bare, "x").unwrap_err().to_string().contains("takes no arguments"));
    }

    #[test]
    fn the_refusal_does_not_offer_an_input_the_launcher_fills() {
        let cfg = config_with(&["mission_id", "rules"], false);
        let err = map_launch_args(&cfg, "please look").unwrap_err().to_string();
        assert!(err.contains("rules"), "{err}");
        assert!(!err.contains("mission_id"), "the launcher overwrites mission_id: {err}");
        // Only launcher-supplied inputs declared: nothing left to offer.
        let only = config_with(&["mission_id"], false);
        let err = map_launch_args(&only, "x").unwrap_err().to_string();
        assert!(err.contains("takes no arguments"), "{err}");
    }

    #[test]
    fn declared_params_alone_need_no_args_reader() {
        let cfg = config_with(&["rules"], false);
        assert_eq!(map_launch_args(&cfg, "rules=a").unwrap(), vec!["rules=a".to_string()]);
        assert!(map_launch_args(&cfg, "").unwrap().is_empty());
    }

    fn coder_phase_config() -> MissionConfig {
        serde_json::from_str(include_str!("../templates/builtin/mission-configs/coder-phase.json")).unwrap()
    }

    #[test]
    fn free_text_for_a_coder_config_becomes_its_task() {
        let cfg = coder_phase_config();
        assert_eq!(
            map_launch_args(&cfg, "fix the failing test in src/lib.rs").unwrap(),
            vec!["task=fix the failing test in src/lib.rs".to_string()]
        );
        assert_eq!(
            map_launch_args(&cfg, r#"workdir=/tmp/wt task="fix the test""#).unwrap(),
            vec!["workdir=/tmp/wt".to_string(), "task=fix the test".to_string()]
        );
    }

    #[test]
    fn words_left_over_after_task_are_refused_saying_to_quote_the_value() {
        for text in ["task=fix the parser", r#"task="fix" the parser"#] {
            let err = map_launch_args(&coder_phase_config(), text).unwrap_err().to_string();
            assert!(err.contains("`the parser` is outside `task=`"), "{err}");
            assert!(err.contains("quotes"), "names the fix: {err}");
            assert!(!err.contains("takes no free text"), "it does take free text: {err}");
        }
    }

    fn assert_mapped(cfg: &MissionConfig, typed: &str, expected: &[&str]) {
        assert_eq!(map_launch_args(cfg, typed).unwrap(), expected, "{typed:?}");
    }

    #[test]
    fn a_declared_input_inside_the_text_stays_in_the_text() {
        let cfg = coder_phase_config();
        assert_mapped(&cfg, "make sure role=admin users can log in", &["task=make sure role=admin users can log in"]);
        assert_mapped(
            &cfg,
            "role=coder make sure role=admin users can log in",
            &["role=coder", "task=make sure role=admin users can log in"],
        );
        assert_mapped(&cfg, "fix the parser task=x", &["task=fix the parser task=x"]);
    }

    #[test]
    fn text_starting_with_an_undeclared_name_value_is_all_text() {
        assert_mapped(&coder_phase_config(), "foo=bar role=admin is ignored", &["task=foo=bar role=admin is ignored"]);
    }

    #[test]
    fn free_text_keeps_its_spacing_and_lines_after_a_quoted_input() {
        assert_mapped(
            &coder_phase_config(),
            "workdir=\"/tmp/my wt\"\n  branch=b Fix this:\n\n\tif  a:\n\t\tb = 'x\n",
            &["workdir=/tmp/my wt", "branch=b", "task=Fix this:\n\n\tif  a:\n\t\tb = 'x"],
        );
    }

    #[test]
    #[serial_test::serial]
    fn only_the_task_may_hold_newlines_and_tabs() {
        for typed in ["fix a\n\tand b", "task=\"fix a\n\tand b\""] {
            assert_eq!(plan_launch("coder-phase", typed).expect(typed).params, ["task=fix a\n\tand b"]);
        }
        for (typed, input) in [
            ("branch=\"a\nb\" fix it", "`branch`"),
            ("fix \u{1b}[31mit", "`task`"),
            ("fix it\rnow", "`task`"),
            ("fix \u{202e}it", "`task`"),
        ] {
            let err = plan_launch("coder-phase", typed).err().expect(typed).to_string();
            assert!(err.contains(input) && err.contains("control character"), "{typed:?}: {err}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_plan_notes_the_inputs_kept_as_text_and_only_those() {
        let note = |typed: &str| plan_launch("coder-phase", typed).expect(typed).note;
        let kept = note("role=coder let role=admin in, then role=x and base=y").expect("noted");
        assert!(kept.starts_with("`task` keeps these as part of your text") && kept.contains(": `base=`, `role=`. To set"), "{kept}");
        for typed in ["role=coder let admins in", "foo=bar is text", "task=\"let role=admin in\"", ""] {
            assert_eq!(note(typed), None, "{typed:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn preparing_a_plan_keeps_its_note_beside_the_diff_note() {
        let repo = temp_repo(2);
        let mut plan = plan_launch("review", "").expect("planned");
        let diff_note = ready(plan.prepare(repo.path()).unwrap()).note.expect("one commit to review");
        plan.note = Some("kept.".to_string());
        assert_eq!(ready(plan.prepare(repo.path()).unwrap()).note, Some(format!("kept. {diff_note}")));
    }

    #[test]
    fn a_refusal_quotes_the_text_on_one_line() {
        let refused = map_launch_args(&config_with(&["rules"], false), "look\n\u{1b}[2Jdone").unwrap_err().to_string();
        assert!(refused.contains("`look \\u{1b}[2Jdone` was not passed on"), "{refused:?}");
        let outside = map_launch_args(&coder_phase_config(), "task=fix a\nand b").unwrap_err().to_string();
        assert!(outside.contains("`a\\nand b` is outside `task=`"), "{outside:?}");
    }

    /// The rule released before `task` existed: inputs anywhere, the other words joined. Why: #4007.
    #[test]
    fn a_config_that_reads_args_takes_inputs_anywhere_in_its_text() {
        let cfg = config_with(&["rules", "cmd"], true);
        assert_mapped(&cfg, "rules=a merge 42", &["rules=a", "args=merge 42"]);
        assert_mapped(&cfg, "merge rules=a 42", &["rules=a", "args=merge 42"]);
        assert_mapped(&cfg, "merge 42 rules=a", &["rules=a", "args=merge 42"]);
        assert_mapped(&cfg, "merge cmd=\"cargo test\" 42 rules='a b'", &["cmd=cargo test", "rules=a b", "args=merge 42"]);
        assert_mapped(&cfg, " merge\n\tx=1  42 \n", &["args=merge x=1 42"]);
        assert_mapped(&cfg, "dry_run=true --force 42", &["args=dry_run=true --force 42"]);
        for (typed, why) in [("42 cmd=\"cargo", "never closes"), ("42 cmd=\"a\\\" b", "no escapes")] {
            assert!(map_launch_args(&cfg, typed).unwrap_err().to_string().contains(why), "{typed:?}");
        }
        let none = config_with(&["rules"], false);
        let err = map_launch_args(&none, "look rules=a here").unwrap_err().to_string();
        assert!(err.contains("`look here` was not passed on"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn a_plan_for_a_config_that_reads_args_has_no_note_and_refuses_a_newline_in_a_value() {
        let home = tempfile::TempDir::new().unwrap();
        let _home = HomeGuard::set(home.path());
        let mut cfg = config_with(&["rules", "args"], true);
        cfg.id = "reads-args".to_string();
        write_config(home.path(), "reads-args", serde_json::to_value(&cfg).unwrap());
        let plan = plan_launch("reads-args", "merge\nrules=a 42").expect("planned");
        assert_eq!((plan.params, plan.note), (vec!["rules=a".to_string(), "args=merge 42".to_string()], None));
        for (typed, input) in [("42 rules=\"a\nb\"", "`rules`"), ("args=\"a\nb\"", "`args`")] {
            let err = plan_launch("reads-args", typed).err().expect(typed).to_string();
            assert!(err.contains(input) && err.contains("control character"), "{err}");
        }
    }

    #[test]
    fn a_launcher_option_where_inputs_are_read_is_refused_naming_the_terminal_command() {
        for (typed, word, flag) in [
            ("branch=b dry_run=true", "dry_run=true", "--dry-run"),
            ("dry_run=true fix it", "dry_run=true", "--dry-run"),
            ("force=true fix it", "force=true", "--force"),
            ("branch=b --dry-run fix it", "--dry-run", "--dry-run"),
            ("--force=yes fix it", "--force=yes", "--force"),
            ("--param role=coder fix it", "--param", "--param <KEY=VALUE>"),
            ("task=\"fix it\" --dry-run", "--dry-run", "--dry-run"),
        ] {
            let err = map_launch_args(&coder_phase_config(), typed).unwrap_err().to_string();
            assert!(err.starts_with(&format!("`{word}` is a terminal option")), "{typed:?}: {err}");
            assert!(err.contains("panel and radio do not take it") && err.contains("was not launched"), "{err}");
            assert!(err.contains(&format!("`darkmux mission launch coder-phase ... {flag}`")), "{typed:?}: {err}");
        }
    }

    #[test]
    fn a_launcher_option_later_in_the_text_or_quoted_is_text() {
        let cfg = coder_phase_config();
        assert_mapped(&cfg, "make --dry-run and dry_run=true agree", &["task=make --dry-run and dry_run=true agree"]);
        assert_mapped(&cfg, "task=\"--dry-run is broken\"", &["task=--dry-run is broken"]);
        for typed in ["force the check", "--no-such-flag is ignored", "-- a dash", "param=x is lost"] {
            assert_mapped(&cfg, typed, &[&format!("task={typed}")]);
        }
    }

    #[test]
    fn text_beside_a_declared_args_input_is_refused_not_overwritten() {
        let err = map_launch_args(&config_with(&["args"], true), "args=fix the bug").unwrap_err().to_string();
        assert!(err.contains("`the bug` is outside `args=`"), "{err}");
    }

    #[test]
    fn free_text_is_not_guessed_into_a_task_input_no_coder_reads() {
        let err = map_launch_args(&config_with(&["task"], false), "look here").unwrap_err().to_string();
        assert!(err.contains("takes no free text"), "{err}");
        let mut undeclared = coder_phase_config();
        undeclared.inputs.retain(|i| i.name != "task");
        assert!(map_launch_args(&undeclared, "look here").is_err());
    }

    struct HomeGuard(Option<String>);

    impl HomeGuard {
        fn set(path: &Path) -> Self {
            let prev = std::env::var("DARKMUX_HOME").ok();
            // SAFETY: every caller is #[serial_test::serial].
            unsafe { std::env::set_var("DARKMUX_HOME", path) };
            HomeGuard(prev)
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            // SAFETY: every caller is #[serial_test::serial].
            unsafe {
                match &self.0 {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    fn write_config(home: &Path, file_stem: &str, body: serde_json::Value) {
        let dir = home.join("mission-configs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{file_stem}.json")), serde_json::to_string(&body).unwrap()).unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn the_panel_lists_exactly_the_configs_launch_accepts_and_plans_each() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = HomeGuard::set(tmp.path());
        let shell = serde_json::json!([{"id": "p1", "tasks": [{"id": "t1", "steps": [
            {"id": "s1", "kind": "procedural.shell", "config": {"command": "echo hi"}}]}]}]);
        write_config(tmp.path(), "pr-view", serde_json::json!({"id": "pr-view", "name": "PR View", "phases": shell}));
        write_config(tmp.path(), "renamed", serde_json::json!({"id": "body-id-differs", "name": "Renamed", "phases": shell}));
        write_config(tmp.path(), "Upper-Case", serde_json::json!({"id": "Upper-Case", "name": "Upper", "phases": shell}));

        let listed: Vec<String> = list_launchable().unwrap().into_iter().map(|c| c.id).collect();
        for id in mission_config::list_ids() {
            let launchable = crate::mission_launch::resolve_config(&id).is_ok();
            assert_eq!(listed.contains(&id), launchable, "`{id}`: listed must equal launchable, listed = {listed:?}");
            if launchable {
                plan_launch(&id, "").unwrap_or_else(|e| panic!("`{id}` is listed, so it must plan: {e:#}"));
            }
        }
        for id in ["pr-view", "renamed", "review", "machine-status", "crawl", "coder-phase"] {
            assert!(listed.contains(&id.to_string()), "`{id}` must be listed: {listed:?}");
        }
        assert!(!listed.contains(&"Upper-Case".to_string()), "an id `mission launch` refuses is not offered");
        assert_eq!(plan_launch("renamed", "").unwrap().config_id, "renamed", "the plan carries the id the operator typed");
    }

    #[test]
    #[serial_test::serial]
    fn a_procedural_only_config_plans_ephemeral_and_a_dispatching_one_plans_a_launch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = HomeGuard::set(tmp.path());
        let shell = |kind: &str| serde_json::json!([{"id": "p1", "tasks": [{"id": "t1", "steps": [{"id": "s1", "kind": kind}]}]}]);
        write_config(tmp.path(), "local-only", serde_json::json!({"id": "local-only", "name": "L", "phases": shell("procedural.noop")}));
        write_config(tmp.path(), "seated", serde_json::json!({"id": "seated", "name": "S", "phases": shell("dispatch.internal")}));
        assert_eq!(plan_launch("local-only", "").unwrap().route, LaunchRoute::Ephemeral);
        assert_eq!(plan_launch("seated", "").unwrap().route, LaunchRoute::Launch);
        assert_eq!(
            plan_launch("machine-status", "").unwrap().route,
            LaunchRoute::Ephemeral,
            "the built-in machine-status still runs in-process as `/mission launch machine-status`"
        );
    }

    #[test]
    #[serial_test::serial]
    fn an_unknown_config_is_refused_with_the_launch_refusal_text() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = HomeGuard::set(tmp.path());
        let panel = match plan_launch("no-such-config", "") {
            Err(e) => format!("{e:#}"),
            Ok(_) => panic!("an unknown config must be refused"),
        };
        let cli = format!("{:#}", crate::mission_launch::resolve_config("no-such-config").map(|_| ()).expect_err("the CLI refuses it"));
        assert_eq!(panel, cli, "one refusal text on both surfaces");
        assert!(panel.contains("loading mission config \"no-such-config\""), "{panel}");
    }

    #[test]
    #[serial_test::serial]
    fn a_config_still_carrying_a_panel_block_is_refused_naming_mission_launch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = HomeGuard::set(tmp.path());
        write_config(
            tmp.path(),
            "old-style",
            serde_json::json!({"id": "old-style", "name": "Old", "panel": {"description": "d"}, "phases": []}),
        );
        let err = format!("{:#}", plan_launch("old-style", "").map(|_| ()).expect_err("a panel block must be refused"));
        assert!(err.contains("/mission launch <id>"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn a_stale_user_config_empties_the_listing_and_the_catalog_with_the_launch_refusal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = HomeGuard::set(tmp.path());
        let shell = serde_json::json!([{"id": "p1", "tasks": [{"id": "t1", "steps": [
            {"id": "s1", "kind": "procedural.shell", "config": {"command": "echo hi"}}]}]}]);
        write_config(tmp.path(), "fine", serde_json::json!({"id": "fine", "name": "Fine", "phases": shell}));
        write_config(
            tmp.path(),
            "old-style",
            serde_json::json!({"id": "old-style", "name": "Old", "panel": {"description": "d"}, "phases": shell}),
        );

        let launch_refusal = format!("{:#}", crate::mission_launch::resolve_config("fine").map(|_| ()).expect_err("launch refuses"));
        let listing_refusal = format!("{:#}", list_launchable().map(|_| ()).expect_err("the listing refuses too"));
        assert_eq!(listing_refusal, launch_refusal, "one preflight, one text");
        assert!(mission_list_text().contains(&launch_refusal), "{}", mission_list_text());
        assert!(!mission_list_text().contains("`fine`"), "nothing is offered while launches are blocked");
        assert!(crate::radio::compile_catalog().is_err(), "radio's catalog is empty for the same reason");
    }

    #[test]
    #[serial_test::serial]
    fn removing_the_stale_config_restores_the_listing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _home = HomeGuard::set(tmp.path());
        write_config(tmp.path(), "old-style", serde_json::json!({"id": "old-style", "name": "Old", "panel": {}, "phases": []}));
        assert!(list_launchable().is_err());
        std::fs::remove_file(tmp.path().join("mission-configs/old-style.json")).unwrap();
        assert!(list_launchable().unwrap().iter().any(|c| c.id == "review"));
    }


    #[test]
    fn render_mission_list_gives_one_line_per_config() {
        let configs = vec![
            LaunchableConfig { id: "a".to_string(), summary: "Does A.".to_string(), accepts_args: false },
            LaunchableConfig { id: "b".to_string(), summary: "Does B.".to_string(), accepts_args: true },
        ];
        let text = render_mission_list(&configs);
        assert!(text.contains("- `a`: Does A.") && text.contains("- `b`: Does B."), "{text}");
        assert!(render_mission_list(&[]).contains("No mission configs"));
    }

    #[test]
    fn config_summary_is_the_first_sentence_else_the_name() {
        let mut cfg = config("x", vec![]);
        cfg.name = "The Name".to_string();
        assert_eq!(config_summary(&cfg), "The Name");
        cfg.description = Some("Says what it does. Then a long paragraph of provenance.".to_string());
        assert_eq!(config_summary(&cfg), "Says what it does.");
    }

    #[test]
    fn the_builtin_summaries_name_what_they_do_in_plain_words() {
        let review = config_summary(&embedded_review());
        assert!(review.to_ascii_lowercase().contains("review"), "{review}");
        assert!(!review.contains("#2310"), "no issue numbers in a router-facing summary: {review}");
        let status = config_summary(&mission_config::load("machine-status").unwrap().config);
        assert!(status.to_ascii_lowercase().contains("loaded"), "{status}");
        assert!(!status.contains("#2918"), "{status}");
    }

    /// The router matches a rule-shaped goal only if the summary names the rules; the cap must not clip it.
    #[test]
    fn crawl_and_review_summaries_name_their_rules_in_plain_words() {
        let crawl = config_summary(&mission_config::load("crawl").unwrap().config).to_ascii_lowercase();
        for word in ["swallowed error", "unnamed", "contradict", "stale"] {
            assert!(crawl.contains(word), "crawl summary must name `{word}`: {crawl}");
        }
        let review = config_summary(&embedded_review()).to_ascii_lowercase();
        for word in ["swallowed error", "test", "duplicate", "caller", "intent"] {
            assert!(review.contains(word), "review summary must name `{word}`: {review}");
        }
        assert!(!crawl.ends_with("..."), "{crawl}");
        assert!(!review.ends_with("..."), "{review}");
    }


    fn ready(prepared: Prepared) -> PreparedLaunch {
        match prepared {
            Prepared::Ready(p) => p,
            Prepared::Nothing(msg) => panic!("expected Ready, got Nothing({msg})"),
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_renamed_copy_of_review_is_synthesized_because_it_declares_a_required_diff_file() {
        let repo = temp_repo(2);
        let mut copy = embedded_review();
        copy.id = "my-review-copy".to_string();
        let prepared = ready(prepare_launch(&copy, Vec::new(), repo.path()).unwrap());
        for key in ["diff_file", "workspace", "head_sha"] {
            assert!(supplies(&prepared.params, key), "`{key}` must be synthesized: {:?}", prepared.params);
        }
    }

    #[test]
    #[serial_test::serial]
    fn only_the_inputs_a_config_declares_are_synthesized() {
        let repo = temp_repo(2);
        let mut copy = embedded_review();
        copy.inputs.retain(|i| i.name != "workspace" && i.name != "head_sha");
        let prepared = ready(prepare_launch(&copy, Vec::new(), repo.path()).unwrap());
        assert_eq!(prepared.synthesized_keys(), ["diff_file"]);
        assert!(crate::mission_launch::resolve_inputs(&copy, None, &prepared.params).is_ok(), "{:?}", prepared.params);
    }

    #[test]
    #[serial_test::serial]
    fn a_prepared_review_names_the_inputs_it_synthesized_and_a_supplied_one_names_none() {
        let repo = temp_repo(2);
        let prepared = ready(prepare_launch(&embedded_review(), Vec::new(), repo.path()).unwrap());
        assert_eq!(prepared.synthesized_keys(), ["diff_file", "workspace", "head_sha"]);
        let own = ready(prepare_launch(&embedded_review(), vec!["diff_file=x.diff".to_string()], repo.path()).unwrap());
        assert!(own.synthesized_keys().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn a_supplied_diff_file_suppresses_synthesis() {
        let not_a_repo = tempfile::TempDir::new().unwrap();
        let given = vec!["diff_file=/tmp/mine.diff".to_string()];
        let prepared = ready(prepare_launch(&embedded_review(), given.clone(), not_a_repo.path()).unwrap());
        assert_eq!(prepared.params, given, "no synthesis, so a non-repo cwd is not even consulted");
    }

    #[test]
    #[serial_test::serial]
    fn any_supplied_synthesized_input_suppresses_all_synthesis() {
        let repo = temp_repo(2);
        for key in ["workspace", "head_sha", "diff_file"] {
            let given = vec![format!("{key}=/mine")];
            let prepared = ready(prepare_launch(&embedded_review(), given.clone(), repo.path()).unwrap());
            assert_eq!(prepared.params, given, "`{key}` supplied: nothing may be appended after it");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_config_without_a_diff_input_passes_its_params_through_untouched() {
        let repo = temp_repo(2);
        let given = vec!["rules=a".to_string()];
        let prepared = ready(prepare_launch(&config_with(&["rules"], false), given.clone(), repo.path()).unwrap());
        assert_eq!(prepared.params, given);
    }

    #[test]
    #[serial_test::serial]
    fn a_repo_with_nothing_to_review_reports_nothing_through_prepare_launch() {
        let repo = temp_repo(1);
        assert!(matches!(
            prepare_launch(&embedded_review(), Vec::new(), repo.path()).unwrap(),
            Prepared::Nothing(_)
        ));
    }


    #[serial_test::serial]

    #[test]
    fn ephemeral_run_chains_two_procedural_shell_steps_via_step_input_env_var() {
        let cfg = config(
            "echo-chain",
            vec![phase(
                "p1",
                vec![
                    task(
                        "producer",
                        &[],
                        &[],
                        vec![step("producer-step", "procedural.shell", serde_json::json!({"command": "echo hello-from-producer"}))],
                    ),
                    task(
                        "consumer",
                        &["producer"],
                        &[],
                        vec![step(
                            "consumer-step",
                            "procedural.shell",
                            serde_json::json!({"command": "echo got: $DARKMUX_STEP_INPUT_PRODUCER"}),
                        )],
                    ),
                ],
            )],
        );
        let tmp = std::env::temp_dir();
        let out = run_ephemeral(&cfg, &[], &tmp, None).expect("ephemeral run succeeds");
        assert_eq!(out.text.trim(), "got: hello-from-producer");
        assert!(out.success);
    }

    #[test]
    #[serial_test::serial]
    fn ephemeral_run_never_mints_a_mission_instance_directory() {
        // Isolated `DARKMUX_HOME`, so the empty missions dir can be inspected without racing other tests.
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: this test is #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };

        let cfg = config(
            "noop-test",
            vec![phase("p1", vec![task("t1", &[], &[], vec![step("s1", "procedural.noop", serde_json::Value::Null)])])],
        );
        let cwd = std::env::temp_dir();
        let out = run_ephemeral(&cfg, &[], &cwd, None).expect("ephemeral run succeeds");
        // `procedural.noop` defaults its output to the step id: proof the run executed.
        assert_eq!(out.text, "s1");
        assert!(out.success);

        let missions_dir = crate::crew::loader::missions_dir();
        let entries: Vec<_> = std::fs::read_dir(&missions_dir).map(|d| d.collect()).unwrap_or_default();
        assert!(entries.is_empty(), "ephemeral run must mint zero mission instance directories, found {entries:?}");

        // SAFETY: this test is #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }


    #[test]
    #[serial_test::serial]
    fn run_ephemeral_emits_a_run_bookend_pair_on_success() {
        let tmp_flows = tempfile::TempDir::new().unwrap();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp_flows.path()) };

        let cfg = config(
            "bookend-noop-test",
            vec![phase("p1", vec![task("t1", &[], &[], vec![step("s1", "procedural.noop", serde_json::Value::Null)])])],
        );
        let cwd = std::env::temp_dir();
        let out = run_ephemeral(&cfg, &[], &cwd, None).expect("ephemeral run succeeds");
        assert!(out.success);

        let records = read_all_flow_records();
        let run_records: Vec<&serde_json::Value> = records.iter().filter(|r| is_run_bookend(r)).collect();
        let starts: Vec<&&serde_json::Value> = run_records.iter().filter(|r| r["action"] == "run.start").collect();
        let completes: Vec<&&serde_json::Value> =
            run_records.iter().filter(|r| r["action"] == "run.complete").collect();
        assert_eq!(starts.len(), 1, "an ephemeral run opens exactly one run bookend, as launch() does: {run_records:#?}");
        assert_eq!(completes.len(), 1, "a successful ephemeral run closes as `run.complete`: {run_records:#?}");
        assert!(
            !records.iter().any(|r| r["action"] == "dispatch.start"),
            "a procedural run has no role execution, so no `dispatch.start`: {records:#?}"
        );
        assert_eq!(starts[0]["handle"], serde_json::json!("bookend-noop-test"));
        let mission_id = starts[0]["mission_id"].as_str().expect("mission_id present").to_string();
        assert!(
            mission_id.starts_with("acp-ephemeral-bookend-noop-test-"),
            "the bookend's mission_id must be the minted per-invocation correlation id: {mission_id}"
        );
        assert_eq!(starts[0]["session_id"], serde_json::json!(format!("{mission_id}.run")));
        assert_eq!(completes[0]["mission_id"], serde_json::json!(mission_id));
        assert_eq!(completes[0]["payload"]["gate"], serde_json::Value::Null, "no coder-phase gate on this path");

        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    /// Why: #1918.
    #[test]
    #[serial_test::serial]
    fn two_ephemeral_runs_of_the_same_document_produce_distinct_step_lifecycle_session_ids() {
        let tmp_flows = tempfile::TempDir::new().unwrap();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp_flows.path()) };

        let cfg = config(
            "panel-args-test",
            vec![phase(
                "p1",
                vec![task(
                    "__panel_args__",
                    &[],
                    &[],
                    vec![step("s1", "procedural.noop", serde_json::Value::Null)],
                )],
            )],
        );
        let cwd = std::env::temp_dir();

        let out1 = run_ephemeral(&cfg, &[], &cwd, None).expect("first ephemeral run succeeds");
        assert!(out1.success);
        let out2 = run_ephemeral(&cfg, &[], &cwd, None).expect("second ephemeral run succeeds");
        assert!(out2.success);

        let records = read_all_flow_records();
        let step_records: Vec<&serde_json::Value> = records
            .iter()
            .filter(|r| {
                let action = r.get("action").and_then(|v| v.as_str()).unwrap_or("");
                let source = darkmux_flow::reader::source_of(r);
                source == Some(darkmux_flow::FlowSource::Scheduler) && (action == "step.start" || action == "step.complete")
            })
            .collect();
        assert!(
            step_records.len() >= 4,
            "expected `step start`+`step complete` for `s1` from BOTH runs, got {}: {step_records:#?}",
            step_records.len()
        );

        let mission_ids: std::collections::BTreeSet<&str> = step_records
            .iter()
            .filter_map(|r| r.get("mission_id").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(
            mission_ids.len(),
            2,
            "both ephemeral runs must be represented by distinct mission ids, got {mission_ids:?}"
        );

        let sessions_for = |mid: &str| -> std::collections::BTreeSet<&str> {
            step_records
                .iter()
                .filter(|r| r.get("mission_id").and_then(|v| v.as_str()) == Some(mid))
                .filter_map(|r| r.get("session_id").and_then(|v| v.as_str()))
                .collect()
        };
        let mut all_sessions: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for mid in &mission_ids {
            let sessions = sessions_for(mid);
            assert_eq!(
                sessions.len(),
                1,
                "one run's own step-lifecycle records must share exactly ONE session_id, got {sessions:?}"
            );
            for sid in &sessions {
                assert!(sid.contains(mid), "session id `{sid}` must carry its own run's mission id `{mid}`");
            }
            all_sessions.extend(sessions);
        }
        assert_eq!(
            all_sessions.len(),
            2,
            "the two ephemeral runs of the SAME document must mint DIFFERENT session ids \
             for the same reused task id `__panel_args__` — this is the #1918 collision surface"
        );

        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn run_ephemeral_closes_the_run_as_run_error_when_the_gate_declines() {
        let tmp_flows = tempfile::TempDir::new().unwrap();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp_flows.path()) };

        let cfg = gather_then_gated_config();
        let tmp = std::env::temp_dir();
        let mut decline = |_s: &Step, _f: &Map<String, String>| crate::crew::gate::GateDecision::Declined {
            reason: "operator declined".to_string(),
        };
        let out = run_ephemeral(&cfg, &[], &tmp, Some(&mut decline))
            .expect("a declined gate still renders a command-failed message, not an Err");
        assert!(!out.success);

        let records = read_all_flow_records();
        let run_records: Vec<&serde_json::Value> = records.iter().filter(|r| is_run_bookend(r)).collect();
        let starts: Vec<&&serde_json::Value> = run_records.iter().filter(|r| r["action"] == "run.start").collect();
        let errors: Vec<&&serde_json::Value> = run_records.iter().filter(|r| r["action"] == "run.error").collect();
        assert_eq!(starts.len(), 1, "{run_records:#?}");
        assert_eq!(errors.len(), 1, "a declined gate is a command FAILURE: the run closes as `run.error`: {run_records:#?}");

        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    #[serial_test::serial]

    #[test]
    fn ephemeral_run_seeds_args_when_a_task_reads_the_synthetic_args_task() {
        // `sanitize_env_key` uppercases and maps every other byte to `_`, so the reserved id becomes the env var below.
        let cfg = config(
            "args-echo",
            vec![phase(
                "p1",
                vec![task(
                    "t1",
                    &[],
                    &[PANEL_ARGS_TASK_ID],
                    vec![step(
                        "s1",
                        "procedural.shell",
                        serde_json::json!({"command": "echo arg: $DARKMUX_STEP_INPUT___PANEL_ARGS__"}),
                    )],
                )],
            )],
        );
        let tmp = std::env::temp_dir();
        let out = run_ephemeral(&cfg, &["args=hello world".to_string()], &tmp, None).expect("ephemeral run succeeds");
        assert_eq!(out.text.trim(), "arg: hello world");
    }

    fn greeting_config(required: bool) -> MissionConfig {
        let mut cfg = config(
            "greet",
            vec![phase(
                "p1",
                vec![task(
                    "t1",
                    &[],
                    &[],
                    vec![step("s1", "procedural.shell", serde_json::json!({"command": "echo greeting: {{greeting}}"}))],
                )],
            )],
        );
        cfg.inputs = vec![MissionInput { required: Some(required), ..input("greeting") }];
        cfg
    }

    #[serial_test::serial]
    #[test]
    fn ephemeral_run_substitutes_a_declared_input_into_its_step() {
        let out = run_ephemeral(&greeting_config(true), &["greeting=hi".to_string()], &std::env::temp_dir(), None)
            .expect("ephemeral run succeeds");
        assert!(out.success, "{}", out.text);
        assert_eq!(out.text.trim(), "greeting: hi");
    }

    #[serial_test::serial]
    #[test]
    fn ephemeral_run_refuses_a_missing_required_input_with_the_launch_text() {
        let cfg = greeting_config(true);
        let out = run_ephemeral(&cfg, &[], &std::env::temp_dir(), None).expect("a refusal is an outcome, not an Err");
        assert!(!out.success);
        let launch_text = format!("{:#}", crate::mission_launch::resolve_inputs(&cfg, None, &[]).map(|_| ()).expect_err("launch refuses too"));
        assert!(out.text.contains(&launch_text), "one refusal text on both surfaces:\n{}\nvs\n{launch_text}", out.text);
        assert!(!out.text.contains("greeting: "), "no step may have run: {}", out.text);
    }

    #[serial_test::serial]

    #[test]
    fn ephemeral_run_with_empty_args_still_resolves_a_task_that_reads_the_reserved_id() {
        // With no arguments the reserved id gets an empty string, and the config must still run. Why: #1684.
        let cfg = config(
            "args-echo-empty",
            vec![phase(
                "p1",
                vec![task(
                    "t1",
                    &[],
                    &[PANEL_ARGS_TASK_ID],
                    vec![step(
                        "s1",
                        "procedural.shell",
                        serde_json::json!({"command": "echo arg:[$DARKMUX_STEP_INPUT___PANEL_ARGS__]"}),
                    )],
                )],
            )],
        );
        let tmp = std::env::temp_dir();
        let out = run_ephemeral(&cfg, &[], &tmp, None).expect("ephemeral run succeeds");
        assert_eq!(out.text.trim(), "arg:[]");
    }


    #[serial_test::serial]

    #[test]
    fn ephemeral_run_skips_injection_when_the_document_already_declares_the_reserved_task_id() {
        // The document owns a task named `__panel_args__`: injection is skipped, and the reader gets the document's output.
        let cfg = config(
            "reserved-collision",
            vec![phase(
                "p1",
                vec![
                    task(
                        PANEL_ARGS_TASK_ID,
                        &[],
                        &[],
                        vec![step(
                            "producer-step",
                            "procedural.noop",
                            serde_json::json!({"output": "operator-owned-value"}),
                        )],
                    ),
                    task(
                        "consumer",
                        &[],
                        &[PANEL_ARGS_TASK_ID],
                        vec![step(
                            "consumer-step",
                            "procedural.shell",
                            serde_json::json!({"command": "echo got: $DARKMUX_STEP_INPUT___PANEL_ARGS__"}),
                        )],
                    ),
                ],
            )],
        );
        let tmp = std::env::temp_dir();
        let out = run_ephemeral(&cfg, &[], &tmp, None).expect("ephemeral run succeeds, no duplicate-id bail");
        assert_eq!(out.text.trim(), "got: operator-owned-value");
        // The document owns the task, so it reads no panel text: an `args`
        // value would be dropped, and is refused instead of ignored.
        let refused = run_ephemeral(&cfg, &["args=this-would-be-dropped".to_string()], &tmp, None).unwrap();
        assert!(!refused.success && refused.text.contains("input `args` is not declared"), "{}", refused.text);
    }


    #[test]
    fn ephemeral_run_rejects_a_zero_step_task_at_validate_time_not_a_confusing_runtime_error() {
        let cfg = config(
            "hollow",
            vec![phase(
                "p1",
                vec![
                    task("t1", &[], &[], vec![]), // zero steps — a real MissionConfig::validate() Error
                ],
            )],
        );
        let tmp = std::env::temp_dir();
        let err = run_ephemeral(&cfg, &[], &tmp, None).expect_err("a zero-step task must fail validate(), not run");
        assert!(err.to_string().contains("failed validation"), "{err:#}");
    }


    #[test]
    fn render_ephemeral_result_appends_interpret_warnings_to_the_output() {
        // A direct unit test: `interpret()` has no live producer of a non-empty warnings list. Why: #1695.
        let t = Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "t1".to_string(),
            phase_id: "p1".to_string(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["s1".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let mut steps = BTreeMap::new();
        steps.insert(
            "s1".to_string(),
            Step {
                id: "s1".to_string(),
                task_id: "t1".to_string(),
                gate: None,
                kind: "procedural.noop".to_string(),
                status: NodeStatus::Complete,
                config: serde_json::Value::Null,
                started_ts: None,
                completed_ts: None,
                output: Some("done".to_string()),
                stop_reason: None,
            },
        );
        let report = SchedulerReport::default();
        let interpret_warnings = vec!["absent expand.over collection for task foo".to_string()];

        let out = render_ephemeral_result(&[t], &steps, &report, &interpret_warnings).expect("renders");
        assert!(out.text.contains("done"), "{}", out.text);
        assert!(out.text.contains("absent expand.over collection for task foo"), "{}", out.text);
        // Informational only: `success` stays true. Why: #1698.
        assert!(out.success);
    }

    /// Why: #1698.
    #[test]
    fn render_ephemeral_result_flips_success_false_when_a_side_branch_errored() {
        let t = Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: "t1".to_string(),
            phase_id: "p1".to_string(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["s1".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let mut steps = BTreeMap::new();
        steps.insert(
            "s1".to_string(),
            Step {
                id: "s1".to_string(),
                task_id: "t1".to_string(),
                gate: None,
                kind: "procedural.noop".to_string(),
                status: NodeStatus::Complete,
                config: serde_json::Value::Null,
                started_ts: None,
                completed_ts: None,
                output: Some("terminal step's own clean output".to_string()),
                stop_reason: None,
            },
        );
        let report = SchedulerReport {
            errored: vec!["side-branch-step".to_string()],
            ..SchedulerReport::default()
        };

        let out = render_ephemeral_result(&[t], &steps, &report, &[]).expect("renders");
        assert!(
            !out.success,
            "a Complete terminal step alongside an errored side branch must not report success"
        );
        assert!(out.text.contains("terminal step's own clean output"), "{}", out.text);
        assert!(out.text.contains("side-branch-step"), "{}", out.text);
    }


    /// The shape every gated panel verb has: a gather step, then the gated action. Why: #1685.
    fn gather_then_gated_config() -> MissionConfig {
        config(
            "gather-then-gated",
            vec![phase(
                "p1",
                vec![
                    task(
                        "gather",
                        &[],
                        &[],
                        vec![step(
                            "gather-step",
                            "procedural.shell",
                            serde_json::json!({"command": "echo 42 open PRs"}),
                        )],
                    ),
                    task(
                        "executor",
                        &["gather"],
                        &[],
                        vec![gated_step(
                            "executor-step",
                            "procedural.noop",
                            serde_json::json!({"output": "merged"}),
                            "operator",
                        )],
                    ),
                ],
            )],
        )
    }

    #[serial_test::serial]

    #[test]
    fn ephemeral_run_gate_handler_receives_the_gather_tasks_output_and_approving_runs_the_executor() {
        let cfg = gather_then_gated_config();
        let tmp = std::env::temp_dir();

        let mut received: Option<Map<String, String>> = None;
        let mut approve = |_s: &Step, f: &Map<String, String>| {
            received = Some(f.clone());
            crate::crew::gate::GateDecision::Approved
        };
        let out = run_ephemeral(&cfg, &[], &tmp, Some(&mut approve)).expect("ephemeral run succeeds");
        assert_eq!(out.text.trim(), "merged", "an approved gate must let the executor step actually run");
        assert!(out.success);
        assert_eq!(
            received.as_ref().and_then(|f| f.get("gather")).map(|s| s.trim()),
            Some("42 open PRs"),
            "the gate handler must receive the gather task's output as its facts map — the \
             dialog-body contract: {received:?}"
        );
    }

    #[serial_test::serial]

    #[test]
    fn ephemeral_run_gate_handler_declining_fails_the_command_without_running_the_executor() {
        let cfg = gather_then_gated_config();
        let tmp = std::env::temp_dir();

        let mut decline = |_s: &Step, _f: &Map<String, String>| crate::crew::gate::GateDecision::Declined {
            reason: "operator declined".to_string(),
        };
        // A declined gate is a rendered command failure, never an `Err` across the ACP boundary.
        let out = run_ephemeral(&cfg, &[], &tmp, Some(&mut decline))
            .expect("a declined gate still renders a command-failed message, not an Err");
        assert!(!out.success, "a declined gate must report success: false");
        assert!(out.text.contains("darkmux: command failed"), "{}", out.text);
        assert!(out.text.contains("operator declined"), "{}", out.text);
    }


    fn gather_then_gated_config_with_verb(verb: &str) -> MissionConfig {
        let mut cfg = gather_then_gated_config();
        cfg.cmd = Some(verb.to_string());
        cfg
    }

    /// Restores both cmd-gate env vars on drop.
    struct GhEnvGuard {
        prev_enabled: Option<String>,
        prev_allowed: Option<String>,
    }
    impl GhEnvGuard {
        fn off() -> Self {
            let g = Self {
                prev_enabled: std::env::var("DARKMUX_CMD_ENABLED").ok(),
                prev_allowed: std::env::var("DARKMUX_CMD_ALLOWED").ok(),
            };
            unsafe {
                std::env::remove_var("DARKMUX_CMD_ENABLED");
                std::env::remove_var("DARKMUX_CMD_ALLOWED");
            }
            g
        }
        fn on(allowed: &str) -> Self {
            let g = Self {
                prev_enabled: std::env::var("DARKMUX_CMD_ENABLED").ok(),
                prev_allowed: std::env::var("DARKMUX_CMD_ALLOWED").ok(),
            };
            unsafe {
                std::env::set_var("DARKMUX_CMD_ENABLED", "true");
                std::env::set_var("DARKMUX_CMD_ALLOWED", allowed);
            }
            g
        }
    }
    impl Drop for GhEnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev_enabled {
                    Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                    None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
                }
                match &self.prev_allowed {
                    Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                    None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
                }
            }
        }
    }

    fn is_run_bookend(r: &serde_json::Value) -> bool {
        darkmux_flow::reader::action_of(r).and_then(|a| a.bookend()).is_some_and(|b| b.grain == darkmux_flow::Grain::Run)
    }

    fn read_all_flow_records() -> Vec<serde_json::Value> {
        let dir = std::env::var("DARKMUX_FLOWS_DIR").expect("DARKMUX_FLOWS_DIR must be set by an active guard");
        let mut out = Vec::new();
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => return out,
        };
        for entry in rd.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let contents = std::fs::read_to_string(&path).unwrap_or_default();
            for line in contents.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                    out.push(v);
                }
            }
        }
        out
    }

    /// Why: #1685. The gate handler panics if called, and no flow record may land.
    #[test]
    #[serial_test::serial]
    fn run_ephemeral_blocks_a_cmd_config_when_the_allowlist_gate_is_off() {
        let _gh = GhEnvGuard::off();
        let tmp_flows = tempfile::TempDir::new().unwrap();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp_flows.path()) };

        let cfg = gather_then_gated_config_with_verb("pr-merge");
        let tmp = std::env::temp_dir();
        let mut never_called = |_s: &Step, _f: &Map<String, String>| {
            panic!("the gate handler must never be invoked — the allowlist check refuses the whole config first")
        };
        let out = run_ephemeral(&cfg, &[], &tmp, Some(&mut never_called))
            .expect("a blocked cmd-gate config still renders a command-failed message, not an Err");
        assert!(!out.success, "{}", out.text);
        assert!(out.text.contains("pr-merge"), "names the verb: {}", out.text);
        assert!(out.text.contains("cmd.enabled"), "points at the fix: {}", out.text);
        assert!(
            read_all_flow_records().is_empty(),
            "a blocked config must run zero steps, not even the ungated gather step"
        );

        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    /// Why: #1685.
    #[test]
    #[serial_test::serial]
    fn run_ephemeral_runs_a_cmd_config_once_allowlisted_and_gate_approved() {
        let _gh = GhEnvGuard::on("pr-list,pr-merge");
        let cfg = gather_then_gated_config_with_verb("pr-merge");
        let tmp = std::env::temp_dir();
        let mut approve = |_s: &Step, _f: &Map<String, String>| crate::crew::gate::GateDecision::Approved;
        let out = run_ephemeral(&cfg, &[], &tmp, Some(&mut approve)).expect("ephemeral run succeeds");
        assert_eq!(out.text.trim(), "merged", "allowlisted + approved must actually run the executor");
        assert!(out.success);
    }

    /// Why: #1685.
    #[test]
    #[serial_test::serial]
    fn run_ephemeral_cmd_gate_handler_sees_the_gathered_ci_and_verdict_facts() {
        let _gh = GhEnvGuard::on("pr-merge");
        let cfg = config(
            "pr-merge",
            vec![phase(
                "p1",
                vec![
                    task(
                        "gather",
                        &[],
                        &[],
                        vec![step(
                            "gather-step",
                            "procedural.shell",
                            serde_json::json!({
                                "command": "echo 'ci: SUCCESS\nreview: no confirmed findings\nadjudication: advisory only, no higher-tier review\npr: 123 -> main'"
                            }),
                        )],
                    ),
                    task(
                        "executor",
                        &["gather"],
                        &[],
                        vec![gated_step(
                            "executor-step",
                            "procedural.noop",
                            serde_json::json!({"output": "merged"}),
                            "operator",
                        )],
                    ),
                ],
            )],
        );
        let mut cfg = cfg;
        cfg.cmd = Some("pr-merge".to_string());
        let tmp = std::env::temp_dir();

        let mut received: Option<Map<String, String>> = None;
        let mut approve = |_s: &Step, f: &Map<String, String>| {
            received = Some(f.clone());
            crate::crew::gate::GateDecision::Approved
        };
        let out = run_ephemeral(&cfg, &[], &tmp, Some(&mut approve)).expect("ephemeral run succeeds");
        assert_eq!(out.text.trim(), "merged");
        let facts = received.expect("the gate handler must have been invoked");
        let gathered = facts.get("gather").expect("the gather task's output must be a fact");
        assert!(gathered.contains("ci: SUCCESS"), "CI status by conclusion, not just completed: {gathered}");
        assert!(gathered.contains("no confirmed findings"), "the review verdict: {gathered}");
        assert!(gathered.contains("advisory only"), "the adjudication state: {gathered}");
        assert!(gathered.contains("123 -> main"), "PR/branch provenance: {gathered}");
    }

    /// Why: #1685.
    #[test]
    #[serial_test::serial]
    fn run_ephemeral_emits_one_audit_flow_record_per_executed_cmd() {
        let _gh = GhEnvGuard::on("pr-merge");
        let tmp_flows = tempfile::TempDir::new().unwrap();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp_flows.path()) };

        let cfg = gather_then_gated_config_with_verb("pr-merge");
        let worktree = std::env::temp_dir();
        let mut approve = |_s: &Step, _f: &Map<String, String>| crate::crew::gate::GateDecision::Approved;
        let out = run_ephemeral(&cfg, &["args=123".to_string()], &worktree, Some(&mut approve)).expect("ephemeral run succeeds");
        assert!(out.success);

        let records = read_all_flow_records();
        let audit = records
            .iter()
            .find(|r| r["action"] == "gh.verb.executed")
            .expect("exactly one gh.verb.executed audit record must be emitted");
        assert_eq!(audit["category"], "audit");
        let payload = &audit["payload"];
        assert_eq!(payload["verb"], "pr-merge");
        assert_eq!(payload["pr"], "123", "best-effort PR extraction from the raw args");
        assert_eq!(payload["worktree"], worktree.to_string_lossy().to_string());
        assert_eq!(payload["confirmed"], true, "the operator approved the gate");
        assert_eq!(payload["success"], true);

        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn run_ephemeral_emits_no_audit_record_for_a_non_cmd_config() {
        let tmp_flows = tempfile::TempDir::new().unwrap();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp_flows.path()) };

        let cfg = config(
            "echo-test",
            vec![phase(
                "p1",
                vec![task("t1", &[], &[], vec![step("s1", "procedural.shell", serde_json::json!({"command": "echo hi"}))])],
            )],
        );
        assert!(cfg.cmd.is_none());
        let tmp = std::env::temp_dir();
        let out = run_ephemeral(&cfg, &[], &tmp, None).expect("ephemeral run succeeds");
        assert!(out.success);
        assert!(
            read_all_flow_records().iter().all(|r| r["action"] != "gh.verb.executed"),
            "no cmd declared → no audit record, ever"
        );

        unsafe {
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }


    pub(crate) fn temp_repo(commits: usize) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        for i in 0..commits {
            let mut body = String::new();
            for k in 0..=i {
                body.push_str(&format!("fn f{k}() {{}}\n"));
            }
            std::fs::write(dir.path().join("src/a.rs"), body).unwrap();
            run(&["add", "-A"]);
            run(&["commit", "-q", "-m", &format!("c{i}")]);
        }
        dir
    }

    fn embedded_review() -> MissionConfig {
        mission_config::load("review").expect("the embedded review config loads").config
    }

    /// Why: #3457. The attributes naming the drivers are planted in every place git reads them from.
    #[test]
    fn diff_synthesis_runs_nothing_a_run_planted_in_the_checkout() {
        use darkmux_types::host_git::fixture::{AttrPlace, PlantedWorktree, TreeChange};
        for place in [AttrPlace::WorkTree, AttrPlace::InfoAttributes, AttrPlace::AttributesFile] {
            let f = PlantedWorktree::new();
            f.plant_with(TreeChange::Content, place);
            let synth = match synthesize_diff_launch_inputs(&embedded_review(), &f.wt).unwrap() {
                DiffLaunchInputs::Ready(s) => s,
                DiffLaunchInputs::NotNeeded | DiffLaunchInputs::Nothing(_) => panic!("expected a diff to review"),
            };
            let place = match place {
                AttrPlace::WorkTree => ".gitattributes",
                AttrPlace::InfoAttributes => "info/attributes",
                AttrPlace::AttributesFile => "core.attributesFile",
            };
            assert!(!f.fsmonitor_ran(), "{place}: the planted fsmonitor ran on the host");
            assert!(!f.clean_ran(), "{place}: the planted clean filter ran on the host");
            assert!(!f.textconv_ran(), "{place}: the planted textconv ran on the host");
            let note = synth.excluded_note.as_deref().unwrap_or_default();
            assert!(note.contains("uncommitted"), "{place}: the change is still reported: {note:?}");
        }
    }

    /// Why: #2404.
    #[test]
    #[serial_test::serial]
    fn no_remote_repo_finds_the_local_main_branch_and_reviews_every_commit() {
        // Isolated from the operator's global gitconfig: an `init.defaultBranch` there would mask a broken local fallback.
        let prev_global = std::env::var("GIT_CONFIG_GLOBAL").ok();
        let prev_nosystem = std::env::var("GIT_CONFIG_NOSYSTEM").ok();
        unsafe {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            // Xcode's git ships its own system config, which only `GIT_CONFIG_NOSYSTEM` disables.
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }
        let repo = temp_repo(3);
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["checkout", "-q", "-b", "feat"]);
        for k in 3..6 {
            std::fs::write(repo.path().join(format!("src/f{k}.rs")), format!("fn f{k}() {{}}
")).unwrap();
            run(&["add", "-A"]);
            run(&["commit", "-q", "-m", &format!("feat c{k}")]);
        }
        let synth = match synthesize_diff_launch_inputs(&embedded_review(), repo.path()).unwrap() {
            DiffLaunchInputs::Ready(s) => s,
            other => panic!("expected Ready, got {}", match other {
                DiffLaunchInputs::NotNeeded => "NotNeeded",
                DiffLaunchInputs::Nothing(_) => "Nothing",
                DiffLaunchInputs::Ready(_) => unreachable!(),
            }),
        };
        let diff_path = synth
            .params()
            .iter()
            .find_map(|p| p.strip_prefix("diff_file=").map(String::from))
            .expect("diff_file param present");
        let diff = std::fs::read_to_string(diff_path).unwrap();
        for k in 3..6 {
            assert!(diff.contains(&format!("f{k}.rs")), "commit for f{k}.rs missing from the diff — reviewed less than 3 of 3:\n{diff}");
        }
        assert!(synth.excluded_note.is_none(), "a local main WAS found, so no last-resort note should print: {:?}", synth.excluded_note);
        unsafe {
            match prev_global {
                Some(v) => std::env::set_var("GIT_CONFIG_GLOBAL", v),
                None => std::env::remove_var("GIT_CONFIG_GLOBAL"),
            }
            match prev_nosystem {
                Some(v) => std::env::set_var("GIT_CONFIG_NOSYSTEM", v),
                None => std::env::remove_var("GIT_CONFIG_NOSYSTEM"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_diff_scoped_config_gets_its_diff_workspace_and_head_synthesized_from_the_cwd() {
        let repo = temp_repo(2);
        let synth = match synthesize_diff_launch_inputs(&embedded_review(), repo.path()).unwrap() {
            DiffLaunchInputs::Ready(s) => s,
            other => panic!("expected Ready, got {}", match other {
                DiffLaunchInputs::NotNeeded => "NotNeeded",
                DiffLaunchInputs::Nothing(_) => "Nothing",
                DiffLaunchInputs::Ready(_) => unreachable!(),
            }),
        };
        let by_key = |k: &str| {
            synth
                .params()
                .iter()
                .find_map(|p| p.strip_prefix(&format!("{k}=")).map(String::from))
                .unwrap_or_else(|| panic!("no `{k}=` among {:?}", synth.params()))
        };
        let diff = std::fs::read_to_string(by_key("diff_file")).expect("the diff file is written");
        assert!(diff.contains("src/a.rs"), "the synthesized diff must cover the commit: {diff}");
        let spec: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(by_key("workspace")).unwrap()).unwrap();
        let sources = spec["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 1, "exactly one source: {spec}");
        assert_eq!(
            sources[0]["path"].as_str().unwrap(),
            repo.path().to_string_lossy(),
            "the source is a `path` origin at THIS checkout — no clone from a remote: {spec}"
        );
        let head = by_key("head_sha");
        assert_eq!(sources[0]["ref"].as_str().unwrap(), head, "the source is pinned to the diff's head");
    }

    #[test]
    #[serial_test::serial]
    fn dropping_the_synthesized_inputs_removes_their_tempdir() {
        let repo = temp_repo(2);
        let dir = match synthesize_diff_launch_inputs(&embedded_review(), repo.path()).unwrap() {
            DiffLaunchInputs::Ready(s) => {
                let d = s.params()[0]
                    .strip_prefix("diff_file=")
                    .map(|p| std::path::PathBuf::from(p).parent().unwrap().to_path_buf())
                    .unwrap();
                assert!(d.exists());
                d
            }
            _ => panic!("expected Ready"),
        };
        assert!(!dir.exists(), "the synthesized-input dir must be gone once the guard drops");
    }

    #[test]
    #[serial_test::serial]
    fn a_repo_with_no_reviewable_commit_reports_nothing_rather_than_launching() {
        let repo = temp_repo(1);
        match synthesize_diff_launch_inputs(&embedded_review(), repo.path()).unwrap() {
            DiffLaunchInputs::Nothing(msg) => assert!(msg.contains("Nothing committed"), "{msg}"),
            _ => panic!("expected Nothing"),
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_config_without_a_required_diff_file_gets_nothing_synthesized() {
        let repo = temp_repo(2);
        let cfg = config(
            "plain",
            vec![phase("p1", vec![task("t1", &[], &[], vec![step("s1", "dispatch.internal", serde_json::Value::Null)])])],
        );
        assert!(matches!(
            synthesize_diff_launch_inputs(&cfg, repo.path()).unwrap(),
            DiffLaunchInputs::NotNeeded
        ));
    }

    /// Restores the previous value, or its absence, on drop; callers are `#[serial_test::serial]`.
    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: every caller is #[serial_test::serial].
            unsafe { std::env::set_var(key, value) };
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: every caller is #[serial_test::serial].
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    /// Why: #2513. In process through `mission_launch::launch`; the model tool is a failing stub and the server URL a closed port.
    #[test]
    #[serial_test::serial]
    fn the_panel_synthesized_params_dry_run_green() {
        use std::os::unix::fs::PermissionsExt;
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let lms_calls = state.join("lms-calls");
        let lms = state.join("lms");
        std::fs::write(&lms, format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", lms_calls.display())).unwrap();
        std::fs::set_permissions(&lms, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _lms = EnvVarGuard::set("DARKMUX_LMS_BIN", &lms);
        let _lmstudio = EnvVarGuard::set("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:9");
        std::fs::write(state.join("profiles.json"), r#"{"profiles":{},"default_profile":null}"#).unwrap();
        let repo = temp_repo(2);
        let synth = match synthesize_diff_launch_inputs(&embedded_review(), repo.path()).unwrap() {
            DiffLaunchInputs::Ready(s) => s,
            _ => panic!("expected Ready"),
        };
        let mut params = synth.params().to_vec();
        params.push("dry_run=true".to_string());

        let _ = crate::mission_launch::take_last_dry_run_report();
        let result = crate::mission_launch::launch("review", None, &params, None);
        let report = crate::mission_launch::take_last_dry_run_report();

        let short_circuit_broke = "launch went past its --dry-run short-circuit";
        assert!(
            !lms_calls.exists(),
            "the dry run called `lms` ({}): {short_circuit_broke}",
            std::fs::read_to_string(&lms_calls).unwrap_or_default().trim()
        );
        let exit = result.unwrap_or_else(|e| panic!("the panel's params must dry-run green: {e:#}"));
        assert_eq!(exit, 0);
        let report = report.unwrap_or_else(|| panic!("the dry run printed no plan: {short_circuit_broke}"));
        assert!(report.contains("[plan.sites]"), "the graph must mint the plan steps:\n{report}");
        for param in synth.params() {
            let (key, value) = param.split_once('=').unwrap();
            assert!(
                report.lines().any(|l| l == format!("  {key} = {value}")),
                "`{key}` must resolve to the value the panel synthesized:\n{report}"
            );
        }
        let minted = std::fs::read_dir(crate::crew::loader::missions_dir()).map(|rd| rd.count()).unwrap_or(0);
        assert_eq!(minted, 0, "a dry run must mint no mission");
    }

}
