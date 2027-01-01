//! `dispatch.unit` runs one planned unit; `dispatch.summary` folds every unit's outcome into the run's totals.
//! Tier 3 step kinds, so they live beside the crawl. Why: #2301, #1352.

use crate::crawl::plan::{Plan, ReadFileEntry, Site, Unit};
use anyhow::{anyhow, bail, ensure, Context, Result};
use darkmux_crew::dispatch::{CompactionDispatchArgs, DispatchOpts, DispatchResult};
use darkmux_crew::rules::{self, Rule};
use darkmux_crew::step_config::{crawl_identity, load_checked, non_blank, ConfigKind, DispatchUnitConfig};
use darkmux_crew::step_kinds::{CwdPolicy, Port, SeatClaim, StepKind, StepKindRegistry, StepOutcome, StepRunCtx};
use darkmux_crew::thermal_governor;
use darkmux_crew::types::{Step, Task};
use darkmux_types::session_id::{RunId, SessionId};
use darkmux_flow::payload::{RecordContext, RuleRef};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const DISPATCH_UNIT_KIND: &str = ConfigKind::DispatchUnit.id();
pub const DISPATCH_SUMMARY_KIND: &str = ConfigKind::DispatchSummary.id();


/// The one `create_finding` field this module rewrites; the rest are copied verbatim. Why: #2361.
const FINDING_FILE_KEY: &str = "file";

/// Counted apart from errors: a unit that ran out of room did not break. Why: #2193.
const UNIT_BUDGET_EXHAUSTED: &str = "unit_budget_exhausted";

/// The breaker's `STOP` file was there before this unit started, so it never dispatched. Why: #2454.
pub const THERMAL_STOP: &str = "thermal_stop";

/// A dispatch that failed with the operator's signal already seen. Checked as the draw fails, never later: the
/// flag never resets, so a later stop would relabel an ordinary failure. Why: #2593.
const INTERRUPTED_RESULT: &str = "interrupted";

/// The tests pin that a cut-off unit's error text contains this. Why: #2594.
#[cfg(test)]
use darkmux_crew::types::INTERRUPTED_MARKER;

/// Deliberately generous: it only bounds the worst case. Why: #2193.
const TURNS_PER_SITE: u32 = 3;
const MIN_UNIT_MAX_TURNS: u32 = 12;
/// Why: #2193.
const MAX_UNIT_MAX_TURNS: u32 = 40;
/// `config.no_progress_turns` overrides it; `0` turns the check off. Why: #2193.
const DEFAULT_NO_PROGRESS_TURNS: usize = 8;

/// Legal above this, but more likely a typo than an intention, so `run` warns. Why: #2310.
pub const UNIT_DRAWS_WARN_ABOVE: usize = 3;


/// Bump it when the shape changes; a reader fails by name on a missing required field. Why: #2301.
pub const UNIT_OUTCOME_SCHEMA_VERSION: &str = "1.1";

/// (#2302) ONE finding a unit's dispatch recorded, named by the key its
/// store answers to — the address a FOLLOW-ON step hands to `brief_refs`.
///
/// The key is `<execution id>/<emit_seq>`, exactly the form
/// [`darkmux_crew::findings::parse_key`] splits and
/// [`darkmux_crew::findings::load_at`] resolves: the unit's dispatch is one
/// execution, and `emit_seq` is the 1-based ordinal of the acceptance
/// within it, which is the finding file's own non-empty-line
/// ordinal (the runtime writes `emit_seq = count + 1` after appending).
/// Nothing is re-derived from the model's prose — `file`/`line`/`rule` are
/// copied off the record the crawl already stamps, so this carries no
/// interpretation of its own.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct FindingRef {
    /// `<execution>/<seq>` — the finding store's key.
    pub key: String,
    /// The same key with `/` replaced by `-`. A grown task's id suffix
    /// becomes part of a task id and a step id, and `/` in either would
    /// read as a path separator — so the config's `grow.id` names THIS
    /// field and `grow.config.brief_refs` names `key`.
    pub id: String,
    /// The file the finding names, source-relative (the container prefix
    /// already stripped), when it named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    /// The ONE rule id this finding was recorded under.
    pub rule: String,
    /// The materialized workspace root the unit was dispatched against —
    /// the same directory `dispatch.unit` mounts, so a create-mods step can
    /// name it as its `workdir` and see the very tree the finding cites.
    pub tree_root: String,
}

/// (#2301) What ONE `dispatch.unit` step produces, and the ONLY thing
/// `dispatch.summary` reads. A typed struct, not a JSON blob: the consumer
/// deserializes through it, so a producer that drifts fails at the read
/// naming the field rather than summarizing zeros.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct UnitOutcome {
    pub schema_version: String,
    /// The plan unit this step dispatched.
    pub unit: String,
    /// ONE rule id for a single-rule unit; `null` for a multi-rule read
    /// unit, whose `rules` lists them (the same convention every crawl
    /// payload uses).
    pub rule: Option<String>,
    pub source: String,
    /// `stop` | `unit_budget_exhausted` | `timeout` | `error` |
    /// `thermal_stop` (#2454 — the breaker's STOP file was present before
    /// this unit ever dispatched) — a `UnitOutcome` a unit's own dispatch
    /// wrote. Plus three the SUMMARY builds itself for a step that
    /// produced no `UnitOutcome` at all (see `errored_row`): `interrupted`
    /// (the step's status was `Abandoned` — `mission abort`/the
    /// phase-abandon backstop — OR `Error` with a dispatch failure that
    /// coincided with an observed operator interrupt, recovered from the
    /// step's own error text, #2593), `not_run` (still `Planned`/
    /// `Running` at summary time — never settled), and `empty` (#2603 —
    /// `Complete`, but recorded nothing; NOT `not_run`, because it did
    /// run).
    pub result: String,
    /// Accepted `create_finding` calls this unit's dispatch made.
    ///
    /// (#2302) A COUNT, and it keeps the name: the retired launcher's
    /// close payload carried `findings` as a number and readers are keyed
    /// on it. The findings themselves are named by [`Self::finding_refs`].
    pub findings: u64,
    /// `create_finding` calls the runtime REJECTED — engagement that did
    /// not become a finding, never folded into `findings`.
    pub findings_rejected: u64,
    pub wall_ms: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub model: Option<String>,
    pub out_dir: String,

    // Lenient on read: an older producer may not have written these. Why: #2301.
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub sha: String,
    #[serde(default)]
    pub rest_ms: u64,
    /// Why this unit did not produce numbers, when it did not: the step
    /// kind's own error text, as the scheduler recorded it. Present only on
    /// a row the summary built from an ERRORED step (#2301 review).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "unknown | null"))]
    pub detections: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "unknown | null"))]
    pub host: Option<Value>,
    /// (#2302) This unit's accepted findings, named by store key — one per
    /// `findings`, in the order the dispatch recorded them. Additive in
    /// schema 1.1; a 1.0 producer simply wrote none.
    #[serde(default)]
    pub finding_refs: Vec<FindingRef>,
}


/// `create_finding` has no argument for the confirm form, so the message has the model confirm first and put the
/// result in `why`. Why: #2310.
fn pattern_block(rule: &Rule) -> String {
    let mut out = format!(
        "<pattern name=\"{id}\">\nTitle: {title}\n\nReport a match when: {matches}\n\nDo NOT report when: {no_match}\n\nWhat evidence to cite: {evidence}\n\nHow to explain why: {why_hint}\n",
        id = rule.id,
        title = rule.title.as_deref().unwrap_or(&rule.id),
        matches = rule.matches.as_deref().unwrap_or(""),
        no_match = rule.no_match.as_deref().unwrap_or(""),
        evidence = rule.evidence.as_deref().unwrap_or(""),
        why_hint = rule.why_hint.as_deref().unwrap_or(""),
    );
    match rule.confirm {
        darkmux_crew::rules::ConfirmForm::Mod => {}
        darkmux_crew::rules::ConfirmForm::Search => {
            if let Some(recipe) = &rule.search {
                out.push_str(&format!(
                    "\nBefore you call create_finding for this pattern: this pattern is confirmed by SEARCHING, \
                     not by reasoning alone. {}Then, in `why`, list every instance the search returned \
                     (file:line for each) before explaining the match — a finding for this pattern with no \
                     search results named in `why` is incomplete.\n",
                    search_instruction(recipe),
                ));
            }
        }
        darkmux_crew::rules::ConfirmForm::Question => {
            // A `question` rule may also declare a `search`, run first to feed its answer. Why: #2310.
            if let Some(recipe) = &rule.search {
                out.push_str(&format!(
                    "\nBefore you answer the question below: {}List what you find in `why` before your \
                     answer — the question is answered FROM the search, not guessed.\n",
                    search_instruction(recipe),
                ));
            }
            if let Some(compare) = &rule.compare {
                out.push_str(&format!(
                    "\nBefore you call create_finding for this pattern: answer this question in one line, then \
                     put your answer AND its reasoning at the start of `why` — this pattern's finding is a \
                     QUESTION for the author, not a claim, so be honest that it is unconfirmed: {compare} Set the \
                     `answer` key to your one-word answer (`yes`, `no`, `partly`, or `cannot_tell`). If your answer \
                     is `no` or `cannot_tell`, do NOT call create_finding for this pattern at all — a negative or \
                     unconfirmable answer is not a finding, and every conversation you raise costs the author a \
                     click.\n",
                ));
            }
        }
    }
    out.push_str("</pattern>\n\n");
    out
}

/// `patterns` is empty when the search term is what the model just saw in the hunk; `note` then carries the
/// instruction alone. Why: #2310.
fn search_instruction(recipe: &darkmux_crew::rules::SearchRecipe) -> String {
    let note = recipe.note.as_deref().unwrap_or("");
    if recipe.patterns.is_empty() {
        format!("Run the `search` tool over the tree (not just the window you were given). {note} ")
    } else {
        format!(
            "Run the `search` tool once for each of these patterns over the tree (not just the window you were \
             given): {}. {note} ",
            recipe.patterns.iter().map(|p| format!("\"{p}\"")).collect::<Vec<_>>().join(", "),
        )
    }
}

fn render_sites(root: &str, source: &str, sites: &[Site]) -> String {
    // Full paths: one relative to the source does not resolve in the tree. Why: #1959.
    sites
        .iter()
        .map(|s| format!("- {root}/{source}/{}:{} (read lines {}-{})", s.file, s.line, s.start, s.end))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_files(root: &str, source: &str, files: &[ReadFileEntry]) -> String {
    files
        .iter()
        .map(|f| match f {
            ReadFileEntry::Whole(path) => format!("- {root}/{source}/{path}"),
            ReadFileEntry::Range { file, start, end } => {
                format!("- {root}/{source}/{file} (lines {start}-{end})")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keeps the wording of the first crawler workload (`crawl-error-discard.json`). `root` is where the sandbox sees
/// the tree. Why: #1959, #3112.
fn report_finding_instructions(root: &str) -> String {
    format!("\nFor each match, call `create_finding` with these five keys exactly: `file`, `line`, `pattern`, `evidence`, `why`. `file` must be the full path exactly as listed above, starting with `{root}/`. `evidence` must be the source line copied verbatim, and `line` must be where it appears.\n\nWhen you are done, say which files or sites you examined, which you did not get to, and whether you covered the whole scope.\n")
}

/// Model-facing: the words unit, ledger, corpus and packet never appear, since a clean-context model cannot ground
/// them. No `intent` renders no block at all. Why: #2310, #3953.
pub fn build_message(rules_by_id: &BTreeMap<String, Rule>, unit: &Unit, intent: Option<&str>) -> Result<String> {
    build_message_at(CONTAINER_TREE_ROOT, rules_by_id, unit, intent)
}

const CONTAINER_TREE_ROOT: &str = "/workspace";

/// Never the tree's host path, which names the user. Why: #3654.
pub(crate) fn tree_named(kind: Option<darkmux_sandbox::BackendKind>, tree_root: &Path) -> String {
    darkmux_crew::mission_config::workspace_paths::model_root(kind, tree_root).to_string()
}

/// In a container this is the frozen message, byte for byte. Why: #3112, #3654.
pub fn build_message_at(root: &str, rules_by_id: &BTreeMap<String, Rule>, unit: &Unit, intent: Option<&str>) -> Result<String> {
    let mut out = String::new();
    if let Some(text) = intent {
        out.push_str(&format!(
            "The stated intent for this change (a PR body or intent file) is:\n\n{text}\n\n"
        ));
    }
    push_scope(&mut out, root, rules_by_id, unit)?;
    out.push_str(&report_finding_instructions(root));
    Ok(out)
}

fn push_scope(out: &mut String, root: &str, rules_by_id: &BTreeMap<String, Rule>, unit: &Unit) -> Result<()> {
    let rule_for = |rule: &str| {
        rules_by_id.get(rule).ok_or_else(|| {
            anyhow!(
                "dispatch.unit: no rule resolved for id `{rule}`: the plan names a rule the current \
                 rule set no longer declares; re-plan this rule"
            )
        })
    };
    match unit {
        Unit::Site { rule, sites, source, .. } => {
            out.push_str(&pattern_block(rule_for(rule)?));
            out.push_str(&format!(
                "Your scope is these sites in `{root}/{source}`. For each, read lines noted below and decide whether the cited line matches the pattern. `read` numbers every line it returns as `N: content`, so the cited line is the one beginning `<line>: ` — do not count lines. Cite it as `file:line`. Sites:\n{}\n",
                render_sites(root, source, sites)
            ));
        }
        Unit::Read { rules: rule_ids, files, source, .. } => {
            for rid in rule_ids {
                out.push_str(&pattern_block(rule_for(rid)?));
            }
            out.push_str(&format!(
                "Your scope is these files in `{root}/{source}`. Read each one in full and apply every pattern above:\n{}\n",
                render_files(root, source, files)
            ));
        }
        Unit::Edge {
            rule,
            sites,
            source,
            library,
            package,
            pinned,
            library_version,
            library_surface,
            ..
        } => {
            out.push_str(&pattern_block(rule_for(rule)?));
            out.push_str(&format!(
                "Your scope is these import sites in `{root}/{source}`. `read` numbers every line it returns as `N: content`, so the cited line is the one beginning `<line>: `. Cite it as `file:line`.\n{}\n\n",
                render_sites(root, source, sites)
            ));
            out.push_str(&format!(
                "The library `{package}` at the version being examined is at `{root}/{library}`; its entry files and changelog are: {}. The consumer pins `{pinned}`; the library version is `{library_version}`.\n",
                surface_list(library_surface)
            ));
        }
    }
    Ok(())
}

fn surface_list(library_surface: &[String]) -> String {
    if library_surface.is_empty() { "(none)".to_string() } else { library_surface.join(", ") }
}


/// The one reliable sign that the watchdog killed the container, not some other failure. Why: #363.
fn watchdog_timeout_fired(stderr: &str) -> bool {
    stderr.contains(darkmux_crew::dispatch_internal::INACTIVITY_TIMEOUT_MARKER)
}

/// `(result, wall_ms, prompt_tokens, completion_tokens, model, detections, rest_ms, host)`.
type UnitDispatchOutcome = (String, u64, u64, u64, Option<String>, Option<Value>, u64, Option<Value>);

/// The token counts are the host's fold of this dispatch's trajectory, never a resume's. Why: #2992.
pub fn interpret_dispatch_result(unit_id: &str, res: &DispatchResult) -> UnitDispatchOutcome {
    let envelope: Option<Value> =
        if res.stdout.trim().starts_with('{') { serde_json::from_str(&res.stdout).ok() } else { None };
    if envelope.is_none() && !res.stdout.trim().is_empty() {
        let excerpt: String = res.stdout.chars().take(120).collect();
        eprintln!(
            "{}",
            darkmux_types::style::warn(&format!(
                "dispatch.unit: unit `{unit_id}` produced non-JSON stdout (expected a `--json` \
                 envelope): first 120 chars: {excerpt:?}"
            ))
        );
    }
    let timed_out = watchdog_timeout_fired(&res.stderr);
    let reported = envelope
        .as_ref()
        .and_then(|e| e.get("result"))
        .and_then(Value::as_str)
        .map(darkmux_trajectory::TerminalResult::parse);
    let result_label = match reported {
        Some(darkmux_trajectory::TerminalResult::Stop) => "stop".to_string(),
        // Before the `timed_out` arms: a watchdog kill after the turn cap is still a budget exhaustion. Why: #2193.
        Some(darkmux_trajectory::TerminalResult::MaxTurns) => UNIT_BUDGET_EXHAUSTED.to_string(),
        Some(_) if timed_out => "timeout".to_string(),
        Some(_) => "error".to_string(),
        None if timed_out => "timeout".to_string(),
        None => {
            if res.exit_code == 0 {
                "stop".to_string()
            } else {
                "error".to_string()
            }
        }
    };
    let num = |e: &Option<Value>, p: &str| e.as_ref().and_then(|e| e.pointer(p)).and_then(Value::as_u64).unwrap_or(0);
    let model =
        envelope.as_ref().and_then(|e| e.pointer("/metrics/model")).and_then(Value::as_str).map(String::from);
    (
        result_label,
        num(&envelope, "/metrics/wall_ms"),
        num(&envelope, "/metrics/prompt_tokens"),
        num(&envelope, "/metrics/completion_tokens"),
        model,
        envelope.as_ref().and_then(|e| e.get("detections")).cloned(),
        num(&envelope, "/metrics/rest_ms"),
        // Absent, not zeroed, when the sampler never got a reading. Why: #2107.
        envelope.as_ref().and_then(|e| e.get("host")).cloned(),
    )
}


fn unit_site_count(unit: &Unit) -> usize {
    match unit {
        Unit::Site { sites, .. } | Unit::Edge { sites, .. } => sites.len(),
        Unit::Read { files, .. } => files.len(),
    }
}

/// A default, not a mandate: an operator's own `runtime.max_turns` wins. Why: #2193.
pub fn default_unit_max_turns(unit: &Unit) -> u32 {
    let sites = unit_site_count(unit).max(1) as u32;
    sites.saturating_mul(TURNS_PER_SITE).clamp(MIN_UNIT_MAX_TURNS, MAX_UNIT_MAX_TURNS)
}

/// Progress is a `create_finding` attempt, accepted or not, or a read of a new path. Why: #2193.
pub fn unit_hit_no_progress_bound(fold: &darkmux_trajectory::TrajectoryFold, n: usize) -> bool {
    if n == 0 {
        return false;
    }
    let mut by_turn: BTreeMap<u64, bool> = BTreeMap::new();
    let mut read_paths_seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for t in &fold.tools {
        let entry = by_turn.entry(t.seq).or_insert(false);
        match t.name.as_str() {
            "create_finding" => *entry = true,
            "read" => {
                if let Some(path) = serde_json::from_str::<Value>(&t.args)
                    .ok()
                    .and_then(|a| a.get("path").and_then(Value::as_str).map(str::to_string))
                {
                    if read_paths_seen.insert(path) {
                        *entry = true;
                    }
                }
            }
            _ => {}
        }
    }
    if by_turn.len() < n {
        return false;
    }
    by_turn.values().rev().take(n).all(|progressed| !progressed)
}

/// A best-effort count for the operator; nothing correct rests on it. Why: #1959.
pub fn count_rejected_create_findings(fold: &darkmux_trajectory::TrajectoryFold) -> usize {
    fold.tools.iter().filter(|t| t.name == "create_finding" && !t.ok).count()
}


/// Only stamps provenance: the dispatch resolves its own profile, and an unresolvable registry never fails the
/// unit. Why: #2188.
pub struct CrawlerSeat {
    pub model: Option<String>,
    pub locality: &'static str,
    pub profile_name: Option<String>,
}

/// `role` is the Task's own `role_id`, never assumed to be `crawler`. Why: #2310.
pub fn resolve_crawler_seat(role: &str) -> CrawlerSeat {
    let unresolved = || CrawlerSeat { model: None, locality: "unknown", profile_name: None };
    let Ok(loaded) = darkmux_profiles::profiles::load_registry(None) else {
        return unresolved();
    };
    let Some(role_def) = darkmux_crew::loader::load_roles().ok().and_then(|rs| rs.into_iter().find(|r| r.id == role))
    else {
        return unresolved();
    };
    // The resolver the dispatch itself routes on, so the stamp names the model that runs. Why: #2902.
    let mapped = darkmux_types::config_access::role_profile(role);
    match darkmux_crew::target::resolve_in(&loaded.registry, &role_def, None, mapped, false) {
        Ok(darkmux_crew::target::Resolution::Target(t)) => CrawlerSeat {
            model: Some(t.model.id.clone()),
            locality: if t.is_managed() { "local" } else { "endpoint" },
            profile_name: Some(t.profile_name.clone()),
        },
        Ok(darkmux_crew::target::Resolution::NoModel { profile_name, .. }) => {
            CrawlerSeat { model: None, locality: "unknown", profile_name: Some(profile_name) }
        }
        Ok(darkmux_crew::target::Resolution::NoProfile { .. }) | Err(_) => unresolved(),
    }
}


/// When `pattern` names none of the unit's rules, the first stands in and the pattern is returned. Why: #1959.
pub fn finding_rule_for(pattern: Option<&str>, rule_ids: &[String]) -> (String, Option<String>) {
    if let [only] = rule_ids {
        return (only.clone(), None);
    }
    let wanted = pattern.map(str::trim).unwrap_or("");
    if let Some(hit) = rule_ids.iter().find(|r| r.eq_ignore_ascii_case(wanted)) {
        return (hit.clone(), None);
    }
    (
        rule_ids.first().cloned().unwrap_or_default(),
        if wanted.is_empty() { None } else { Some(wanted.to_string()) },
    )
}

/// Shared with the finding store's writer, so both record the same path. Why: #2361.
use darkmux_crew::findings::strip_source_prefix_under;

/// The finding store is the durable record. This copy is for an operator to read, so a failed write only warns, and
/// the count holds even when no key can be named. Why: #2302, #2360.
fn readback_findings(
    ctx: &UnitContext,
    out_dir: &Path,
    into: &Path,
    model: Option<&str>,
    session: &SessionId,
    execution: Option<&darkmux_types::execution_id::ExecutionId>,
) -> (usize, Vec<FindingRef>) {
    let Some(body) = darkmux_crew::dispatch_internal::read_out_dir_text(out_dir, ".darkmux-runtime/findings.jsonl") else {
        return (0, Vec::new());
    };
    // A finding is filed under its execution's id; without one it is counted and never addressed. Why: #2302.
    let session_id = session.wire();
    let execution_key = execution.map(darkmux_types::execution_id::ExecutionId::to_string);
    let mut refs: Vec<FindingRef> = Vec::new();
    let mut found = 0usize;
    let mut buf = String::new();
    // Counts non-empty lines, not parsed ones, because the runtime derives `emit_seq` that way. Why: #3953.
    for (idx, line) in body.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        let seq = idx as u64 + 1;
        let Ok(mut rec) = serde_json::from_str::<Value>(line) else { continue };
        found += 1;
        if let Some(obj) = rec.as_object_mut() {
            let raw_file = obj.get(FINDING_FILE_KEY).and_then(Value::as_str).unwrap_or("").to_string();
            obj.insert("file_raw".to_string(), json!(raw_file));
            obj.insert(FINDING_FILE_KEY.to_string(), json!(strip_source_prefix_under(Some(&ctx.tree_seen), &ctx.source, &raw_file)));
            obj.insert("workspace".to_string(), json!(ctx.workspace));
            obj.insert("unit".to_string(), json!(ctx.unit_id));
            obj.insert("source".to_string(), json!(ctx.source));
            obj.insert("sha".to_string(), json!(ctx.sha));
            // ONE id, never the unit's list: the hook receiver keys a finding on it and refuses an array. Why: #1959.
            let pattern = obj.get("pattern").and_then(Value::as_str).map(str::to_string);
            let (rule_id, unmatched) = finding_rule_for(pattern.as_deref(), &ctx.rule_ids);
            obj.insert("rule".to_string(), json!(rule_id));
            obj.insert("rules".to_string(), json!(ctx.rule_ids));
            if let Some(u) = unmatched {
                obj.insert("rule_unmatched_pattern".to_string(), json!(u));
            }
            obj.insert("session_id".to_string(), json!(session_id));
            if let Some(m) = model {
                obj.insert("model".to_string(), json!(m));
            }
            if let Some(execution_key) = &execution_key {
                let key = format!("{execution_key}/{seq}");
                refs.push(FindingRef {
                    id: key.replace('/', "-"),
                    key,
                    file: obj.get(FINDING_FILE_KEY).and_then(Value::as_str).map(str::to_string),
                    line: obj.get("line").and_then(Value::as_u64),
                    rule: rule_id.clone(),
                    tree_root: ctx.tree_root.display().to_string(),
                });
            }
        }
        buf.push_str(&serde_json::to_string(&rec).unwrap_or_default());
        buf.push('\n');
    }
    if !buf.is_empty() {
        if let Err(e) = std::fs::write(into, buf) {
            eprintln!(
                "{}",
                darkmux_types::style::warn(&format!("dispatch.unit: writing {}: {e:#}", into.display()))
            );
        }
    }
    (found, refs)
}


/// The seam a test replaces. `Send + Sync` because the scheduler runs steps on worker threads. Why: #2301.
pub type UnitDispatchFn = Arc<dyn Fn(DispatchOpts) -> Result<DispatchResult> + Send + Sync>;

pub struct DispatchUnitStepKind {
    dispatch: UnitDispatchFn,
}

impl DispatchUnitStepKind {
    pub fn production() -> Self {
        Self { dispatch: Arc::new(darkmux_crew::dispatch::dispatch) }
    }
    pub fn with_dispatch(f: UnitDispatchFn) -> Self {
        Self { dispatch: f }
    }
}

#[derive(Debug, Clone)]
pub struct UnitStepConfig {
    /// A `ref`, a path, or inline JSON: read it through `Output<Plan>`, never open it. Why: #2301.
    pub plan: String,
    pub unit: String,
    pub rule: Option<String>,
    pub no_progress_turns: usize,
    pub timeout_seconds: Option<u32>,
    /// The diff's stated intent, rendered into the unit's message. Why: #2310.
    pub intent_file: Option<PathBuf>,
    /// Each draw past the first gets its own session and out dir: the finding store is write-once per key, so a shared
    /// session would lose the second draw's findings. Why: #2357.
    pub draws: usize,
}

impl UnitStepConfig {
    pub fn from_step(step: &Step) -> Result<Self> {
        let cfg: DispatchUnitConfig = load_checked(step, ConfigKind::DispatchUnit)?;
        let plan = cfg.plan;
        let unit = cfg.unit;
        let no_progress_turns = match cfg.no_progress_turns {
            Some(n) => n.as_usize().context("no_progress_turns does not fit usize")?,
            None => DEFAULT_NO_PROGRESS_TURNS,
        };
        // A `--param` value arrives as text; a blank one reads as absent. Why: #2595.
        let timeout_seconds = cfg.timeout_seconds.and_then(|t| t.0).map(|n| n.saturating_u32());
        // An unresolved `{{intent_file}}` renders as `""`, which means absent, not a path to read. Why: #2310.
        let intent_file = non_blank(cfg.intent_file).map(PathBuf::from);
        // A `--param` value arrives as text; its bounds were checked when the config loaded. Why: #2310.
        let draws = match cfg.draws {
            None => 1,
            Some(n) => n.as_usize().context("draws does not fit usize")?,
        };
        Ok(Self { plan, unit, rule: cfg.rule, no_progress_turns, timeout_seconds, intent_file, draws })
    }
}

struct UnitContext {
    workspace: String,
    unit_id: String,
    source: String,
    sha: String,
    rule_ids: Vec<String>,
    /// Lets a finding, and a mod answering it, name the site it sat in. Why: #2265.
    sites: Value,
    session_id: SessionId,
    /// The PARENT of the unit's source tree, so the `<source>/` paths in the message resolve. Why: #1959.
    tree_root: PathBuf,
    /// Where the sandbox sees `tree_root`: findings map back from it. Why: #3112.
    tree_seen: String,
    /// How the brief names `tree_root` to its model. Why: #3654.
    tree_named: String,
    /// The read `tree_seen` came from, so the unit runs where its message says. Why: #3112.
    sandbox: Result<darkmux_sandbox::Selection, String>,
}

/// `rule_segment` keeps two rules' `u-0001` from sharing a session, a container name and finding keys. Why: #2383.
fn unit_context(the_plan: &Plan, unit: &Unit, run: &RunId, role_id: &str, rule_segment: &str) -> Result<UnitContext> {
    // The id is a folder and a file name under the mission directory. Why: #3741.
    darkmux_crew::mission_config::validate_id(&format!("`{DISPATCH_UNIT_KIND}`: unit id"), unit.id())?;
    let source = match unit {
        Unit::Site { source, .. } | Unit::Read { source, .. } | Unit::Edge { source, .. } => source.clone(),
    };
    let ps = the_plan.sources.iter().find(|s| s.id == source).ok_or_else(|| {
        anyhow!(
            "`{DISPATCH_UNIT_KIND}`: unit `{}` names source `{source}`, which the plan's `sources` \
             list does not declare: re-plan this rule",
            unit.id()
        )
    })?;
    // Every finding is stamped with the sha, and the tracker keys sightings on it. Why: #2313.
    if ps.sha.trim().is_empty() {
        bail!(
            "`{DISPATCH_UNIT_KIND}`: unit `{}` names source `{source}`, whose plan entry records an \
             empty sha: a finding stamped with no sha is unversioned; re-plan this rule",
            unit.id()
        );
    }
    let tree_root = ps.tree.parent().map(Path::to_path_buf).ok_or_else(|| {
        anyhow!(
            "`{DISPATCH_UNIT_KIND}`: unit `{}` names source `{source}`, whose recorded tree `{}` has \
             no parent to mount as the workspace root",
            unit.id(),
            ps.tree.display()
        )
    })?;
    // Every source under this root, not only the unit's own: an edge unit reads two, and any unit can open a sibling.
    // Why: #3188.
    for mounted in the_plan.sources.iter().filter(|s| s.tree.parent() == Some(tree_root.as_path())) {
        let actual = darkmux_crew::workspace_spec::tree_head(&mounted.tree);
        if actual.as_deref() != Some(mounted.sha.as_str()) {
            bail!(
                "`{DISPATCH_UNIT_KIND}`: unit `{}`: the plan recorded source `{}` at {}, but its tree `{}` \
                 holds {} — reviewing it would anchor every finding to the wrong code. The tree was \
                 replaced or removed after this plan was written: re-plan this rule",
                unit.id(),
                mounted.id,
                mounted.sha,
                mounted.tree.display(),
                actual.as_deref().unwrap_or("no checkout")
            );
        }
    }
    let sandbox = darkmux_sandbox::selection();
    Ok(UnitContext {
        workspace: the_plan.workspace.clone(),
        unit_id: unit.id().to_string(),
        source,
        sha: ps.sha.clone(),
        rule_ids: unit_rules(unit),
        sites: planned_sites(unit),
        session_id: SessionId::adhoc(run.clone(), role_id, format!("{rule_segment}-{}", unit.id())),
        tree_seen: darkmux_sandbox::seen_at(sandbox.as_ref().ok().map(|s| s.kind), &tree_root, CONTAINER_TREE_ROOT),
        tree_named: tree_named(sandbox.as_ref().ok().map(|s| s.kind), &tree_root),
        tree_root,
        sandbox,
    })
}

/// A whole-file read has no span and contributes none. Why: #2265.
fn planned_sites(u: &Unit) -> Value {
    let span = |file: &str, start: usize, end: usize| json!({"file": file, "start": start, "end": end});
    match u {
        Unit::Site { sites, .. } | Unit::Edge { sites, .. } => {
            Value::Array(sites.iter().map(|s| span(&s.file, s.start, s.end)).collect())
        }
        Unit::Read { files, .. } => Value::Array(
            files
                .iter()
                .filter_map(|f| match f {
                    ReadFileEntry::Range { file, start, end } => Some(span(file, *start, *end)),
                    ReadFileEntry::Whole(_) => None,
                })
                .collect(),
        ),
    }
}

pub fn unit_rules(u: &Unit) -> Vec<String> {
    match u {
        Unit::Site { rule, .. } | Unit::Edge { rule, .. } => vec![rule.clone()],
        Unit::Read { rules, .. } => rules.clone(),
    }
}

/// Absent for a multi-rule read unit, whose findings name their own `pattern`. Why: #1959.
fn single_rule(rule_ids: &[String]) -> Option<RuleRef> {
    single_rule_id(rule_ids).map(RuleRef::One)
}

fn single_rule_id(rule_ids: &[String]) -> Option<String> {
    match rule_ids {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// Unit ids restart at `u-0001` for each rule, so the rule keeps two units' files apart. An empty or unsafe id is
/// refused here because nothing downstream checks this path component. Why: #2360.
fn unit_rule_dir(declared: Option<&str>, rule_ids: &[String]) -> Result<String> {
    let dir = declared.map(str::to_string).or_else(|| single_rule_id(rule_ids)).unwrap_or_else(|| rule_ids.join("+"));
    ensure!(
        !dir.is_empty(),
        "`{DISPATCH_UNIT_KIND}`: could not resolve a rule for this unit's on-disk path - `config.rule` is unset and the plan unit names no rule id; refusing rather than reverting to the pre-#2360 colliding `units/<unit_id>` layout"
    );
    if let Some(part) = rules::first_unsafe_rule_part(&dir) {
        bail!("`{DISPATCH_UNIT_KIND}`: rule id `{part}` (from `{dir}`) is not a safe path component: {}", rules::SAFE_RULE_ID_SHAPE);
    }
    Ok(dir)
}

/// Stamped by the host, never the model, so a reader knows how the finding was to be confirmed. Why: #2310.
fn single_confirm(rules_by_id: &BTreeMap<String, Rule>, rule_ids: &[String]) -> Option<String> {
    let rule = single_rule_id(rule_ids).and_then(|id| rules_by_id.get(&id))?;
    Some(
        match rule.confirm {
            darkmux_crew::rules::ConfirmForm::Mod => "mod",
            darkmux_crew::rules::ConfirmForm::Search => "search",
            darkmux_crew::rules::ConfirmForm::Question => "question",
        }
        .to_string(),
    )
}

impl StepKind for DispatchUnitStepKind {
    fn id(&self) -> &'static str {
        DISPATCH_UNIT_KIND
    }

    fn display_name(&self) -> &'static str {
        "Crawl unit"
    }

    /// Port labels are the wrapper kinds. Why: #2301.
    fn requires(&self) -> &'static [Port] {
        const PORTS: [Port; 1] = [Port::data(darkmux_crew::step_output::labels::PLAN)];
        &PORTS
    }

    /// A literal `config.plan` stands in for a producer task. Why: #2312.
    fn config_supplies(&self) -> &'static [(&'static str, &'static str)] {
        &[(darkmux_crew::step_output::labels::PLAN, "plan")]
    }

    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 1] = [Port::data(darkmux_crew::step_output::labels::UNIT_OUTCOME)];
        &PORTS
    }

    /// Resolves the seat exactly as the dispatch will, so the wave leases the model it uses. Why: #2321, #2394.
    fn seat(
        &self,
        step: &Step,
        task: &Task,
        _input: &BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        darkmux_crew::step_kinds::resolve_local_seat(
            task.role_id.as_deref().unwrap_or("crawler"),
            None,
            None,
            &format!("step:{}", step.id),
        )
    }

    /// Spawns no subprocess. Why: #2577.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    fn run(&self, step: &Step, task: &Task, _input: &BTreeMap<String, String>, run_ctx: &StepRunCtx) -> Result<StepOutcome> {
        let cfg = UnitStepConfig::from_step(step)?;
        // Said now, so a typo does not first show up on the wall clock. Why: #2310.
        if cfg.draws > UNIT_DRAWS_WARN_ABOVE {
            eprintln!(
                "[darkmux] step `{}`: draws is {} — above {UNIT_DRAWS_WARN_ABOVE}, this unit will be \
                 dispatched {} times and cost {}x one run's wall clock and tokens.",
                step.id, cfg.draws, cfg.draws, cfg.draws
            );
        }
        let mission_id = mission_of(run_ctx)?;
        let run_dir = darkmux_crew::loader::missions_dir().join(mission_id);

        let the_plan = darkmux_crew::step_output::Output::<Plan>::read(
            &cfg.plan,
            darkmux_crew::step_output::labels::PLAN,
        )
        .with_context(|| format!("`{DISPATCH_UNIT_KIND}`: step `{}` reading its plan", step.id))?
        .body;
        let unit = the_plan.units.iter().find(|u| u.id() == cfg.unit).ok_or_else(|| {
            anyhow!(
                "`{DISPATCH_UNIT_KIND}`: the plan has no unit `{}` (it holds {} unit(s)): the step's \
                 `unit` must name one the plan it points at actually planned",
                cfg.unit,
                the_plan.units.len()
            )
        })?;
        let rule_dir = unit_rule_dir(cfg.rule.as_deref(), &unit_rules(unit))?;
        // The Task's own `role_id`: review's units run as `reviewer`. Why: #2310.
        let role_id = task.role_id.clone().unwrap_or_else(|| "crawler".to_string());
        let ctx = unit_context(&the_plan, unit, run_ctx.run_id(), &role_id, &rule_dir)?;

        // Stops only the NEXT unit; the runtime paces a running one. The path comes from the shared function and is never
        // re-joined here. Why: #2454, #2157.
        let stop_probe_ctx = RecordContext {
            workspace: Some(ctx.workspace.clone()),
            unit: Some(ctx.unit_id.clone()),
            ..RecordContext::default()
        };
        if let Some(stop_path) = thermal_governor::stop_file_path_from_record_context(Some(&stop_probe_ctx)) {
            // Scoped to the run that wrote it: nothing deletes this file, so presence alone would block later crawls.
            // Why: #2473.
            if let Some(hold) = thermal_governor::stop_hold_for_mission(&stop_path, mission_id) {
                // The file is invisible otherwise, so the message must say how to get unstuck. Why: #2473.
                let remedy = match hold.scope {
                    thermal_governor::StopHold::ThisMission => format!(
                        "let the machine cool, then launch the crawl again — a new mission is not \
                         bound by this run's stop; to clear it by hand: rm {}",
                        stop_path.display()
                    ),
                    thermal_governor::StopHold::Unattributed => format!(
                        "this STOP file names no mission (a hand-written one, or one from a build \
                         older than #2454), so EVERY crawl on this workspace will keep skipping \
                         until it is removed: rm {}",
                        stop_path.display()
                    ),
                };
                // What the file says happened: an episode-count stop is not a breaker trip. Why: #2774.
                let what = hold.what_happened();
                eprintln!(
                    "{}",
                    darkmux_types::style::warn(&format!(
                        "`{DISPATCH_UNIT_KIND}`: unit `{}` skipped: {what}, and its STOP file is \
                         present at {}; this unit was never dispatched. {remedy}",
                        ctx.unit_id,
                        stop_path.display()
                    ))
                );
                let outcome_record = UnitOutcome {
                    schema_version: UNIT_OUTCOME_SCHEMA_VERSION.to_string(),
                    unit: ctx.unit_id.clone(),
                    rule: single_rule_id(&ctx.rule_ids),
                    source: ctx.source.clone(),
                    result: THERMAL_STOP.to_string(),
                    findings: 0,
                    findings_rejected: 0,
                    wall_ms: 0,
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    model: None,
                    out_dir: String::new(),
                    rules: ctx.rule_ids.clone(),
                    workspace: ctx.workspace.clone(),
                    sha: ctx.sha.clone(),
                    rest_ms: 0,
                    reason: Some(format!(
                        "{what} — STOP file present at {}. {remedy}",
                        stop_path.display()
                    )),
                    detections: None,
                    host: None,
                    finding_refs: Vec::new(),
                };
                return Ok(StepOutcome {
                    output: darkmux_crew::step_output::Output::wrap(
                        darkmux_crew::step_output::labels::UNIT_OUTCOME,
                        outcome_record,
                        darkmux_crew::step_output::Producer::of(mission_id, &task.id, &step.id),
                    )
                    .to_output_string()?,
                    flow_records: Vec::new(),
                    degraded: None,
                });
            }
        }

        // A silent mismatch would stamp every finding with the wrong rule, the key the tracker dedups on. Why: #1959.
        if let Some(declared) = &cfg.rule {
            if !ctx.rule_ids.iter().any(|r| r == declared) {
                bail!(
                    "`{DISPATCH_UNIT_KIND}`: step config names rule `{declared}`, but plan unit `{}` \
                     names {:?}: the step and the plan disagree about what this unit is for",
                    ctx.unit_id,
                    ctx.rule_ids
                );
            }
        }

        let (rules_vec, warnings) = rules::resolve_default(&ctx.rule_ids)?;
        for w in warnings.iter().filter(|w| ctx.rule_ids.iter().any(|r| w.contains(r.as_str()))) {
            eprintln!("{}", darkmux_types::style::warn(&format!("dispatch.unit: {w}")));
        }
        let rules_by_id: BTreeMap<String, Rule> = rules_vec.into_iter().map(|r| (r.id.clone(), r)).collect();
        // Warns and never fails the unit, like every optional input here. Why: #2310.
        let intent_text = cfg.intent_file.as_ref().and_then(|p| match std::fs::read_to_string(p) {
            Ok(text) => Some(text),
            Err(e) => {
                eprintln!(
                    "{}",
                    darkmux_types::style::warn(&format!("dispatch.unit: reading intent_file {}: {e}", p.display()))
                );
                None
            }
        });
        let message = build_message_at(&ctx.tree_named, &rules_by_id, unit, intent_text.as_deref())?;

        // Made before the dispatch, so the dir is known even when the dispatch returns `Err`. Why: #2153.
        let unit_dir = run_dir.join("units").join(&rule_dir).join(&ctx.unit_id);
        std::fs::create_dir_all(&unit_dir).with_context(|| format!("creating {}", unit_dir.display()))?;
        let host_out = unit_dir.join("out");

        let seat = resolve_crawler_seat(&role_id);

        // The first draw keeps the unit's own session and out dir; one that does not converge ends the step. Why: #2357.
        let mut total_wall_ms = 0u64;
        let mut total_prompt_tokens = 0u64;
        let mut total_completion_tokens = 0u64;
        let mut total_findings = 0u64;
        let mut total_rejected = 0u64;
        // Tagged with its draw, because only a LATER draw's repeat is a duplicate. Why: #2379.
        let mut all_finding_refs: Vec<(usize, FindingRef)> = Vec::new();
        let mut last_result = String::new();
        // The unit's result reads its worst draw, not its last. Why: #3039.
        let mut any_draw_cut = false;
        let mut last_model: Option<String> = None;
        let mut last_detections = None;
        let mut last_rest_ms = 0u64;
        let mut last_host = None;

        // No draw starts after the run's stop. Why: #3646.
        let mut draws_ran = 0usize;
        for draw in (0..cfg.draws).take_while(no_stop_yet) {
            draws_ran += 1;
            let (draw_session_id, draw_host_out) = if draw == 0 {
                (ctx.session_id.clone(), host_out.clone())
            } else {
                (
                    SessionId::adhoc(
                        run_ctx.run_id().clone(),
                        &role_id,
                        format!("{rule_dir}-{}-d{}", ctx.unit_id, draw + 1),
                    ),
                    unit_dir.join(format!("out-d{}", draw + 1)),
                )
            };
            let started = std::time::Instant::now();
            let opts = DispatchOpts {
                declared_runtimes: Default::default(),
                model_endpoint_only: false,
                workdir_git_writable: false,
                // For the findings only: `record_context` rides every flow record of the dispatch. Why: #2265.
                finding_sites: Some(ctx.sites.clone()),
                // Work never runs on the utility model. Why: #2914.
                allow_utility_model: false,
                remote_origin: None,
                live_channel: true,
                brief_refs: Vec::new(),
                role_id: role_id.clone(),
                message: message.clone(),
                session: draw_session_id.clone(),
                // Bounds only the tool-less paths; `timeout_override_seconds` bounds a container run. Why: #2542.
                timeout_seconds: cfg.timeout_seconds.unwrap_or(600),
                skip_preflight: false,
                json: true,
                // A worktree of a mirror outside this mount, so git does not work inside the dispatch; its preflight
                // tells the operator and the model. Why: #2294.
                workdir: Some(ctx.tree_root.clone()),
                phase_id: Some(task.phase_id.clone()),
                machine: None,
                wait: true,
                compaction: CompactionDispatchArgs::default(),
                profile_name: None,
                config_path: None,
                force_container: false,
                max_completion_tokens: None,
                image: None,
                sandbox: Some(ctx.sandbox.clone()),
                model_base_url_override: None,
                step_id: Some(step.id.clone()),
                project_role_commit: None,
                system_prompt_override: None,
                lab_inputs: None,
                workspace_read_only: true,
                host_out: Some(draw_host_out.clone()),
                // Resume is the scheduler's step-output reuse. Why: #2301.
                resume_from: None,
                max_turns_override: Some(default_unit_max_turns(unit)),
                // The only field a container run reads; `None` keeps the standing inactivity setting. Why: #2542.
                timeout_override_seconds: cfg.timeout_seconds,
                // What the runtime cannot know: the host tailer merges it into every record of this dispatch. Why: #1959.
                record_context: Some(RecordContext {
                    // Set only off `/workspace`, so a Docker run's records are unchanged. Why: #3112.
                    root: darkmux_crew::findings::host_root(Some(&ctx.tree_seen)).map(str::to_string),
                    workspace: Some(ctx.workspace.clone()),
                    source: Some(ctx.source.clone()),
                    sha: Some(ctx.sha.clone()),
                    rule: single_rule(&ctx.rule_ids),
                    rules: Some(ctx.rule_ids.clone()),
                    // Stamped by the host, never supplied by the model. Why: #2310.
                    confirm: single_confirm(&rules_by_id, &ctx.rule_ids),
                    unit: Some(ctx.unit_id.clone()),
                    model: seat.model.clone(),
                    locality: Some(seat.locality.to_string()),
                    profile: seat.profile_name.clone(),
                    ..RecordContext::default()
                }),
            };

            let outcome = (self.dispatch)(opts);
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let (mut result, wall_ms, prompt_tokens, completion_tokens, model, detections, rest_ms, host) =
                draw_outcome(&ctx.unit_id, &outcome, elapsed_ms);

            // Only over a clean `"stop"`: `error` and `timeout` say more. Read from the dispatch's own fold, never the
            // model-writable out-dir. Why: #2193.
            let out_dir = outcome.as_ref().ok().and_then(|r| r.out_dir.clone());
            let execution = outcome.as_ref().ok().and_then(|r| r.execution.clone());
            let fold = outcome.as_ref().ok().and_then(|r| r.trajectory.as_ref());
            if result == "stop" && fold.is_some_and(|f| unit_hit_no_progress_bound(f, cfg.no_progress_turns)) {
                result = UNIT_BUDGET_EXHAUSTED.to_string();
            }

            let exclusions = fold.map(count_rejected_create_findings).unwrap_or(0);
            // Named by rule, so two rules' `u-0001` do not share this file. Why: #2360.
            let readback_into = if draw == 0 {
                run_dir.join(format!("{rule_dir}.{}.findings.jsonl", ctx.unit_id))
            } else {
                run_dir.join(format!("{rule_dir}.{}.findings.jsonl.d{}", ctx.unit_id, draw + 1))
            };
            let (findings, finding_refs) = match &out_dir {
                Some(d) => readback_findings(&ctx, d, &readback_into, model.as_deref(), &draw_session_id, execution.as_ref()),
                None => (0, Vec::new()),
            };

            total_wall_ms += wall_ms;
            total_prompt_tokens += prompt_tokens;
            total_completion_tokens += completion_tokens;
            total_findings += findings as u64;
            total_rejected += exclusions as u64;
            all_finding_refs.extend(finding_refs.into_iter().map(|r| (draw, r)));
            last_result = result.clone();
            any_draw_cut |= result == UNIT_BUDGET_EXHAUSTED;
            last_model = model.clone();
            last_detections = detections;
            last_rest_ms = rest_ms;
            last_host = host;

            // A unit that did not converge fails its step; a budget-exhausted one completes. Why: #2193.
            if result != "stop" && result != UNIT_BUDGET_EXHAUSTED {
                let detail = match &outcome {
                    Err(e) => format!("{e:#}"),
                    Ok(_) => format!("dispatch ended `{result}`"),
                };
                let partial = UnitOutcome {
                    schema_version: UNIT_OUTCOME_SCHEMA_VERSION.to_string(),
                    unit: ctx.unit_id.clone(),
                    rule: single_rule_id(&ctx.rule_ids),
                    source: ctx.source.clone(),
                    result: result.clone(),
                    findings: total_findings,
                    findings_rejected: total_rejected,
                    wall_ms: total_wall_ms,
                    prompt_tokens: total_prompt_tokens,
                    completion_tokens: total_completion_tokens,
                    model: last_model.clone(),
                    out_dir: host_out.display().to_string(),
                    rules: ctx.rule_ids.clone(),
                    workspace: ctx.workspace.clone(),
                    sha: ctx.sha.clone(),
                    rest_ms: last_rest_ms,
                    reason: None,
                    detections: last_detections.clone(),
                    host: last_host.clone(),
                    finding_refs: dedup_across_draws(cfg.draws, all_finding_refs),
                };
                return Err(anyhow!(
                    "`{DISPATCH_UNIT_KIND}`: unit `{}` ended `{result}` on draw {} of {}: {detail} (outcome: {})",
                    ctx.unit_id,
                    draw + 1,
                    cfg.draws,
                    serde_json::to_string(&partial).unwrap_or_default()
                ));
            }
        }

        // The create-mods phase grows one coder task per ref, so a duplicate would dispatch twice. Why: #2357.
        let finding_refs = dedup_across_draws(cfg.draws, all_finding_refs);

        let outcome_record = UnitOutcome {
            schema_version: UNIT_OUTCOME_SCHEMA_VERSION.to_string(),
            unit: ctx.unit_id.clone(),
            rule: single_rule_id(&ctx.rule_ids),
            source: ctx.source.clone(),
            result: unit_result(any_draw_cut, last_result),
            findings: total_findings,
            findings_rejected: total_rejected,
            wall_ms: total_wall_ms,
            prompt_tokens: total_prompt_tokens,
            completion_tokens: total_completion_tokens,
            model: last_model,
            out_dir: host_out.display().to_string(),
            rules: ctx.rule_ids.clone(),
            workspace: ctx.workspace.clone(),
            sha: ctx.sha.clone(),
            rest_ms: last_rest_ms,
            reason: None,
            // An omitted key reads as "never sampled", a null as "sampled zero". Why: #2107.
            detections: last_detections,
            host: last_host,
            finding_refs,
        };

        let degraded = unit_degraded_reason(&outcome_record.unit, &outcome_record.result);

        unit_step_outcome(
            outcome_record,
            degraded,
            (draws_ran, cfg.draws),
            darkmux_crew::step_output::Producer::of(mission_id, &task.id, &step.id),
        )
    }
}

fn no_stop_yet(_draw: &usize) -> bool {
    !darkmux_crew::step_stop::is_stopped()
}

/// When a stop kept some draws from starting, an `Err` carrying the interrupt marker: the scheduler abandons the
/// step and the summary counts it interrupted. Why: #3646.
fn unit_step_outcome(
    mut record: UnitOutcome,
    degraded: Option<String>,
    (draws_ran, draws): (usize, usize),
    producer: darkmux_crew::step_output::Producer,
) -> Result<StepOutcome> {
    if draws_ran < draws {
        record.result = INTERRUPTED_RESULT.to_string();
        bail!(
            "{}: `{DISPATCH_UNIT_KIND}`: unit `{}` stopped after {draws_ran} of {draws} draw(s); the rest were not run (outcome: {})",
            darkmux_crew::step_stop::interrupted_by(),
            record.unit,
            serde_json::to_string(&record).unwrap_or_default()
        );
    }
    Ok(StepOutcome {
        output: darkmux_crew::step_output::Output::wrap(darkmux_crew::step_output::labels::UNIT_OUTCOME, record, producer)
            .to_output_string()?,
        flow_records: Vec::new(),
        degraded,
    })
}

fn draw_outcome(unit_id: &str, outcome: &Result<DispatchResult>, elapsed_ms: u64) -> UnitDispatchOutcome {
    match outcome {
        // Checked as this draw fails, not in the summary. Why: #2593.
        Err(_) if darkmux_crew::step_stop::is_stopped() => {
            (INTERRUPTED_RESULT.to_string(), elapsed_ms, 0, 0, None, None, 0, None)
        }
        Err(_) => ("error".to_string(), elapsed_ms, 0, 0, None, None, 0, None),
        Ok(res) => interpret_dispatch_result(unit_id, res),
    }
}

/// Why: #3039.
fn unit_result(any_draw_cut: bool, last_result: String) -> String {
    if any_draw_cut { UNIT_BUDGET_EXHAUSTED.to_string() } else { last_result }
}

/// A cut unit is a bound, not a failure, but the run it belongs to must not read clean. Why: #3039.
fn unit_degraded_reason(unit: &str, result: &str) -> Option<String> {
    (result == UNIT_BUDGET_EXHAUSTED)
        .then(|| format!("unit `{unit}` hit its budget (turn or no-progress bound) before finishing its work"))
}

/// Drops a ref only when an EARLIER draw reported its `(rule, file, line)`: two findings one draw puts on one line
/// are two problems, not a repeat. Why: #2379.
fn dedup_across_draws(draws: usize, refs: Vec<(usize, FindingRef)>) -> Vec<FindingRef> {
    if draws <= 1 {
        return refs.into_iter().map(|(_, r)| r).collect();
    }
    let mut first_draw: std::collections::BTreeMap<(String, Option<String>, Option<u64>), usize> =
        std::collections::BTreeMap::new();
    let mut out = Vec::with_capacity(refs.len());
    for (draw, r) in refs {
        let finding_key = (r.rule.clone(), r.file.clone(), r.line);
        if *first_draw.entry(finding_key).or_insert(draw) == draw {
            out.push(r);
        }
    }
    out
}


pub struct DispatchSummaryStepKind;

impl StepKind for DispatchSummaryStepKind {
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
        DISPATCH_SUMMARY_KIND
    }

    /// Record-only: it writes the summary that says the run was interrupted. Why: #2588, #3074.
    fn runs_after_interrupt(&self) -> bool {
        true
    }

    fn display_name(&self) -> &'static str {
        "Crawl summary"
    }

    /// No wired port: units are grown at run time, so no config can name them in `depends_on`. Why: #2312.
    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 1] = [Port::data(darkmux_crew::step_output::labels::SUMMARY)];
        &PORTS
    }

    /// Spawns no subprocess. Why: #2577.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    /// Reads the mission's step records, not `gather_inputs`: a grown unit's id does not exist when the config is
    /// written. Why: #2300.
    fn run(&self, step: &Step, task: &Task, _input: &BTreeMap<String, String>, run_ctx: &StepRunCtx) -> Result<StepOutcome> {
        let mission_id = mission_of(run_ctx)?;
        let summary = summarize_mission(mission_id)?;
        Ok(StepOutcome {
            output: darkmux_crew::step_output::Output::wrap(
                darkmux_crew::step_output::labels::SUMMARY,
                summary,
                darkmux_crew::step_output::Producer::of(mission_id, &task.id, &step.id),
            )
            .to_output_string()?,
            flow_records: Vec::new(),
            degraded: None,
        })
    }
}

/// (#2301) The typed crawl run summary — `dispatch.summary`'s body, and the
/// mission's `mission close` payload.
///
/// Every key the retired launcher's close payload carried is here under the
/// same name, so a reader keyed on `units_completed`/`findings`/
/// `stopped_by`/`tokens_per_hour` keeps working.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct CrawlSummary {
    pub schema_version: String,
    pub mission_id: String,
    pub workspace: String,
    pub units_in_plan: usize,
    /// Every planned unit is grown into a task, so the selection IS the
    /// plan; `--param rules=` narrows which RULES are planned at all
    /// (pruned before the mint, reported in `graph-report.json`), never
    /// which of a plan's units run.
    pub units_selected: usize,
    pub units_not_run: usize,
    pub units_completed: usize,
    pub units_errored: usize,
    pub units_interrupted: usize,
    pub units_budget_exhausted: usize,
    /// (#2454) Every grown unit is still SCHEDULED — the scheduler has no
    /// between-units skip loop of its own — but a unit's own `run` can
    /// decline to dispatch when the thermal breaker's `STOP` file is
    /// present, and this counts exactly those. Before #2454 this was
    /// always 0 (kept, present, for readers keyed on the retired launcher's
    /// shape); it is no longer a dead field.
    pub units_skipped: usize,
    pub findings: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub wall_ms: u64,
    pub tokens_per_hour: u64,
    pub stopped_by: String,
    pub est_tokens: u64,
    pub model: Option<String>,
    pub profile: Option<String>,
    #[serde(default)]
    pub sources: Vec<PlanSourceRef>,
    /// One row per unit, in the order the run's step records were read.
    #[serde(default)]
    pub units: Vec<UnitOutcome>,
    /// (#2302) Every finding this run recorded, named by store key — the
    /// union over [`Self::units`] in unit order, and the array a create-mods phase
    /// phase GROWS one task from (`grow: { from: "summary", items:
    /// "finding_refs" }`). `findings` above stays the COUNT under the name
    /// the retired launcher's close payload used; this is the roster.
    #[serde(default)]
    pub finding_refs: Vec<FindingRef>,
    /// (#2310 P4c-2b PR #2357 round-2 review item 5) Rule ids (falling
    /// back to the step id when a rule can't be named) whose `crawl.plan`
    /// step did NOT reach `Complete` this run. `crawl.json` shares
    /// `src/mission_launch.rs::grow_phase` with `review.json`: since
    /// that function stopped `bail!`ing the whole launch on an errored
    /// grow producer (#2310 P4c-2b MUST FIX C) and instead grows zero
    /// units from the affected rule, a crawl whose plan step failed now
    /// reaches `summarize` with a SILENTLY smaller `units_in_plan` and no
    /// way to tell "the rule matched nothing" from "the rule's plan
    /// step crashed". This field is that distinction, named.
    #[serde(default)]
    pub plans_errored: Vec<String>,
}

/// The source identity a summary reports — id + the sha it was cut at.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct PlanSourceRef {
    pub id: String,
    pub sha: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
}

pub const CRAWL_SUMMARY_SCHEMA_VERSION: &str = "1.2";

/// Output that does not deserialize is refused, never folded in as zeros: an under-count is worse than a stop.
/// Why: #2301.
pub fn summarize_mission(mission_id: &str) -> Result<CrawlSummary> {
    let run_dir = darkmux_crew::loader::missions_dir().join(mission_id);
    let mut rows: Vec<UnitOutcome> = Vec::new();
    // Named, so a failed plan does not just shrink `units_in_plan`. Why: #2357.
    let mut plans_errored: Vec<String> = Vec::new();

    let phases = darkmux_crew::loader::load_phases().context("loading phase records to find the run's units")?;
    for phase in phases.iter().filter(|p| p.mission_id == mission_id) {
        let Ok(steps) = darkmux_crew::lifecycle::load_steps_for_phase(mission_id, &phase.id) else { continue };
        for step in steps.iter().filter(|s| {
            s.kind == crate::crawl::plan_step::CRAWL_PLAN_KIND
                || s.kind == crate::crawl::plan_sites_step::PLAN_SITES_KIND
        }) {
            if step.status != darkmux_crew::types::NodeStatus::Complete {
                let rule = crawl_identity(&step.kind, &step.config).rule.unwrap_or_else(|| step.id.clone());
                plans_errored.push(rule);
            }
        }
        for step in steps.iter().filter(|s| s.kind == DISPATCH_UNIT_KIND) {
            // By status, not by output: the scheduler writes a failing kind's error text into `output`. Why: #2313.
            if step.status != darkmux_crew::types::NodeStatus::Complete {
                rows.push(errored_row(step));
                continue;
            }
            let raw = step.output.as_deref().map(str::trim).filter(|o| !o.is_empty());
            match raw {
                Some(raw) => {
                    let parsed = darkmux_crew::step_output::Output::<UnitOutcome>::read(raw, darkmux_crew::step_output::labels::UNIT_OUTCOME)
                        .with_context(|| {
                            format!(
                                "`{DISPATCH_SUMMARY_KIND}`: step `{}` completed but recorded an output \
                                 that is not a `UnitOutcome`: every `{DISPATCH_UNIT_KIND}` output is \
                                 read through that struct, so a producer that drifted is refused \
                                 here rather than summarized as zeros",
                                step.id
                            )
                        })?;
                    rows.push(parsed.body);
                }
                None => rows.push(errored_row(step)),
            }
        }
    }

    let count = |want: &str| rows.iter().filter(|r| r.result == want).count();
    let prompt_tokens: u64 = rows.iter().map(|r| r.prompt_tokens).sum();
    let completion_tokens: u64 = rows.iter().map(|r| r.completion_tokens).sum();
    let wall_ms: u64 = rows.iter().map(|r| r.wall_ms).sum();
    let findings: u64 = rows.iter().map(|r| r.findings).sum();
    let wall_hours = (wall_ms as f64) / 1000.0 / 3600.0;
    let tokens_per_hour = if wall_hours > 0.0 {
        ((prompt_tokens + completion_tokens) as f64 / wall_hours).round() as u64
    } else {
        0
    };

    let (units_in_plan, est_tokens, sources, workspace) = plan_totals(&run_dir.join("plan"));
    let units_completed = count("stop");
    let units_budget_exhausted = count(UNIT_BUDGET_EXHAUSTED);
    let units_interrupted = count(INTERRUPTED_RESULT);
    // A unit the breaker skipped did not break. Why: #2454.
    let units_skipped = count(THERMAL_STOP);
    // A unit that never ran did not break. Why: #2573.
    let units_not_run_named = count("not_run");
    let units_errored = rows.len()
        - units_completed
        - units_budget_exhausted
        - units_interrupted
        - units_skipped
        - units_not_run_named;
    // Disjoint: a grown unit that never settled has a row, one never grown has none. Why: #2573.
    let units_not_run = units_not_run_named + units_in_plan.saturating_sub(rows.len());

    Ok(CrawlSummary {
        schema_version: CRAWL_SUMMARY_SCHEMA_VERSION.to_string(),
        mission_id: mission_id.to_string(),
        workspace,
        units_in_plan,
        units_selected: units_in_plan,
        units_not_run,
        units_completed,
        units_errored,
        units_interrupted,
        units_budget_exhausted,
        units_skipped,
        findings,
        prompt_tokens,
        completion_tokens,
        wall_ms,
        tokens_per_hour,
        // What ENDED the run, first match wins. Errors can sit beside any of these, so "nothing errored" is
        // `units_errored == 0`, never this label. Why: #2454, #2603.
        stopped_by: if units_skipped > 0 {
            "thermal".into()
        } else if units_not_run > 0 {
            "not_run".into()
        } else if units_interrupted > 0 {
            "interrupted".into()
        } else if units_errored > 0 {
            "error".into()
        } else {
            "done".into()
        },
        est_tokens,
        model: rows.iter().find_map(|r| r.model.clone()),
        // Review declares no summary task, so this is always the crawler. Why: #2310.
        profile: resolve_crawler_seat("crawler").profile_name,
        sources,
        finding_refs: rows.iter().flat_map(|r| r.finding_refs.iter().cloned()).collect(),
        units: rows,
        plans_errored,
    })
}

/// Named by the step's `config.unit`, so the row joins the plan. `"empty"` stays in `units_errored` on purpose.
/// Why: #2603.
fn errored_row(step: &Step) -> UnitOutcome {
    let identity = crawl_identity(&step.kind, &step.config);
    let unit = non_blank(identity.unit).unwrap_or_else(|| step.id.clone());
    let rule = identity.rule;
    UnitOutcome {
        schema_version: UNIT_OUTCOME_SCHEMA_VERSION.to_string(),
        unit,
        rules: rule.iter().cloned().collect(),
        rule,
        source: String::new(),
        result: match step.status {
            // Ran and recorded nothing, which is not "never ran". Why: #2603.
            darkmux_crew::types::NodeStatus::Complete => "empty".to_string(),
            // The reading the review's scope line also uses. Why: #2594.
            status => status.outcome_word(step.output.as_deref()).to_string(),
        },
        findings: 0,
        findings_rejected: 0,
        wall_ms: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        model: None,
        out_dir: String::new(),
        workspace: String::new(),
        sha: String::new(),
        rest_ms: 0,
        reason: step.output.as_deref().map(str::trim).filter(|o| !o.is_empty()).map(str::to_string),
        detections: None,
        host: None,
        finding_refs: Vec::new(),
    }
}



/// An unreadable plan file is skipped, so `units_in_plan` can under-count. Why: #2603.
fn plan_totals(plan_dir: &Path) -> (usize, u64, Vec<PlanSourceRef>, String) {
    let mut units = 0usize;
    let mut est_tokens = 0u64;
    let mut sources: BTreeMap<String, PlanSourceRef> = BTreeMap::new();
    let mut workspace = String::new();
    let Ok(entries) = std::fs::read_dir(plan_dir) else {
        return (0, 0, Vec::new(), workspace);
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    paths.sort();
    for path in paths.iter().filter(|p| p.extension().is_some_and(|e| e == "json")) {
        let Ok(p) = darkmux_crew::step_output::Output::<Plan>::read_path(
            path,
            darkmux_crew::step_output::labels::PLAN,
        )
        .map(|o| o.body) else {
            continue;
        };
        if workspace.is_empty() {
            workspace = p.workspace.clone();
        }
        units += p.units.len();
        est_tokens += p.units.iter().map(|u| u.est_tokens() as u64).sum::<u64>();
        for s in &p.sources {
            sources.entry(s.id.clone()).or_insert_with(|| PlanSourceRef {
                id: s.id.clone(),
                sha: s.sha.clone(),
                git_ref: s.git_ref.clone(),
            });
        }
    }
    (units, est_tokens, sources.into_values().collect(), workspace)
}

fn mission_of(run_ctx: &StepRunCtx) -> Result<&str> {
    run_ctx
        .run_id()
        .mission_id()
        .ok_or_else(|| anyhow!("crawl step: runs in a mission, not in run `{}`", run_ctx.run_id()))
}

pub fn register(registry: &StepKindRegistry) -> Result<()> {
    registry.register(Arc::new(DispatchUnitStepKind::production())).context("registering dispatch.unit")?;
    registry.register(Arc::new(DispatchSummaryStepKind)).context("registering dispatch.summary")?;
    Ok(())
}

#[cfg(test)]
#[path = "unit_step_tests.rs"]
mod tests;
