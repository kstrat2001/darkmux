//! Mission configs: missions as data, turned into a graph by [`interpret`] (#1284). Loading never fails on an
//! unknown key; consumers refuse it, and semantic validation is the separate [`MissionConfig::validate`] (contract 7).

pub mod grow;
pub mod inputs;
pub mod interpret;
pub mod prune;
pub mod load;
pub mod workspace_paths;

pub use grow::{grow_task, items_from_artifact, GrownFrom};
pub use inputs::{
    check_embedded_inputs_collected, check_placeholders_declared, check_resolved_step_configs,
    check_supplied_inert_inputs,
    find_unsubstituted_braces, substitute_step_config, undeclared_placeholders,
    unreferenced_inputs,
};
pub use interpret::{interpret, LaunchParams, TaskOverride};
pub use load::{has_non_user_fallback, list_ids, load, LoadedMissionConfig, MissionConfigSource};

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub use darkmux_types::data_version::MISSION_CONFIG_SCHEMA;

/// Why a mission config's `gh_verb` key is refused: one text for `MissionConfig::validate` and [`retired_key`].
const GH_VERB_RETIRED: &str = "RENAMED to `cmd` in schema 3.0 (see MISSION_CONFIG_SCHEMA's doc): the key is \
     ignored, so this config would run WITHOUT the allowlist gate it asked for. Rename the field to `cmd` and set \
     `schema_version` to \"3.0\"; the allowlist it is checked against is now `cmd.allowed` (was `gh.allowed`)";

/// Why a task's `expand` key is refused. One text for
/// `MissionConfig::validate` and the unknown-key gate ([`retired_key`]).
const EXPAND_RETIRED: &str = "REMOVED in schema 2.0 (see MISSION_CONFIG_SCHEMA's doc): the key is ignored, \
     dropping the fan-out this document expected. Declare the expanded tasks explicitly instead, one TaskConfig \
     per item (the built-in \"review\" config's probe stage is the reference shape, #1512)";

/// Why a mission config's `panel` block is refused. One text for
/// `MissionConfig::validate` and the unknown-key gate ([`retired_key`]).
const PANEL_RETIRED: &str = "REMOVED: the editor panel no longer advertises one slash command per config. Every \
     launchable config runs from the panel as `/mission launch <id>` (and `/mission list` lists them), so a config \
     carrying the block is refused. Delete the `panel` key; to run this config from the panel, type `/mission launch <id>`";

/// A mission config's retired keys, by path (array indices dropped), for
/// the unknown-key gate (`darkmux_types::user_files`).
pub(crate) fn retired_key(path: &str) -> Option<String> {
    match path {
        "gh_verb" => Some(GH_VERB_RETIRED.to_string()),
        "panel" => Some(PANEL_RETIRED.to_string()),
        "phases.tasks.expand" => Some(EXPAND_RETIRED.to_string()),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MissionConfig {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Absent parses and is not drift: an unlabeled document gets no schema-version finding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    /// Runtime-only values the launcher must supply; see [`MissionInput`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<MissionInput>,
    /// Ordered: a phase's position is its ordering, with no phase-level `depends_on` (#1341).
    #[serde(default)]
    pub phases: Vec<PhaseConfig>,
    /// (#1685) The `gh`-verb allowlist entry this config requires; `None` means no check. [`check_cmd`] runs it once,
    /// before `validate`/`interpret`, on every surface that can run the graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    /// (#2310) The task whose last step's body becomes the `mission close` payload, overriding the positional
    /// default; a name that resolves to no minted task is refused (#2345).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_from: Option<String>,
    /// (#815) The operator's verbatim words, carried onto the minted `Mission.source_input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_input: Option<String>,
    /// (#816) The tracker ticket this mission works, carried onto the minted
    /// `Mission.ticket`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    /// Forward-compat overflow — unknown top-level keys land here and
    /// re-serialize flat (a newer document read by an older binary).
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// (#1685) `Some(reason)` blocks the whole graph, never a partial run; called once, before `validate`/`interpret`.
pub fn check_cmd(config: &MissionConfig) -> Option<String> {
    let verb = config.cmd.as_deref()?;
    if darkmux_types::config_access::cmd_allowed(verb) {
        None
    } else {
        Some(format!(
            "config \"{}\" requires the allowlist entry \"{verb}\" — darkmux holds no \
             credentials of its own and refuses to run this config's shell-out on the \
             operator's behalf until it is explicitly allowed. Run `darkmux config set \
             cmd.enabled true` and `darkmux config set cmd.allowed <comma-separated-list-including-{verb}>` \
             to allow it (the second command REPLACES the whole list — include every command you \
             want allowed).",
            config.id
        ))
    }
}

/// (#1684) A reserved id resolved at run time (an injected `procedural.noop` task), so
/// [`MissionConfig::validate`] never treats it as dangling.
pub const PANEL_ARGS_TASK_ID: &str = "__panel_args__";

/// The one derivation of "does this config take text after its id"; an explicit task of that name wins.
pub fn takes_panel_args(config: &MissionConfig) -> bool {
    let tasks = || config.phases.iter().flat_map(|p| p.tasks.iter());
    let referenced = tasks().any(|t| t.reads.iter().chain(t.depends_on.iter()).any(|r| r == PANEL_ARGS_TASK_ID));
    referenced && !tasks().any(|t| t.id == PANEL_ARGS_TASK_ID)
}

/// (#1685) One injection for the ACP route and a direct `mission launch`. A document that declares its own
/// `__panel_args__` task wins and nothing is injected (#1695).
pub fn inject_panel_args_task_if_referenced(config: &mut MissionConfig, args: &str) {
    if !takes_panel_args(config) {
        return;
    }
    let args_task = TaskConfig {
        excludes: Vec::new(),
        enabled: None,
        id: PANEL_ARGS_TASK_ID.to_string(),
        description: Some("synthetic: the raw text typed after the panel command name (ACP) or the \
                            `--param args=<value>` flag (direct CLI launch)".to_string()),
        display_name: None,
        depends_on: Vec::new(),
        reads: Vec::new(),
        role_id: None,
        run_on: None,
        steps: vec![StepConfig {
            enabled: None,
            id: format!("{PANEL_ARGS_TASK_ID}-step"),
            kind: "procedural.noop".to_string(),
            config: serde_json::json!({"output": args}),
            gate: None,
            extras: BTreeMap::new(),
        }],
        grow: None,
        extras: BTreeMap::new(),
    };
    config.phases.insert(
        0,
        PhaseConfig {
            enabled: None,
            id: "__panel_args_phase__".to_string(),
            description: None,
            display_name: None,
            tasks: vec![args_task],
            extras: BTreeMap::new(),
        },
    );
}

/// A declared runtime-only input: a genuinely per-launch value (a diff, a worktree path) the launcher supplies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MissionInput {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Absent counts as required: better to demand a value than run with one missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    /// (#2310) Filled before placeholder resolution, so an embedded `{{input}}` (inside a shell command) can have a
    /// default; ignored inputs are not defaulted. Free-form JSON by contract (#3035).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    /// (#2310) Accepted for CLI-surface parity but with no effect here; the launcher warns when one is supplied,
    /// keyed on this field, never on a config id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored: Option<bool>,
    /// (#3074) A count: the launcher refuses a value not made of digits, before anything is minted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole_number: Option<bool>,
    /// Rendered into the ignored-input warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored_reason: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

impl MissionInput {
    /// `mission_id` is filled by the launcher, and an absent `required` counts as required.
    pub fn is_required_of_operator(&self) -> bool {
        !self.is_launcher_supplied() && self.required != Some(false)
    }

    pub fn is_launcher_supplied(&self) -> bool {
        self.name == "mission_id"
    }
}

/// One phase. `id` is a suffix the launcher composes into the real phase id. A phase with zero tasks is a valid
/// manual or freeform phase.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PhaseConfig {
    pub id: String,
    /// (#2299) `false` prunes this item at mint: it never exists in the run. Absent means enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// (#1398) Operator-facing short label — `description` is deliberately
    /// LONG (for `coder-phase` it's the coder's dispatch brief verbatim;
    /// for `review` it's multi-sentence transcription prose), so a single
    /// overloaded field can't serve both jobs. `None` on a config that
    /// doesn't set one — every renderer falls back to `id` (never
    /// `description`; see the graph lens / `interpret::TaskOverride`'s twin
    /// doc). Threaded through [`interpret::interpret`]'s mint path onto the
    /// persisted `crew::types::Phase::display_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub tasks: Vec<TaskConfig>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// One task, ids document-wide. Placeholder-prefix rule: an id literally prefixed `<phase-config id>-` gets the
/// launcher's real phase id instead; any other id is written verbatim (#1284).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TaskConfig {
    pub id: String,
    /// (#2299) `false` prunes this item at mint: it never exists in the run. Absent means enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// (#2310) Task ids that must not be enabled alongside this one: two ways to staff one seat. A `validate` Error
    /// when both would mint; a malformed exclusion is an Error even when disabled, since it fails open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excludes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// (#1398) Short label, as [`PhaseConfig::display_name`]; `None` falls back to `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// (#1619) Task ids whose last step output this task's steps receive. Orders execution like `depends_on` and
    /// joins its cycle check, but is not a drawn graph edge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
    /// Default crew role this task dispatches, e.g. `"coder"`; a launch input may override it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_id: Option<String>,
    /// (#2310) Which terminal dependency statuses satisfy readiness, copied into [`crate::types::Task::run_on`];
    /// `None` resolves to [`crate::types::default_run_on`], and `[]` is a `validate` Error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_on: Option<Vec<String>>,
    /// Ordered: each step depends on the one before it (#1341).
    #[serde(default)]
    pub steps: Vec<StepConfig>,
    /// (#2300) A template grown into N copies from an upstream step's output; see [`GrowSpec`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grow: Option<GrowSpec>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// (#2300) One copy of this task per item of an array in the JSON file an earlier phase's `from` task wrote;
/// see `mission_config::grow`. Copies inherit the template's edges and never depend on each other.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GrowSpec {
    /// Task id, in an EARLIER phase, whose last step output is the path to
    /// the JSON artifact to grow from.
    pub from: String,
    /// Top-level key of that artifact holding the array of items.
    pub items: String,
    /// Per-copy task-id suffix template, e.g. `"{{item.id}}"`.
    pub id: String,
    /// Templates merged into every step's `config` in each copy. An object;
    /// anything else is a validation `Error`.
    #[serde(default)]
    pub config: serde_json::Value,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}


/// One step. `kind` names a registered `step_kinds::StepKind` id; `config` is kind-specific, checked against the
/// struct `kind` selects (`crate::step_config`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StepConfig {
    pub id: String,
    pub kind: String,
    /// (#2299) `false` prunes this item at mint: it never exists in the run. Absent means enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub config: serde_json::Value,
    /// (#1684) The operator sign-off gate; `"operator"` is the only kind recognized. Fail-closed: any other value is
    /// a `validate` Warning, and `gate::resolve_gate` refuses the step at run time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

impl PhaseConfig {
    /// (#2299) Absent means enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

impl TaskConfig {
    /// (#2299) Absent means enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

impl StepConfig {
    /// (#2299) Absent means enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// An unrecognized step kind is always a `Warning`: a Tier 3 kind registered at composition time is invisible
/// here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindingSeverity {
    Error,
    Warning,
}

/// `Display` renders the `[level] path: message` line `darkmux doctor` prints verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationFinding {
    pub severity: FindingSeverity,
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for ValidationFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let level = match self.severity {
            FindingSeverity::Error => "error",
            FindingSeverity::Warning => "warning",
        };
        write!(f, "[{level}] {}: {}", self.path, self.message)
    }
}

/// (#2312) A label is the wrapper `kind` the output carries, so no rename table sits between producer and consumer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KindPorts {
    pub requires: Vec<String>,
    pub provides: Vec<String>,
    /// `(required label, config key)`: a literal at that key in the step's own
    /// `config` meets the requirement without a producer task.
    pub config_supplies: Vec<(String, String)>,
}

/// [`MissionConfig::validate`] builds one with ids only, which skips the wiring check.
#[derive(Debug, Clone, Default)]
pub struct KindCatalog {
    kinds: BTreeMap<String, KindPorts>,
}

impl KindCatalog {
    pub fn from_ids(ids: &[&str]) -> Self {
        Self { kinds: ids.iter().map(|id| (id.to_string(), KindPorts::default())).collect() }
    }

    pub fn insert(&mut self, id: &str, ports: KindPorts) {
        self.kinds.insert(id.to_string(), ports);
    }

    pub fn ids(&self) -> Vec<&str> {
        self.kinds.keys().map(String::as_str).collect()
    }

    fn ports(&self, id: &str) -> Option<&KindPorts> {
        self.kinds.get(id)
    }
}

/// Allowlist `[a-z0-9_-]` matching `fleet::validate_identifier`, keeping ids safe as path segments: #3741.
pub fn validate_id(label: &str, value: &str) -> anyhow::Result<()> {
    if value.is_empty() {
        anyhow::bail!("{label} must be non-empty");
    }
    if value.len() > 128 {
        anyhow::bail!("{label} exceeds 128-char limit (was {} chars): {value:?}", value.len());
    }
    if let Some(c) = value
        .chars()
        .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-' || *c == '_'))
    {
        anyhow::bail!(
            "{label} contains invalid char {c:?} (identifier allowlist [a-z0-9_-]): {value:?}"
        );
    }
    Ok(())
}

impl MissionConfig {
    /// (#2430, #2312) A retired kind id is an Error naming its replacement. Each task's first step's `requires` must
    /// be `provides`d by the last step of a `depends_on`/`reads`/`grow.from` producer.
    pub fn validate_with(&self, catalog: &KindCatalog) -> Vec<ValidationFinding> {
        let mut findings = self.validate(&catalog.ids());
        findings.extend(self.retired_kind_findings());
        findings.extend(self.wiring_findings(catalog));
        findings
    }

    fn retired_kind_findings(&self) -> Vec<ValidationFinding> {
        let steps = self.phases.iter().flat_map(|p| &p.tasks).flat_map(|t| t.steps.iter().map(move |s| (t, s)));
        steps
            .filter_map(|(task, step)| {
                let new = crate::step_config::ConfigKind::replacing(&step.kind)?;
                Some(ValidationFinding {
                    severity: FindingSeverity::Error,
                    path: format!("tasks[{}].steps[{}].kind", task.id, step.id),
                    message: format!(
                        "step \"{}\" names step kind \"{}\", which was renamed to \"{}\" (#2430) \
                         and is not accepted under its old name; in this file {}",
                        step.id,
                        step.kind,
                        new.id(),
                        crate::step_config::ConfigKind::retired_fix()
                    ),
                })
            })
            .collect()
    }

    fn wiring_findings(&self, catalog: &KindCatalog) -> Vec<ValidationFinding> {
        let tasks: BTreeMap<&str, &TaskConfig> =
            self.phases.iter().flat_map(|p| &p.tasks).map(|t| (t.id.as_str(), t)).collect();
        let mut findings = Vec::new();
        for task in tasks.values() {
            let Some(first) = task.steps.first() else { continue };
            let Some(wanted) = catalog.ports(&first.kind).map(|p| &p.requires) else { continue };
            let wired: BTreeSet<&String> =
                task.depends_on.iter().chain(&task.reads).chain(task.grow.iter().map(|g| &g.from)).collect();
            let producers: Vec<&TaskConfig> =
                wired.into_iter().filter_map(|id| tasks.get(id.as_str()).copied()).collect();
            for label in wanted.iter().filter(|l| !config_supplies(catalog, first, l)) {
                if let Some(f) = unmet_requirement(task, first, label, &producers, catalog) {
                    findings.push(f);
                }
            }
        }
        findings
    }
}

fn config_supplies(catalog: &KindCatalog, step: &StepConfig, label: &str) -> bool {
    let Some(ports) = catalog.ports(&step.kind) else { return false };
    ports.config_supplies.iter().filter(|(l, _)| l == label).any(|(_, key)| {
        match step.config.get(key) {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::String(s)) => !s.trim().is_empty(),
            Some(_) => true,
        }
    })
}

fn unmet_requirement(
    task: &TaskConfig,
    first: &StepConfig,
    label: &str,
    producers: &[&TaskConfig],
    catalog: &KindCatalog,
) -> Option<ValidationFinding> {
    let provides = |p: &&TaskConfig| {
        p.steps.last().and_then(|s| catalog.ports(&s.kind)).is_some_and(|k| k.provides.iter().any(|l| l == label))
    };
    if producers.iter().any(provides) {
        return None;
    }
    let offered: Vec<String> = producers
        .iter()
        .map(|p| {
            let last = p.steps.last().map_or("(no steps)", |s| s.kind.as_str());
            let labels = p.steps.last().and_then(|s| catalog.ports(&s.kind)).map(|k| k.provides.join(", "));
            format!("task \"{}\" ({last}) provides {}", p.id, labels.filter(|l| !l.is_empty()).unwrap_or_else(|| "nothing".into()))
        })
        .collect();
    Some(ValidationFinding {
        severity: FindingSeverity::Error,
        path: format!("tasks[{}].steps[{}].kind", task.id, first.id),
        message: format!(
            "task \"{}\" starts with \"{}\", which requires a \"{label}\" output, but no task it \
             depends_on, reads or grows from provides one: {}",
            task.id,
            first.kind,
            if offered.is_empty() { "it names none".to_string() } else { offered.join("; ") }
        ),
    })
}

impl MissionConfig {
    /// A retired key parses into `extras` and would otherwise be silently inert.
    fn retired_key_findings(&self) -> Vec<ValidationFinding> {
        [("gh_verb", GH_VERB_RETIRED), ("panel", PANEL_RETIRED)]
            .into_iter()
            .filter(|(key, _)| self.extras.contains_key(*key))
            .map(|(key, why)| ValidationFinding {
                severity: FindingSeverity::Error,
                path: key.to_string(),
                message: format!("config \"{}\" declares `{key}`, which was {why}", self.id),
            })
            .collect()
    }

    /// Never run on the load path (contract 7). A step kind outside `known_step_kinds` is only a Warning (a Tier 3
    /// kind, #1352), and `&[]` skips the kind check.
    pub fn validate(&self, known_step_kinds: &[&str]) -> Vec<ValidationFinding> {
        let mut findings = Vec::new();

        if self.id.trim().is_empty() {
            findings.push(ValidationFinding {
                severity: FindingSeverity::Error,
                path: "id".to_string(),
                message: "mission config id is empty".to_string(),
            });
        } else if let Err(e) = validate_id("mission config id", &self.id) {
            // Why: #3741.
            findings.push(ValidationFinding {
                severity: FindingSeverity::Error,
                path: "id".to_string(),
                message: e.to_string(),
            });
        }

        // (#2004) The `gh_verb` gate fails open, so a config left on the old name would run ungated.
        findings.extend(self.retired_key_findings());
        if self.name.trim().is_empty() {
            findings.push(ValidationFinding {
                severity: FindingSeverity::Error,
                path: "name".to_string(),
                message: "mission config name is empty".to_string(),
            });
        }

        if let Some(v) = &self.schema_version {
            match parse_major(v) {
                Some(major) if major != current_major() => {
                    findings.push(ValidationFinding {
                        severity: FindingSeverity::Warning,
                        path: "schema_version".to_string(),
                        message: format!(
                            "document schema_version \"{v}\" (major {major}) differs from this \
                             binary's MISSION_CONFIG_SCHEMA \"{MISSION_CONFIG_SCHEMA}\" (major \
                             {}) — a major-version mismatch may mean this binary can't fully \
                             interpret the document, or vice versa",
                            current_major()
                        ),
                    });
                }
                None => {
                    findings.push(ValidationFinding {
                        severity: FindingSeverity::Warning,
                        path: "schema_version".to_string(),
                        message: format!("schema_version \"{v}\" is not a MAJOR.MINOR string"),
                    });
                }
                _ => {}
            }
        }

        // Ids are document-wide: every `Step`/`Task` lands in one flat map once composed.
        let mut seen_phase_ids: BTreeSet<&str> = BTreeSet::new();
        let mut seen_task_ids: BTreeSet<&str> = BTreeSet::new();
        let mut seen_step_ids: BTreeSet<&str> = BTreeSet::new();
        let mut all_task_ids: BTreeSet<&str> = BTreeSet::new();

        // (#2300) A `grow.from` producer's phase must have already run.
        let mut phase_index_of_task: BTreeMap<&str, usize> = BTreeMap::new();
        let mut grow_templates: BTreeSet<&str> = BTreeSet::new();
        for (pi, phase) in self.phases.iter().enumerate() {
            for task in &phase.tasks {
                all_task_ids.insert(task.id.as_str());
                phase_index_of_task.entry(task.id.as_str()).or_insert(pi);
                if task.grow.is_some() {
                    grow_templates.insert(task.id.as_str());
                }
            }
        }
        // (#2345) Derived from `prune::prune_disabled` itself, so the never-minted rule has one owner.
        let pruned_tasks: BTreeSet<&str> = {
            let (minted, _) = prune::prune_disabled(self);
            let minted: BTreeSet<&str> = minted
                .phases
                .iter()
                .flat_map(|p| &p.tasks)
                .map(|t| t.id.as_str())
                .collect();
            all_task_ids
                .iter()
                .copied()
                .filter(|id| !minted.contains(id))
                .collect()
        };

        for (pi, phase) in self.phases.iter().enumerate() {
            let phase_path = format!("phases[{pi}]");
            if phase.id.trim().is_empty() {
                findings.push(ValidationFinding {
                    severity: FindingSeverity::Error,
                    path: format!("{phase_path}.id"),
                    message: "phase id is empty".to_string(),
                });
            } else {
                if let Err(e) = validate_id("phase id", &phase.id) {
                    findings.push(ValidationFinding {
                        severity: FindingSeverity::Error,
                        path: format!("{phase_path}.id"),
                        message: e.to_string(),
                    });
                }
                if !seen_phase_ids.insert(phase.id.as_str()) {
                    findings.push(ValidationFinding {
                        severity: FindingSeverity::Error,
                        path: format!("{phase_path}.id"),
                        message: format!("duplicate phase id \"{}\"", phase.id),
                    });
                }
            }

            for (ti, task) in phase.tasks.iter().enumerate() {
                let task_path = format!("{phase_path}.tasks[{ti}]");
                if task.id.trim().is_empty() {
                    findings.push(ValidationFinding {
                        severity: FindingSeverity::Error,
                        path: format!("{task_path}.id"),
                        message: "task id is empty".to_string(),
                    });
                } else {
                    if let Err(e) = validate_id("task id", &task.id) {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{task_path}.id"),
                            message: e.to_string(),
                        });
                    }
                    if !seen_task_ids.insert(task.id.as_str()) {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{task_path}.id"),
                            message: format!("duplicate task id \"{}\"", task.id),
                        });
                    }
                }

                // (#2310) Only `complete` and `error` are recognized; an unknown value or `[]` would wedge the task Planned, so
                // both are Errors.
                if let Some(run_on) = &task.run_on {
                    if run_on.is_empty() {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{task_path}.run_on"),
                            message: format!(
                                "task \"{}\" declares an empty run_on — no dependency status could \
                                 ever satisfy it, so the task would wedge Planned forever",
                                task.id
                            ),
                        });
                    }
                    for value in run_on {
                        if value != "complete" && value != "error" {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: format!("{task_path}.run_on"),
                                message: format!(
                                    "task \"{}\" run_on names unknown value \"{value}\" — only \
                                     \"complete\" and \"error\" are recognized",
                                    task.id
                                ),
                            });
                        }
                    }
                    // (#2310) `run_on` without `"complete"` never runs on a clean run. A Warning: a cleanup task may want that.
                    if !run_on.is_empty() && !run_on.iter().any(|v| v == "complete") {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Warning,
                            path: format!("{task_path}.run_on"),
                            message: format!(
                                "task \"{}\" run_on omits \"complete\"; this task runs only \
                                 after an upstream failure",
                                task.id
                            ),
                        });
                    }
                }

                // (#1619) `reads` orders execution like `depends_on`, so the same checks apply.
                for (relation, entries) in
                    [("depends_on", &task.depends_on), ("reads", &task.reads)]
                {
                    for dep in entries {
                        if dep == &task.id {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: format!("{task_path}.{relation}"),
                                message: format!("task \"{}\" {relation} itself", task.id),
                            });
                        } else if dep.as_str() == PANEL_ARGS_TASK_ID {
                            // (#1684) Resolved at run time, never dangling.
                        } else if !all_task_ids.contains(dep.as_str()) {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: format!("{task_path}.{relation}"),
                                message: format!(
                                    "task \"{}\" {relation} unknown task id \"{dep}\"",
                                    task.id
                                ),
                            });
                        } else if phase_index_of_task.get(dep.as_str()).is_some_and(|d| *d > pi) {
                            // (#2310) A forward edge is legal but surprising: the declaring phase cannot finish within its own pass. A
                            // Warning, since pre-1.0 documents may rely on it.
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Warning,
                                path: format!("{task_path}.{relation}"),
                                message: format!(
 "task \"{}\" {relation} \"{dep}\", which is declared in a later phase — this task cannot run \
  in its own phase's pass; it runs once that later phase's pass reaches it",
                                    task.id
                                ),
                            });
                        }
                    }
                }

                // A zero-step task wedges Planned forever, so it is an Error. `grow` checks are Errors too: a spec that cannot
                // resolve mints zero tasks, the retired `expand` failure (#2300).
                if let Some(grow) = &task.grow {
                    let grow_path = format!("{task_path}.grow");
                    if grow.from.trim().is_empty() {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{grow_path}.from"),
                            message: format!("task \"{}\" declares `grow` with an empty `from`", task.id),
                        });
                    } else if grow.from == task.id {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{grow_path}.from"),
                            message: format!("task \"{}\" grows from itself", task.id),
                        });
                    } else {
                        match phase_index_of_task.get(grow.from.as_str()) {
                            None => findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: format!("{grow_path}.from"),
                                message: format!(
                                    "task \"{}\" grows from unknown task id \"{}\"",
                                    task.id, grow.from
                                ),
                            }),
                            Some(&from_pi) if from_pi >= pi => findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: format!("{grow_path}.from"),
                                message: format!(
 "task \"{}\" (phase \"{}\") grows from task \"{}\", which is declared in the {} phase \"{}\" — growth \
  happens at a PHASE BOUNDARY, so the producing task must live in an EARLIER phase or its output does \
  not exist yet when this phase is minted",
                                    task.id,
                                    phase.id,
                                    grow.from,
                                    if from_pi == pi { "same" } else { "later" },
                                    self.phases[from_pi].id
                                ),
                            }),
                            Some(_) => {}
                        }
                    }
                    if grow.items.trim().is_empty() {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{grow_path}.items"),
                            message: format!(
 "task \"{}\" declares `grow` with an empty `items` — name the top-level key of the produced JSON \
  holding the array to map over",
                                task.id
                            ),
                        });
                    }
                    if grow.id.trim().is_empty() {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{grow_path}.id"),
                            message: format!(
 "task \"{}\" declares `grow` with an empty `id` — every copy needs a distinct id suffix (e.g. \"{{{{item.id}}}}\")",
                                task.id
                            ),
                        });
                    }
                    if !grow.config.is_null() && !grow.config.is_object() {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{grow_path}.config"),
                            message: format!(
 "task \"{}\" declares `grow.config` as {}, but it must be an object — its keys are merged into every \
  grown step's config",
                                task.id,
                                if grow.config.is_array() { "an array" } else { "a scalar" }
                            ),
                        });
                    }
                }

                // (#2300) A grow template has no copies until the phase boundary, so an edge to it resolves to nothing.
                for (relation, entries) in [("depends_on", &task.depends_on), ("reads", &task.reads)] {
                    for dep in entries {
                        if grow_templates.contains(dep.as_str()) {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: format!("{task_path}.{relation}"),
                                message: format!(
 "task \"{}\" {relation} \"{dep}\", which is a `grow` TEMPLATE — a template is never minted, so this \
  edge would resolve to nothing. Name the template's own `grow.from` producer instead",
                                    task.id
                                ),
                            });
                        }
                    }
                }

                if task.steps.is_empty() {
                    findings.push(ValidationFinding {
                        severity: FindingSeverity::Error,
                        path: format!("{task_path}.steps"),
                        message: format!(
                            "task \"{}\" has no steps — the scheduler can never complete it, \
                             so it would wedge the mission graph forever (every task derives \
                             completion from its steps)",
                            task.id
                        ),
                    });
                }

                // (#1550) `expand` would parse into `extras` and silently lose its fan-out; no future schema revives it.
                if task.extras.contains_key("expand") {
                    findings.push(ValidationFinding {
                        severity: FindingSeverity::Error,
                        path: format!("{task_path}.expand"),
                        message: format!("task \"{}\" declares `expand`, which was {EXPAND_RETIRED}", task.id),
                    });
                }

                for (si, step) in task.steps.iter().enumerate() {
                    let step_path = format!("{task_path}.steps[{si}]");
                    if step.id.trim().is_empty() {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{step_path}.id"),
                            message: "step id is empty".to_string(),
                        });
                    } else {
                        if let Err(e) = validate_id("step id", &step.id) {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: format!("{step_path}.id"),
                                message: e.to_string(),
                            });
                        }
                        if !seen_step_ids.insert(step.id.as_str()) {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: format!("{step_path}.id"),
                                message: format!("duplicate step id \"{}\"", step.id),
                            });
                        }
                    }
                    if step.kind.trim().is_empty() {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Error,
                            path: format!("{step_path}.kind"),
                            message: "step kind is empty".to_string(),
                        });
                    } else if !known_step_kinds.is_empty()
                        && !known_step_kinds.contains(&step.kind.as_str())
                    {
                        findings.push(ValidationFinding {
                            severity: FindingSeverity::Warning,
                            path: format!("{step_path}.kind"),
                            message: format!(
                                "step \"{}\" references unknown step kind \"{}\"",
                                step.id, step.kind
                            ),
                        });
                    }

                    // (#1684) A Warning, not an Error: run time never treats an unrecognized gate as ungated (`gate::resolve_gate`).
                    if let Some(g) = &step.gate {
                        if g != crate::gate::GATE_KIND_OPERATOR {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Warning,
                                path: format!("{step_path}.gate"),
                                message: format!(
                                    "step \"{}\" declares gate \"{g}\", which this binary does \
                                     not recognize (only \"{}\" is understood today) — at run \
                                     time an unrecognized gate FAILS CLOSED (the step is refused, \
                                     never silently run ungated), so this is not a config that \
                                     quietly does nothing; fix the value or drop the field",
                                    step.id,
                                    crate::gate::GATE_KIND_OPERATOR
                                ),
                            });
                        }
                    }
                }
            }
        }

        // (#2345) Refused at validate time rather than after the whole run; the close-time check stays as backstop.
        if let Some(outcome_from) = &self.outcome_from {
            if !all_task_ids.contains(outcome_from.as_str()) {
                findings.push(ValidationFinding {
                    severity: FindingSeverity::Error,
                    path: "outcome_from".to_string(),
                    message: format!(
                        "outcome_from names unknown task id \"{outcome_from}\" — must name a real \
                         task declared somewhere in `phases`"
                    ),
                });
            } else if grow_templates.contains(outcome_from.as_str()) {
                findings.push(ValidationFinding {
                    severity: FindingSeverity::Error,
                    path: "outcome_from".to_string(),
                    message: format!(
                        "outcome_from names \"{outcome_from}\", which declares `grow` — a grow \
                         TEMPLATE is never itself minted (it stamps zero-or-more real copies at its \
                         phase boundary instead), so it has no `Step.output` of its own to promote \
                         as the close payload"
                    ),
                });
            } else if pruned_tasks.contains(outcome_from.as_str()) {
                // (#2345) `all_task_ids` includes pruned tasks, so this is caught separately.
                findings.push(ValidationFinding {
                    severity: FindingSeverity::Error,
                    path: "outcome_from".to_string(),
                    message: format!(
                        "outcome_from names \"{outcome_from}\", which is pruned before the run is \
                         minted (disabled by `enabled: false` on the task, on its owning phase or on \
                         every one of its steps, or left with only pruned dependencies) — a pruned \
                         task never produces a `Step.output`, so it has nothing to promote as the \
                         close payload. Enable the task, or name a different one"
                    ),
                });
            }
        }

        // (#2310) Every branch is an Error: both seats enabled mints work nobody asked for, and an exclusion naming
        // nothing fails open.
        {
            let mut reported: BTreeSet<(&str, &str)> = BTreeSet::new();
            for (pi, phase) in self.phases.iter().enumerate() {
                for (ti, task) in phase.tasks.iter().enumerate() {
                    if task.excludes.is_empty() {
                        continue;
                    }
                    let path = format!("phases[{pi}].tasks[{ti}].excludes");
                    for peer in &task.excludes {
                        if peer == &task.id {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: path.clone(),
                                message: format!(
                                    "task \"{}\" excludes ITSELF — `excludes` names the OTHER way \
                                     of staffing this slot, never this task; use `enabled: false` \
                                     to turn a task off",
                                    task.id
                                ),
                            });
                        } else if !all_task_ids.contains(peer.as_str()) {
                            findings.push(ValidationFinding {
                                severity: FindingSeverity::Error,
                                path: path.clone(),
                                message: format!(
                                    "task \"{}\" excludes unknown task id \"{peer}\" — an exclusion \
                                     that resolves to nothing fails OPEN (both seats would run), so \
                                     a typo here is silent protection. Name a real task declared \
                                     somewhere in `phases`",
                                    task.id
                                ),
                            });
                        } else if !pruned_tasks.contains(task.id.as_str())
                            && !pruned_tasks.contains(peer.as_str())
                        {
                            // One pair, one finding, whichever side declared it.
                            let pair = if task.id.as_str() < peer.as_str() {
                                (task.id.as_str(), peer.as_str())
                            } else {
                                (peer.as_str(), task.id.as_str())
                            };
                            if reported.insert(pair) {
                                findings.push(ValidationFinding {
                                    severity: FindingSeverity::Error,
                                    path: path.clone(),
                                    message: format!(
 "tasks \"{}\" and \"{peer}\" are both ENABLED, but they exclude each other — they are two ways to \
  staff the SAME slot, so enabling both mints two tasks per item where one was meant. Set \
  `\"enabled\": false` on whichever one this run should not use",
                                        task.id
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }

        // (#2310) The same check `mission launch` runs before minting, so `mission config show` and doctor catch it.
        for (where_, name) in inputs::undeclared_placeholders(self) {
            findings.push(ValidationFinding {
                severity: FindingSeverity::Error,
                path: "inputs".to_string(),
                message: format!(
                    "{where_} names placeholder `{{{{{name}}}}}`, which is not a declared input of \
                     this mission config{}",
                    inputs::grow_namespace_hint(&name)
                ),
            });
        }

        // (#2310) An embedded optional input is in practice required, so it warns; a defaulted input is exempt, since
        // `apply_input_defaults` always collects it.
        for (where_, name) in inputs::embedded_placeholders(self) {
            if let Some(input) = self.inputs.iter().find(|i| i.name == name) {
                if input.required != Some(true) && input.default.is_none() {
                    findings.push(ValidationFinding {
                        severity: FindingSeverity::Warning,
                        path: "inputs".to_string(),
                        message: format!(
                            "{where_} names embedded placeholder `{{{{{name}}}}}`, which is an \
                             optional input; use a whole-value placeholder or make it required"
                        ),
                    });
                }
            }
        }

        // (#2310) `required` with a `default` can never block anything: defaults are applied before the required check.
        for input in &self.inputs {
            if input.required == Some(true) && input.default.is_some() {
                findings.push(ValidationFinding {
                    severity: FindingSeverity::Error,
                    path: format!("inputs[{}]", input.name),
                    message: format!(
                        "input \"{}\" declares BOTH `required: true` and a `default` — the default \
                         is collected before the required check runs, so `required` can never \
                         block a launch; drop one of the two",
                        input.name
                    ),
                });
            }
        }

        // (#2310) `ignored` with `required` cannot be satisfied: an Error. `ignored` without a reason is a Warning.
        for input in &self.inputs {
            if input.ignored == Some(true) && input.required == Some(true) {
                findings.push(ValidationFinding {
                    severity: FindingSeverity::Error,
                    path: format!("inputs[{}]", input.name),
                    message: format!(
                        "input \"{}\" declares BOTH `ignored: true` and `required: true` — \
                         `required` blocks the launch until the operator supplies it, `ignored` \
                         says supplying it does nothing; a config cannot ask for both",
                        input.name
                    ),
                });
            }
            if input.ignored == Some(true) && input.ignored_reason.is_none() {
                findings.push(ValidationFinding {
                    severity: FindingSeverity::Warning,
                    path: format!("inputs[{}]", input.name),
                    message: format!(
                        "input \"{}\" declares `ignored: true` with no `ignored_reason` — the \
                         operator-facing warning falls back to a generic \"it has no effect on \
                         this config\" instead of naming why",
                        input.name
                    ),
                });
            }
        }

        findings
    }

    pub fn is_valid(&self, known_step_kinds: &[&str]) -> bool {
        !self
            .validate(known_step_kinds)
            .iter()
            .any(|f| f.severity == FindingSeverity::Error)
    }
}

fn current_major() -> u32 {
    parse_major(MISSION_CONFIG_SCHEMA).expect("MISSION_CONFIG_SCHEMA is a valid MAJOR.MINOR constant")
}

fn parse_major(v: &str) -> Option<u32> {
    v.split('.').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_json() -> &'static str {
        r#"{"id":"x","name":"X"}"#
    }

    #[test]
    fn minimal_document_parses_and_validates_clean() {
        let cfg: MissionConfig = serde_json::from_str(minimal_json()).unwrap();
        assert_eq!(cfg.id, "x");
        assert_eq!(cfg.name, "X");
        assert!(cfg.phases.is_empty());
        assert!(cfg.inputs.is_empty());
        assert!(cfg.validate(&[]).is_empty());
    }

    #[test]
    fn missing_id_or_name_fails_to_parse() {
        let missing_id = r#"{"name":"X"}"#;
        assert!(serde_json::from_str::<MissionConfig>(missing_id).is_err());
        let missing_name = r#"{"id":"x"}"#;
        assert!(serde_json::from_str::<MissionConfig>(missing_name).is_err());
    }

    #[test]
    fn empty_id_is_a_validate_time_error_not_a_parse_error() {
        let json = r#"{"id":"","name":"X"}"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let findings = cfg.validate(&[]);
        assert!(
            findings
                .iter()
                .any(|f| f.severity == FindingSeverity::Error && f.path == "id"),
            "expected an id-empty error, got {findings:?}"
        );
    }

    #[test]
    fn unknown_top_level_field_is_tolerated_lenient_on_read() {
        let json = r#"{"id":"x","name":"X","totallyNewField":{"nested":true}}"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(
            cfg.extras.get("totallyNewField"),
            Some(&serde_json::json!({"nested": true}))
        );
    }

    #[test]
    fn newer_schema_version_parses_and_warns_not_errors() {
        let json = r#"{"id":"x","name":"X","schema_version":"99.0"}"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let findings = cfg.validate(&[]);
        assert!(findings.iter().all(|f| f.severity == FindingSeverity::Warning));
        assert!(findings.iter().any(|f| f.path == "schema_version"));
    }

    #[test]
    fn unparseable_schema_version_warns() {
        let json = r#"{"id":"x","name":"X","schema_version":"not-a-version"}"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let findings = cfg.validate(&[]);
        assert!(
            findings
                .iter()
                .any(|f| f.severity == FindingSeverity::Warning && f.path == "schema_version")
        );
    }

    #[test]
    fn absent_schema_version_is_not_drift() {
        let cfg: MissionConfig = serde_json::from_str(minimal_json()).unwrap();
        assert!(cfg.schema_version.is_none());
        assert!(cfg.validate(&[]).is_empty());
    }


    #[test]
    fn two_enabled_tasks_that_exclude_each_other_are_a_validate_error() {
        let json = r#"{
          "id":"x","name":"X",
          "phases":[{"id":"p","tasks":[
            {"id":"seat-a","steps":[{"id":"a-step","kind":"procedural.noop","config":{}}]},
            {"id":"seat-b","excludes":["seat-a"],"steps":[{"id":"b-step","kind":"procedural.noop","config":{}}]}
          ]}]
        }"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let findings = cfg.validate(&[]);
        let hit = findings
            .iter()
            .find(|f| f.severity == FindingSeverity::Error && f.path.ends_with("excludes"))
            .unwrap_or_else(|| panic!("expected an excludes error, got {findings:?}"));
        assert!(
            hit.message.contains("seat-a") && hit.message.contains("seat-b"),
            "the finding must name BOTH tasks so the operator knows which field to flip: {}",
            hit.message
        );
    }

    #[test]
    fn an_exclusion_is_silent_when_only_one_of_the_pair_is_enabled() {
        let json = r#"{
          "id":"x","name":"X",
          "phases":[{"id":"p","tasks":[
            {"id":"seat-a","steps":[{"id":"a-step","kind":"procedural.noop","config":{}}]},
            {"id":"seat-b","enabled":false,"excludes":["seat-a"],"steps":[{"id":"b-step","kind":"procedural.noop","config":{}}]}
          ]}]
        }"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate(&[]).is_empty(), "{:?}", cfg.validate(&[]));
    }

    #[test]
    fn a_mutual_exclusion_declared_from_both_sides_reports_once() {
        let json = r#"{
          "id":"x","name":"X",
          "phases":[{"id":"p","tasks":[
            {"id":"seat-a","excludes":["seat-b"],"steps":[{"id":"a-step","kind":"procedural.noop","config":{}}]},
            {"id":"seat-b","excludes":["seat-a"],"steps":[{"id":"b-step","kind":"procedural.noop","config":{}}]}
          ]}]
        }"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let errors: Vec<_> = cfg
            .validate(&[])
            .into_iter()
            .filter(|f| f.path.ends_with("excludes"))
            .collect();
        assert_eq!(errors.len(), 1, "one pair is one finding: {errors:?}");
    }

    #[test]
    fn excluding_an_unknown_task_id_is_an_error() {
        let json = r#"{
          "id":"x","name":"X",
          "phases":[{"id":"p","tasks":[
            {"id":"seat-a","excludes":["seat-typo"],"steps":[{"id":"a-step","kind":"procedural.noop","config":{}}]}
          ]}]
        }"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let findings = cfg.validate(&[]);
        let hit = findings
            .iter()
            .find(|f| f.severity == FindingSeverity::Error && f.path.ends_with("excludes"))
            .unwrap_or_else(|| panic!("expected an unknown-id error, got {findings:?}"));
        assert!(hit.message.contains("seat-typo"), "names the id that resolves to nothing: {}", hit.message);
        // Pins the message: the both-enabled branch also emits an Error on this path.
        assert!(
            hit.message.contains("unknown task id") && hit.message.contains("fails OPEN"),
            "the finding must explain that an exclusion resolving to nothing protects nothing: {}",
            hit.message
        );
    }

    #[test]
    fn excluding_yourself_is_an_error() {
        let json = r#"{
          "id":"x","name":"X",
          "phases":[{"id":"p","tasks":[
            {"id":"seat-a","excludes":["seat-a"],"steps":[{"id":"a-step","kind":"procedural.noop","config":{}}]}
          ]}]
        }"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let findings = cfg.validate(&[]);
        let hit = findings
            .iter()
            .find(|f| f.severity == FindingSeverity::Error && f.path.ends_with("excludes"))
            .unwrap_or_else(|| panic!("expected a self-exclusion error, got {findings:?}"));
        // Pins the message, for the same reason as the unknown-id test.
        assert!(
            hit.message.contains("excludes ITSELF") && hit.message.contains("enabled"),
            "the finding must name self-exclusion and point at the field that turns a task off: {}",
            hit.message
        );
    }

    #[test]
    fn an_exclusion_inside_a_disabled_phase_is_silent() {
        let json = r#"{
          "id":"x","name":"X",
          "phases":[{"id":"p","enabled":false,"tasks":[
            {"id":"seat-a","steps":[{"id":"a-step","kind":"procedural.noop","config":{}}]},
            {"id":"seat-b","excludes":["seat-a"],"steps":[{"id":"b-step","kind":"procedural.noop","config":{}}]}
          ]}]
        }"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.validate(&[]).is_empty(), "{:?}", cfg.validate(&[]));
    }

    /// validate must agree with prune about what is never minted.
    const PRUNED_FOR_STEPS_OR_DEPENDENCIES: &str = r#"{
      "id":"x","name":"X",
      "phases":[{"id":"p","tasks":[
        {"id":"live","steps":[{"id":"live-step","kind":"procedural.noop","config":{}}]},
        {"id":"off","enabled":false,"steps":[{"id":"off-step","kind":"procedural.noop","config":{}}]},
        {"id":"stepless-at-mint","steps":[{"id":"x-step","kind":"procedural.noop","enabled":false,"config":{}}]},
        {"id":"orphaned","depends_on":["off"],"steps":[{"id":"o-step","kind":"procedural.noop","config":{}}]}
      ]}]
    }"#;

    fn pruned_for_steps_or_dependencies() -> MissionConfig {
        serde_json::from_str(PRUNED_FOR_STEPS_OR_DEPENDENCIES).unwrap()
    }

    #[test]
    fn outcome_from_naming_a_task_pruned_for_its_steps_or_dependencies_is_an_error() {
        for id in ["stepless-at-mint", "orphaned"] {
            let mut cfg = pruned_for_steps_or_dependencies();
            cfg.outcome_from = Some(id.into());
            let findings = cfg.validate(&[]);
            assert_eq!(findings.len(), 1, "`{id}` is never minted, so it has no output to promote: {findings:?}");
            let hit = &findings[0];
            assert_eq!((hit.severity, hit.path.as_str()), (FindingSeverity::Error, "outcome_from"), "{findings:?}");
            assert!(hit.message.contains(&format!("outcome_from names \"{id}\"")), "{}", hit.message);
            for reason in ["on the task", "on its owning phase", "on every one of its steps", "only pruned dependencies"] {
                assert!(hit.message.contains(reason), "the refusal must name `{reason}`: {}", hit.message);
            }
        }
        let mut cfg = pruned_for_steps_or_dependencies();
        cfg.outcome_from = Some("live".into());
        assert!(cfg.validate(&[]).is_empty(), "{:?}", cfg.validate(&[]));
    }

    #[test]
    fn an_exclusion_with_a_side_pruned_for_its_steps_or_dependencies_is_not_a_conflict() {
        for peer in ["stepless-at-mint", "orphaned"] {
            let mut cfg = pruned_for_steps_or_dependencies();
            cfg.phases[0].tasks[0].excludes = vec![peer.to_string()];
            let findings = cfg.validate(&[]);
            assert!(findings.is_empty(), "`{peer}` is never minted, so `live` has no live rival: {findings:?}");
        }
    }

    #[test]
    fn a_disabled_task_excluding_an_unknown_id_is_still_an_error() {
        let json = r#"{
          "id":"x","name":"X",
          "phases":[{"id":"p","tasks":[
            {"id":"seat-a","steps":[{"id":"a-step","kind":"procedural.noop","config":{}}]},
            {"id":"seat-b","enabled":false,"excludes":["seat-typo"],"steps":[{"id":"b-step","kind":"procedural.noop","config":{}}]}
          ]}]
        }"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let findings = cfg.validate(&[]);
        let hit = findings
            .iter()
            .find(|f| f.severity == FindingSeverity::Error && f.path.ends_with("excludes"))
            .unwrap_or_else(|| {
                panic!("a disabled task's typo'd exclusion is still a document defect: {findings:?}")
            });
        assert!(hit.message.contains("fails OPEN"), "{}", hit.message);
    }

    fn step(id: &str, kind: &str) -> StepConfig {
        StepConfig {
            enabled: None,
            id: id.to_string(),
            kind: kind.to_string(),
            config: serde_json::Value::Null,
            gate: None,
            extras: BTreeMap::new(),
        }
    }

    fn gated_step(id: &str, kind: &str, gate: &str) -> StepConfig {
        StepConfig { gate: Some(gate.to_string()), ..step(id, kind) }
    }

    fn task(id: &str, depends_on: &[&str], steps: Vec<StepConfig>) -> TaskConfig {
        TaskConfig {
            excludes: Vec::new(),
            enabled: None,
            id: id.to_string(),
            description: None,
            display_name: None,
            depends_on: depends_on.iter().map(|s| s.to_string()).collect(),
            reads: Vec::new(),
            role_id: None,
            run_on: None,
            steps,
            grow: None,
            extras: BTreeMap::new(),
        }
    }

    fn phase(id: &str, tasks: Vec<TaskConfig>) -> PhaseConfig {
        PhaseConfig {
            enabled: None,
            id: id.to_string(),
            description: None,
            display_name: None,
            tasks,
            extras: BTreeMap::new(),
        }
    }

    fn doc(phases: Vec<PhaseConfig>) -> MissionConfig {
        MissionConfig {
            id: "m".to_string(),
            name: "M".to_string(),
            description: None,
            schema_version: Some(MISSION_CONFIG_SCHEMA.to_string()),
            inputs: Vec::new(),
            phases,
            cmd: None,
            outcome_from: None,
            source_input: None,
            ticket: None,
            extras: BTreeMap::new(),
        }
    }


    #[test]
    fn check_cmd_is_a_no_op_when_the_config_declares_none() {
        let cfg = doc(vec![]);
        assert!(cfg.cmd.is_none());
        assert!(check_cmd(&cfg).is_none(), "a config with no cmd never gets blocked");
    }

    #[test]
    fn a_stale_gh_verb_key_is_a_loud_error_not_a_silent_ungating() {
        // (#2004) The gate fails open, so validation is the only thing between the rename and an ungated `pr-merge`.
        let mut cfg = doc(vec![]);
        cfg.id = "pr-merge".into();
        cfg.extras.insert("gh_verb".into(), serde_json::json!("pr-merge"));

        let findings = cfg.validate(&[]);
        let hit = findings
            .iter()
            .find(|f| f.path == "gh_verb")
            .expect("a document still declaring gh_verb must be flagged");
        assert_eq!(
            hit.severity,
            FindingSeverity::Error,
            "a silently-ungated config is an Error, never a Warning"
        );
        assert!(hit.message.contains("cmd"), "the finding must name the new field: {}", hit.message);
        assert!(
            hit.message.contains("WITHOUT the allowlist gate"),
            "the finding must state the CONSEQUENCE, not just the rename: {}",
            hit.message
        );

        assert!(
            check_cmd(&cfg).is_none(),
            "a stale key must NOT accidentally gate; if this ever passes, the \
             validation finding is no longer load-bearing and this test is lying"
        );
    }

    #[test]
    #[serial_test::serial]
    fn check_cmd_blocks_when_the_gate_is_off() {
        let mut cfg = doc(vec![]);
        cfg.cmd = Some("pr-merge".to_string());
        let prev_enabled = std::env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_allowed = std::env::var("DARKMUX_CMD_ALLOWED").ok();
        // Neither env override set, and the test-support config tier is empty, so built-in defaults apply.
        unsafe {
            std::env::remove_var("DARKMUX_CMD_ENABLED");
            std::env::remove_var("DARKMUX_CMD_ALLOWED");
        }
        let reason = check_cmd(&cfg).expect("must be blocked with the gate off");
        assert!(reason.contains("pr-merge"), "{reason}");
        assert!(reason.contains("cmd.enabled"), "{reason}");
        unsafe {
            match prev_enabled {
                Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_allowed {
                Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn check_cmd_allows_when_enabled_and_named() {
        let mut cfg = doc(vec![]);
        cfg.cmd = Some("pr-merge".to_string());
        let prev_enabled = std::env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_allowed = std::env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            std::env::set_var("DARKMUX_CMD_ENABLED", "true");
            std::env::set_var("DARKMUX_CMD_ALLOWED", "pr-list,pr-merge");
        }
        assert!(check_cmd(&cfg).is_none(), "enabled + named must pass");
        unsafe {
            match prev_enabled {
                Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_allowed {
                Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn check_cmd_blocks_a_verb_not_named_even_when_enabled() {
        let mut cfg = doc(vec![]);
        cfg.cmd = Some("pr-merge".to_string());
        let prev_enabled = std::env::var("DARKMUX_CMD_ENABLED").ok();
        let prev_allowed = std::env::var("DARKMUX_CMD_ALLOWED").ok();
        unsafe {
            std::env::set_var("DARKMUX_CMD_ENABLED", "true");
            std::env::set_var("DARKMUX_CMD_ALLOWED", "pr-list,pr-info");
        }
        let reason = check_cmd(&cfg).expect("pr-merge is not in the allowlist");
        assert!(reason.contains("pr-merge"), "{reason}");
        unsafe {
            match prev_enabled {
                Some(v) => std::env::set_var("DARKMUX_CMD_ENABLED", v),
                None => std::env::remove_var("DARKMUX_CMD_ENABLED"),
            }
            match prev_allowed {
                Some(v) => std::env::set_var("DARKMUX_CMD_ALLOWED", v),
                None => std::env::remove_var("DARKMUX_CMD_ALLOWED"),
            }
        }
    }

    #[test]
    fn phase_with_zero_tasks_is_valid() {
        let cfg = doc(vec![phase("wait", vec![])]);
        assert!(cfg.is_valid(&[]));
    }

    #[test]
    fn dangling_depends_on_is_caught() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &["nonexistent"], vec![step("s1", "dispatch.internal")])],
        )]);
        let findings = cfg.validate(&["dispatch.internal"]);
        assert!(
            findings.iter().any(|f| f.severity == FindingSeverity::Error
                && f.message.contains("nonexistent")),
            "expected a dangling depends_on error, got {findings:?}"
        );
    }

    #[test]
    fn cross_phase_depends_on_resolves_cleanly() {
        let cfg = doc(vec![
            phase("p1", vec![task("t1", &[], vec![step("s1", "dispatch.internal")])]),
            phase("p2", vec![task("t2", &["t1"], vec![step("s2", "dispatch.internal")])]),
        ]);
        assert!(cfg.is_valid(&["dispatch.internal"]));
    }

    #[test]
    fn forward_depends_on_is_warned_not_refused() {
        let cfg = doc(vec![
            phase("p1", vec![task("t-forward", &["t-late"], vec![step("s1", "dispatch.internal")])]),
            phase("p2", vec![task("t-late", &[], vec![step("s2", "dispatch.internal")])]),
        ]);
        let findings = cfg.validate(&["dispatch.internal"]);
        assert!(
            findings.iter().any(|f| f.severity == FindingSeverity::Warning
                && f.message.contains("t-late")
                && f.message.contains("later phase")),
            "expected a forward-dependency warning, got {findings:?}"
        );
        assert!(cfg.is_valid(&["dispatch.internal"]), "a forward edge must stay LEGAL");
    }

    #[test]
    fn forward_reads_is_warned_too() {
        let mut forward = task("t-forward", &[], vec![step("s1", "dispatch.internal")]);
        forward.reads = vec!["t-late".to_string()];
        let cfg = doc(vec![
            phase("p1", vec![forward]),
            phase("p2", vec![task("t-late", &[], vec![step("s2", "dispatch.internal")])]),
        ]);
        let findings = cfg.validate(&["dispatch.internal"]);
        assert!(
            findings.iter().any(|f| f.severity == FindingSeverity::Warning
                && f.path.ends_with(".reads")
                && f.message.contains("later phase")),
            "expected a forward-reads warning, got {findings:?}"
        );
    }

    #[test]
    fn a_backward_depends_on_warns_about_nothing() {
        let cfg = doc(vec![
            phase("p1", vec![task("t1", &[], vec![step("s1", "dispatch.internal")])]),
            phase("p2", vec![task("t2", &["t1"], vec![step("s2", "dispatch.internal")])]),
        ]);
        let findings = cfg.validate(&["dispatch.internal"]);
        assert!(
            !findings.iter().any(|f| f.message.contains("later phase")),
            "got {findings:?}"
        );
    }

    #[test]
    fn self_referential_depends_on_is_caught() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &["t1"], vec![step("s1", "dispatch.internal")])],
        )]);
        let findings = cfg.validate(&["dispatch.internal"]);
        assert!(findings
            .iter()
            .any(|f| f.severity == FindingSeverity::Error && f.message.contains("depends_on itself")));
    }

    #[test]
    fn dangling_and_self_referential_reads_are_caught() {
        let mut t = task("t1", &[], vec![step("s1", "dispatch.internal")]);
        t.reads = vec!["nonexistent".to_string()];
        let cfg = doc(vec![phase("p1", vec![t])]);
        let findings = cfg.validate(&["dispatch.internal"]);
        assert!(
            findings.iter().any(|f| f.severity == FindingSeverity::Error
                && f.message.contains("reads unknown task id \"nonexistent\"")),
            "expected a dangling reads error, got {findings:?}"
        );

        let mut t = task("t1", &[], vec![step("s1", "dispatch.internal")]);
        t.reads = vec!["t1".to_string()];
        let cfg = doc(vec![phase("p1", vec![t])]);
        let findings = cfg.validate(&["dispatch.internal"]);
        assert!(
            findings
                .iter()
                .any(|f| f.severity == FindingSeverity::Error && f.message.contains("reads itself")),
            "expected a self-read error, got {findings:?}"
        );
    }

    #[test]
    fn a_config_without_reads_still_parses_and_a_reads_config_round_trips() {
        let mut t = task("t2", &[], vec![step("s2", "dispatch.internal")]);
        t.reads = vec!["t1".to_string()];
        let cfg = doc(vec![
            phase("p1", vec![task("t1", &[], vec![step("s1", "dispatch.internal")])]),
            phase("p2", vec![t]),
        ]);
        let json = serde_json::to_string(&cfg).unwrap();
        let back: MissionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.phases[1].tasks[0].reads, vec!["t1"]);
        assert!(back.is_valid(&["dispatch.internal"]));

        let stripped = json.replace("\"reads\":[\"t1\"],", "").replace(",\"reads\":[\"t1\"]", "");
        assert!(!stripped.contains("reads"), "precondition: field removed");
        let old: MissionConfig = serde_json::from_str(&stripped).unwrap();
        assert!(old.phases[1].tasks[0].reads.is_empty());
    }

    #[test]
    fn duplicate_task_id_is_caught() {
        let cfg = doc(vec![phase(
            "p1",
            vec![
                task("dup", &[], vec![step("s1", "dispatch.internal")]),
                task("dup", &[], vec![step("s2", "dispatch.internal")]),
            ],
        )]);
        let findings = cfg.validate(&["dispatch.internal"]);
        assert!(findings
            .iter()
            .any(|f| f.severity == FindingSeverity::Error && f.message.contains("duplicate task id")));
    }

    #[test]
    fn duplicate_phase_id_is_caught() {
        let cfg = doc(vec![phase("dup", vec![]), phase("dup", vec![])]);
        let findings = cfg.validate(&[]);
        assert!(findings
            .iter()
            .any(|f| f.severity == FindingSeverity::Error && f.message.contains("duplicate phase id")));
    }

    #[test]
    fn unknown_step_kind_is_a_warning_not_an_error() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &[], vec![step("s1", "example.made-up-kind")])],
        )]);
        // An arbitrary kind standing in for any Tier 2/3 kind this call site does not know.
        let findings = cfg.validate(&["dispatch.internal", "procedural.shell"]);
        assert!(findings
            .iter()
            .any(|f| f.severity == FindingSeverity::Warning && f.message.contains("example.made-up-kind")));
        assert!(!findings.iter().any(|f| f.severity == FindingSeverity::Error));
        assert!(cfg.is_valid(&["dispatch.internal", "procedural.shell"]));
    }

    #[test]
    fn empty_known_kinds_skips_the_kind_check_entirely() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &[], vec![step("s1", "anything.at.all")])],
        )]);
        assert!(cfg.validate(&[]).is_empty());
    }

    #[test]
    fn empty_step_kind_is_an_error() {
        let cfg = doc(vec![phase("p1", vec![task("t1", &[], vec![step("s1", "")])])]);
        let findings = cfg.validate(&[]);
        assert!(findings
            .iter()
            .any(|f| f.severity == FindingSeverity::Error && f.path.ends_with(".kind")));
    }

    #[test]
    fn finding_display_renders_level_path_message() {
        let f = ValidationFinding {
            severity: FindingSeverity::Warning,
            path: "phases[0].id".to_string(),
            message: "test message".to_string(),
        };
        assert_eq!(f.to_string(), "[warning] phases[0].id: test message");
    }

    #[test]
    fn zero_step_task_is_an_error() {
        let cfg = doc(vec![phase("p1", vec![task("hollow", &[], vec![])])]);
        let findings = cfg.validate(&[]);
        assert!(
            findings.iter().any(|f| f.severity == FindingSeverity::Error
                && f.path.ends_with(".steps")
                && f.message.contains("hollow")),
            "expected a zero-steps error, got {findings:?}"
        );

        let ok = doc(vec![phase("p1", vec![task("solid", &[], vec![step("s1", "dispatch.internal")])])]);
        assert!(
            !ok.validate(&[]).iter().any(|f| f.severity == FindingSeverity::Error),
            "a one-step task must not trip the zero-step error"
        );
    }


    #[test]
    fn run_on_unknown_value_is_an_error() {
        let mut t = task("t", &[], vec![step("s1", "dispatch.internal")]);
        t.run_on = Some(vec!["complete".to_string(), "maybe".to_string()]);
        let cfg = doc(vec![phase("p1", vec![t])]);
        let findings = cfg.validate(&[]);
        let f = findings
            .iter()
            .find(|f| f.path.ends_with(".run_on") && f.message.contains("maybe"))
            .unwrap_or_else(|| panic!("expected a run_on unknown-value finding, got {findings:?}"));
        assert_eq!(f.severity, FindingSeverity::Error);
    }

    #[test]
    fn run_on_empty_list_is_an_error() {
        let mut t = task("t", &[], vec![step("s1", "dispatch.internal")]);
        t.run_on = Some(Vec::new());
        let cfg = doc(vec![phase("p1", vec![t])]);
        let findings = cfg.validate(&[]);
        let f = findings
            .iter()
            .find(|f| f.path.ends_with(".run_on") && f.severity == FindingSeverity::Error)
            .unwrap_or_else(|| panic!("expected an empty-run_on error finding, got {findings:?}"));
        assert!(f.message.contains("wedge") || f.message.contains("empty"), "{}", f.message);
    }

    #[test]
    fn run_on_absent_or_default_validates_with_no_run_on_finding() {
        let no_field = task("t1", &[], vec![step("s1", "dispatch.internal")]);
        let mut explicit_default = task("t2", &[], vec![step("s2", "dispatch.internal")]);
        explicit_default.run_on = Some(vec!["complete".to_string()]);
        let cfg = doc(vec![phase("p1", vec![no_field, explicit_default])]);
        let findings = cfg.validate(&[]);
        assert!(
            !findings.iter().any(|f| f.path.ends_with(".run_on")),
            "neither an absent run_on nor an explicit [\"complete\"] should produce a finding: {findings:?}"
        );
    }

    #[test]
    fn run_on_omitting_complete_is_a_warning_not_an_error() {
        let mut t = task("t", &[], vec![step("s1", "dispatch.internal")]);
        t.run_on = Some(vec!["error".to_string()]);
        let cfg = doc(vec![phase("p1", vec![t])]);
        let findings = cfg.validate(&[]);
        let f = findings
            .iter()
            .find(|f| f.path.ends_with(".run_on"))
            .unwrap_or_else(|| panic!("expected a run_on omits-complete finding, got {findings:?}"));
        assert_eq!(f.severity, FindingSeverity::Warning, "{f:?}");
        assert!(f.message.contains("complete"), "{}", f.message);
        assert!(cfg.is_valid(&[]));
    }

    #[test]
    fn run_on_including_complete_alongside_error_is_not_a_warning() {
        let mut t = task("t", &[], vec![step("s1", "dispatch.internal")]);
        t.run_on = Some(vec!["complete".to_string(), "error".to_string()]);
        let cfg = doc(vec![phase("p1", vec![t])]);
        let findings = cfg.validate(&[]);
        assert!(
            !findings.iter().any(|f| f.path.ends_with(".run_on")),
            "run_on: [\"complete\", \"error\"] must not trip the omits-complete warning: {findings:?}"
        );
    }



    #[test]
    fn a_task_still_declaring_expand_is_a_loud_validate_error() {
        let json = r#"{"id":"m","name":"M","phases":[{"id":"p1","tasks":[
            {"id":"t1","steps":[{"id":"s1","kind":"dispatch.internal"}],
             "expand":{"over":"items","task_id_pattern":"t-{index}","step_id_pattern":"s-{index}"}}
        ]}]}"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        assert!(cfg.phases[0].tasks[0].extras.contains_key("expand"));

        let findings = cfg.validate(&["dispatch.internal"]);
        let err = findings
            .iter()
            .find(|f| f.severity == FindingSeverity::Error && f.path.ends_with(".expand"))
            .unwrap_or_else(|| panic!("expected an `expand`-removed error, got {findings:?}"));
        assert!(err.message.contains("t1"), "names the task: {}", err.message);
        assert!(
            err.message.contains("REMOVED in schema 2.0"),
            "names the removal + version: {}",
            err.message
        );
        assert!(
            err.message.contains("Declare the expanded tasks explicitly instead"),
            "says what to do instead: {}",
            err.message
        );
    }

    #[test]
    fn a_task_without_expand_in_extras_does_not_trip_the_removed_field_error() {
        let cfg = doc(vec![phase("p1", vec![task("t1", &[], vec![step("s1", "dispatch.internal")])])]);
        assert!(
            !cfg.validate(&["dispatch.internal"]).iter().any(|f| f.path.ends_with(".expand")),
            "a document with no `expand` key must never trip this check"
        );

        // Parsed through serde so `extras` holds another key: catches a guard firing on any extras key.
        let with_other_extras: MissionConfig = serde_json::from_str(
            r#"{
                "id": "t", "name": "T",
                "phases": [{ "id": "p1", "tasks": [{
                    "id": "t1",
                    "notes": "an ordinary extras key, not a removed field",
                    "steps": [{ "id": "s1", "kind": "dispatch.internal" }]
                }]}]
            }"#,
        )
        .expect("parses");
        assert!(
            !with_other_extras.phases[0].tasks[0].extras.is_empty(),
            "precondition: the task must actually carry an extras key"
        );
        assert!(
            !with_other_extras
                .validate(&["dispatch.internal"])
                .iter()
                .any(|f| f.path.ends_with(".expand")),
            "the check must key on `expand` specifically, never on extras being non-empty"
        );
    }

    // Goldens parse the embedded constants directly (`load::find_embedded`), not through the user/on-disk chain,
    // which raced the loader's `#[serial]` tests and read real overrides (#1284).

    fn embedded_config(id: &str) -> MissionConfig {
        let raw = load::find_embedded(id)
            .unwrap_or_else(|| panic!("`{id}` must be in EMBEDDED_MISSION_CONFIGS"));
        serde_json::from_str(raw).unwrap_or_else(|e| panic!("embedded `{id}` must parse: {e}"))
    }

    fn known_kinds() -> Vec<String> {
        crate::step_kinds::StepKindRegistry::with_builtins().ids()
    }


    fn task_of(id: &str, kind: &str) -> TaskConfig {
        serde_json::from_value(serde_json::json!({
            "id": id, "steps": [{"id": format!("{id}-step"), "kind": kind}]
        }))
        .unwrap()
    }

    fn phase_of(id: &str, tasks: Vec<TaskConfig>) -> PhaseConfig {
        serde_json::from_value(serde_json::json!({ "id": id, "tasks": tasks })).unwrap()
    }

    fn wiring_catalog() -> KindCatalog {
        let ports = |requires: &[&str], provides: &[&str]| KindPorts {
            requires: requires.iter().map(|s| s.to_string()).collect(),
            provides: provides.iter().map(|s| s.to_string()).collect(),
            ..KindPorts::default()
        };
        let mut c = KindCatalog::default();
        c.insert("needs", ports(&["plan"], &[]));
        c.insert("makes", ports(&[], &["plan"]));
        c.insert("other", ports(&[], &["text"]));
        c.insert("free", ports(&[], &[]));
        let mut literal = ports(&["plan"], &[]);
        literal.config_supplies = vec![("plan".into(), "plan_file".into())];
        c.insert("needs-or-literal", literal);
        c
    }

    fn errors_of(cfg: &MissionConfig, catalog: &KindCatalog) -> Vec<String> {
        cfg.validate_with(catalog)
            .into_iter()
            .filter(|f| f.severity == FindingSeverity::Error)
            .map(|f| f.to_string())
            .collect()
    }

    #[test]
    fn a_retired_step_kind_id_is_an_error_naming_its_replacement() {
        for (old, new) in [("crawl.unit", "dispatch.unit"), ("crawl.summary", "dispatch.summary")] {
            let cfg = doc(vec![phase_of("p", vec![task_of("t", old)])]);
            let errors = errors_of(&cfg, &KindCatalog::default());
            assert!(
                errors.iter().any(|e| e.contains(old) && e.contains(new)),
                "{old} must be refused naming {new}: {errors:?}"
            );
        }
        let ok = doc(vec![phase_of("p", vec![task_of("t", "dispatch.unit")])]);
        assert!(errors_of(&ok, &KindCatalog::default()).is_empty());
    }

    #[test]
    fn a_required_port_must_be_provided_by_a_task_the_config_wires_in() {
        let catalog = wiring_catalog();
        let mut consumer = task_of("consumer", "needs");
        consumer.depends_on = vec!["producer".into()];

        let cfg = doc(vec![phase_of("a", vec![task_of("producer", "makes")]), phase_of("b", vec![consumer.clone()])]);
        assert!(errors_of(&cfg, &catalog).is_empty(), "{:?}", errors_of(&cfg, &catalog));
        let mut by_reads = consumer.clone();
        by_reads.depends_on.clear();
        by_reads.reads = vec!["producer".into()];
        let cfg = doc(vec![phase_of("a", vec![task_of("producer", "makes")]), phase_of("b", vec![by_reads])]);
        assert!(errors_of(&cfg, &catalog).is_empty());
        let mut by_grow = consumer.clone();
        by_grow.depends_on.clear();
        by_grow.grow = Some(
            serde_json::from_value(serde_json::json!({"from": "producer", "items": "units", "id": "{{item.id}}"})).unwrap(),
        );
        let cfg = doc(vec![phase_of("a", vec![task_of("producer", "makes")]), phase_of("b", vec![by_grow])]);
        assert!(errors_of(&cfg, &catalog).is_empty(), "{:?}", errors_of(&cfg, &catalog));

        let cfg = doc(vec![phase_of("a", vec![task_of("producer", "other")]), phase_of("b", vec![consumer.clone()])]);
        let errors = errors_of(&cfg, &catalog);
        assert_eq!(errors.len(), 1, "{errors:?}");
        for part in ["consumer", "needs", "plan", "producer", "other", "text"] {
            assert!(errors[0].contains(part), "the error names `{part}`: {}", errors[0]);
        }

        let mut alone = consumer.clone();
        alone.depends_on.clear();
        let cfg = doc(vec![phase_of("a", vec![task_of("producer", "makes")]), phase_of("b", vec![alone])]);
        assert_eq!(errors_of(&cfg, &catalog).len(), 1);

        let cfg = doc(vec![phase_of("a", vec![task_of("loner", "free")])]);
        assert!(errors_of(&cfg, &catalog).is_empty());
    }

    #[test]
    fn a_literal_config_value_meets_a_requirement_without_a_producer() {
        let catalog = wiring_catalog();
        let with_config = |config: serde_json::Value| {
            let mut t = task_of("consumer", "needs-or-literal");
            t.steps[0].config = config;
            doc(vec![phase_of("a", vec![t])])
        };
        assert!(errors_of(&with_config(serde_json::json!({"plan_file": "/p.json"})), &catalog).is_empty());
        for unset in [serde_json::json!({}), serde_json::json!({"plan_file": null}), serde_json::json!({"plan_file": " "})] {
            assert_eq!(errors_of(&with_config(unset.clone()), &catalog).len(), 1, "{unset} supplies nothing");
        }
        assert_eq!(errors_of(&with_config(serde_json::json!({"other": "x"})), &catalog).len(), 1);
    }

    #[test]
    fn only_the_consumers_first_step_requirements_are_checked() {
        let catalog = wiring_catalog();
        let two_steps = |first: &str, last: &str| {
            let mut t = task_of("consumer", first);
            t.steps.push(serde_json::from_value(serde_json::json!({"id": "tail", "kind": last})).unwrap());
            t
        };
        let cfg = doc(vec![phase_of("a", vec![two_steps("free", "needs")])]);
        assert!(errors_of(&cfg, &catalog).is_empty(), "a later step's requirement is not wired");
        let cfg = doc(vec![phase_of("a", vec![two_steps("needs", "free")])]);
        assert_eq!(errors_of(&cfg, &catalog).len(), 1, "the first step's requirement is");
    }

    #[test]
    fn only_the_producers_last_step_counts_as_providing() {
        let catalog = wiring_catalog();
        let mut producer = task_of("producer", "makes");
        producer.steps.push(
            serde_json::from_value(serde_json::json!({"id": "tail", "kind": "free"})).unwrap(),
        );
        let mut consumer = task_of("consumer", "needs");
        consumer.depends_on = vec!["producer".into()];
        let cfg = doc(vec![phase_of("a", vec![producer]), phase_of("b", vec![consumer])]);
        assert_eq!(errors_of(&cfg, &catalog).len(), 1);
    }

    fn known_kinds_refs(known: &[String]) -> Vec<&str> {
        known.iter().map(String::as_str).collect()
    }

    #[test]
    fn review_builtin_declares_its_delivering_task_and_crawl_does_not() {
        let cfg = embedded_config("review");
        assert_eq!(cfg.outcome_from.as_deref(), Some("deliver"));
        let deliver = cfg
            .phases
            .iter()
            .flat_map(|p| p.tasks.iter())
            .find(|t| t.id == "deliver")
            .expect("review declares a `deliver` task");
        assert!(deliver.grow.is_none(), "outcome_from may not name a grow template");
        assert!(deliver.is_enabled(), "outcome_from may not name a disabled task");
        let known = known_kinds();
        assert!(
            cfg.is_valid(&known_kinds_refs(&known)),
            "{:?}",
            cfg.validate(&known_kinds_refs(&known))
        );

        assert_eq!(
            embedded_config("crawl").outcome_from,
            None,
            "an errored crawl SUMMARY is a lost tally, not a review that never shipped"
        );
    }

    #[test]
    fn review_builtin_has_the_expected_graph_shape() {
        let cfg = &embedded_config("review");
        assert_eq!(cfg.id, "review");
        assert!(!cfg.inputs.is_empty(), "review declares its runtime inputs");
        // `.github/workflows/darkmux-review.yml` passes these names, so they stay declared.
        for frozen in ["github", "head_sha", "diff_file", "intent_file", "emit"] {
            assert!(
                cfg.inputs.iter().any(|i| i.name == frozen),
                "the workflow's frozen `--param {frozen}=` must stay declared"
            );
        }
        let body = serde_json::to_string(&cfg.phases).expect("phases serialize");
        for input in &cfg.inputs {
            let referenced = body.contains(&format!("{{{{{}}}}}", input.name));
            let ignored = input.ignored.unwrap_or(false);
            let launcher_consumed = matches!(input.name.as_str(), "rules" | "dry_run");
            assert!(
                referenced || ignored || launcher_consumed,
                "input `{}` is declared but nothing references it and it is not marked ignored",
                input.name
            );
        }

        let phase_ids: Vec<&str> = cfg.phases.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(phase_ids, vec!["plan", "review", "summarize", "create-mods", "deliver"]);
        let plan = &cfg.phases[0];
        assert!(!plan.tasks.is_empty(), "one plan task per rule");
        for t in &plan.tasks {
            assert_eq!(t.steps[0].kind, "plan.sites", "task {}", t.id);
        }
        assert_eq!(cfg.outcome_from.as_deref(), Some("deliver"));
    }

    #[test]
    fn coder_phase_builtin_has_the_expected_graph_shape() {
        let cfg = &embedded_config("coder-phase");
        assert_eq!(cfg.id, "coder-phase");
        assert!(
            cfg.inputs.iter().any(|i| i.name == "workdir"),
            "workdir must be declared as a runtime-only input, not a TaskConfig field"
        );

        assert_eq!(cfg.phases.len(), 1);
        let phase = &cfg.phases[0];
        assert_eq!(phase.id, "build");

        // Task ids match `coder-phase.json`'s; persisted ids surface in `mission status`, the viewer and records (#1284).
        let task_ids: Vec<&str> = phase.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(task_ids, vec!["build-worktree", "build-coder", "build-verify"]);

        assert!(phase.tasks[0].depends_on.is_empty());
        assert_eq!(phase.tasks[1].depends_on, vec!["build-worktree"]);
        assert_eq!(phase.tasks[2].depends_on, vec!["build-coder"]);

        assert_eq!(phase.tasks[0].steps[0].id, "build-worktree-step");
        assert_eq!(phase.tasks[1].steps[0].id, "build-coder-step");
        assert_eq!(phase.tasks[2].steps[0].id, "build-verify-step");

        assert_eq!(phase.tasks[0].steps[0].kind, "mission.worktree");
        assert_eq!(phase.tasks[1].steps[0].kind, "mission.coder");
        assert_eq!(phase.tasks[2].steps[0].kind, "mission.verify");

        assert_eq!(phase.tasks[1].role_id.as_deref(), Some("coder"));
        assert_eq!(phase.tasks[2].role_id, None, "mission.verify always dispatches code-reviewer; a role_id there is refused");

        assert_eq!(
            phase.tasks[1].description.as_deref(),
            Some("dispatch `coder` into the worktree")
        );
    }

    #[test]
    fn both_builtins_validate_with_zero_error_findings() {
        let known = known_kinds();
        let known_refs = known_kinds_refs(&known);
        for id in ["review", "coder-phase"] {
            let cfg = embedded_config(id);
            let findings = cfg.validate(&known_refs);
            let errors: Vec<&ValidationFinding> = findings
                .iter()
                .filter(|f| f.severity == FindingSeverity::Error)
                .collect();
            assert!(
                errors.is_empty(),
                "`{id}` must validate with zero Error findings, got: {errors:?}"
            );
            assert!(
                cfg.is_valid(&known_refs),
                "`{id}` must report is_valid() true (Warnings don't block usability)"
            );
        }
    }

    #[test]
    fn a_defaulted_embedded_input_does_not_warn() {
        let known = known_kinds();
        let known_refs = known_kinds_refs(&known);
        for id in ["review", "crawl"] {
            let cfg = embedded_config(id);
            let findings = cfg.validate(&known_refs);
            let input_findings: Vec<&ValidationFinding> =
                findings.iter().filter(|f| f.path == "inputs").collect();
            assert!(
                input_findings.is_empty(),
                "`{id}` must validate with zero findings on the inputs path, got: {input_findings:?}"
            );
            let errors: Vec<&ValidationFinding> = findings
                .iter()
                .filter(|f| f.severity == FindingSeverity::Error)
                .collect();
            assert!(errors.is_empty(), "`{id}` must validate with zero Error findings, got: {errors:?}");
        }
    }

    #[test]
    fn both_builtins_reference_only_tier_3_kinds_unknown_to_tier_1() {
        let known = known_kinds();
        let known_refs = known_kinds_refs(&known);
        for id in ["review", "coder-phase"] {
            let cfg = embedded_config(id);
            let findings = cfg.validate(&known_refs);
            let warnings: Vec<&ValidationFinding> = findings
                .iter()
                .filter(|f| f.severity == FindingSeverity::Warning && f.path.ends_with(".kind"))
                .collect();
            assert!(
                !warnings.is_empty(),
                "`{id}` should warn on its Tier 3 kinds against a Tier-1-only known set"
            );
        }
    }

    /// Enumerated from the embedded set, so a newly added config cannot escape the check.
    #[test]
    fn every_embedded_builtin_declares_the_current_schema_version() {
        let embedded = load::embedded_all();
        assert!(embedded.len() >= 3, "the embedded set should not have shrunk: {embedded:?}");
        for (id, _) in embedded {
            let cfg = embedded_config(id);
            assert_eq!(
                cfg.schema_version.as_deref(),
                Some(MISSION_CONFIG_SCHEMA),
                "embedded `{id}` declares `{:?}`, but the current schema is `{MISSION_CONFIG_SCHEMA}` \
                 — every built-in ships on the current version",
                cfg.schema_version
            );
        }
    }

    #[test]
    fn machine_status_builtin_is_a_read_only_procedural_config() {
        let cfg = embedded_config("machine-status");
        assert_eq!(cfg.id, "machine-status");
        assert!(!cfg.extras.contains_key("panel"), "the retired `panel` block must be gone");
        assert!(
            cfg.description.as_deref().unwrap_or("").to_ascii_lowercase().contains("loaded"),
            "the router matches on the config description"
        );

        let steps: Vec<&StepConfig> =
            cfg.phases.iter().flat_map(|p| p.tasks.iter()).flat_map(|t| t.steps.iter()).collect();
        assert_eq!(steps.len(), 1, "one read-only shell step: {steps:?}");
        assert_eq!(steps[0].kind, "procedural.shell", "procedural-only, so the panel runs it ephemerally");
        let command = steps[0].config["command"].as_str().expect("the shell step names its command");
        assert!(command.contains("machine status"), "{command}");
        assert!(
            command.contains("\"${DARKMUX_BIN:-darkmux}\""),
            "the step must call THIS darkmux (`DARKMUX_BIN`, #2310 P4e), not whatever is on PATH: {command}"
        );
        assert!(!command.contains("eject"), "read-only: nothing that mutates machine state (#2918): {command}");

        let known = known_kinds();
        let known_refs = known_kinds_refs(&known);
        let errors: Vec<_> =
            cfg.validate(&known_refs).into_iter().filter(|f| f.severity == FindingSeverity::Error).collect();
        assert!(errors.is_empty(), "machine-status must validate clean: {errors:?}");
    }

    #[test]
    fn both_builtins_round_trip_through_json() {
        for id in ["review", "coder-phase"] {
            let cfg = embedded_config(id);
            let json = serde_json::to_string(&cfg).unwrap();
            let back: MissionConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(cfg, back, "`{id}` must round-trip through JSON unchanged");
        }
    }


    #[test]
    fn crawl_builtin_validates_with_zero_error_findings_and_plans_one_task_per_rule() {
        let known = known_kinds();
        let known_refs = known_kinds_refs(&known);
        let cfg = embedded_config("crawl");
        assert_eq!(cfg.id, "crawl");
        let phase_ids: Vec<&str> = cfg.phases.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(phase_ids, vec!["plan", "crawl", "summarize", "create-mods"], "{phase_ids:?}");
        const RULES: [&str; 4] =
            ["unnamed-predicate", "swallowed-error", "doc-contradicts-code", "stale-consumer"];

        let plan = &cfg.phases[0];
        let rules: Vec<&str> = plan
            .tasks
            .iter()
            .map(|t| t.steps[0].config["rule"].as_str().expect("each plan step names its rule"))
            .collect();
        assert_eq!(rules, RULES.to_vec());
        assert!(plan.tasks.iter().all(|t| t.steps.len() == 1 && t.steps[0].kind == "crawl.plan"));

        let crawl = &cfg.phases[1];
        assert_eq!(crawl.tasks.len(), RULES.len());
        for (task, rule) in crawl.tasks.iter().zip(RULES) {
            assert_eq!(task.role_id.as_deref(), Some("crawler"));
            assert_eq!(task.depends_on, vec![format!("plan-{rule}")]);
            let grow = task.grow.as_ref().unwrap_or_else(|| panic!("`{}` must be a grow template", task.id));
            assert_eq!(grow.from, format!("plan-{rule}"), "each track grows from its OWN plan");
            assert_eq!(grow.items, "units");
            assert_eq!(grow.config["plan"], serde_json::json!("{{from.output}}"));
            assert_eq!(grow.config["unit"], serde_json::json!("{{item.id}}"));
            assert_eq!(grow.config["rule"], serde_json::json!(rule));
            assert_eq!(task.steps[0].kind, "dispatch.unit");
        }

        let summarize = &cfg.phases[2];
        assert_eq!(summarize.tasks.len(), 1);
        assert_eq!(summarize.tasks[0].steps[0].kind, "dispatch.summary");

        let create_mods = &cfg.phases[3];
        assert_eq!(create_mods.tasks.len(), 1);
        let t = &create_mods.tasks[0];
        assert_eq!(t.enabled, Some(false), "create-mods ships OFF; the FIELD is the gate");
        assert_eq!(t.role_id.as_deref(), Some("coder"));
        assert_eq!(t.depends_on, vec!["summary".to_string()]);
        assert_eq!(t.steps.len(), 1);
        assert_eq!(t.steps[0].kind, "dispatch.internal");
        let grow = t.grow.as_ref().expect("create-mods is a grow template");
        assert_eq!(grow.from, "summary");
        assert_eq!(
            grow.items, "finding_refs",
            "the summary's ROSTER of findings, not its `findings` COUNT"
        );
        assert_eq!(
            grow.id,
            "{{item.id}}",
            "the id is the key with `/` swapped out — a key is not one id segment"
        );
        assert_eq!(
            grow.config["brief_refs"],
            serde_json::json!([{"kind": "finding", "key": "{{item.key}}"}]),
            "each grown step carries the finding it was grown from"
        );
        assert_eq!(grow.config["workdir"], serde_json::json!("{{item.tree_root}}"));
        let message = grow.config["message"].as_str().expect("the create-mod brief");
        assert!(message.contains("create_mod"), "the coder's product is a mod: {message}");
        assert!(message.contains("`for`"), "named for the finding: {message}");
        let findings = cfg.validate(&known_refs);
        let errors: Vec<&ValidationFinding> =
            findings.iter().filter(|f| f.severity == FindingSeverity::Error).collect();
        assert!(errors.is_empty(), "`crawl` must validate with zero Error findings, got: {errors:?}");
        assert!(cfg.is_valid(&known_refs));
    }

    #[test]
    fn crawl_builtin_declares_every_launcher_input() {
        let cfg = embedded_config("crawl");
        let names: Vec<&str> = cfg.inputs.iter().map(|i| i.name.as_str()).collect();
        // The retired launcher's inputs are asserted absent, so a copy-paste never reintroduces one.
        assert_eq!(
            names,
            vec!["workspace", "rules", "max_sites_per_unit", "max_est_tokens_per_unit", "no_fetch", "dry_run"],
            "{names:?}"
        );
        assert!(
            cfg.inputs.iter().find(|i| i.name == "workspace").is_some_and(|i| i.required == Some(true)),
            "every `crawl.plan` step reads `workspace`, so it is required"
        );
    }

    #[test]
    fn crawl_builtin_round_trips_through_json() {
        let cfg = embedded_config("crawl");
        let json = serde_json::to_string(&cfg).unwrap();
        let back: MissionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back, "`crawl` must round-trip through JSON unchanged");
    }

    #[test]
    fn document_round_trips_through_json() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task(
                "t1",
                &[],
                vec![StepConfig {
                    enabled: None,
                    id: "s1".to_string(),
                    kind: "dispatch.internal".to_string(),
                    config: serde_json::json!({"role": "coder"}),
                    gate: None,
                    extras: BTreeMap::new(),
                }],
            )],
        )]);
        let json = serde_json::to_string(&cfg).unwrap();
        let back: MissionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
    }


    #[test]
    fn a_pre_2_2_document_with_no_gate_field_parses_clean() {
        let json = r#"{"id":"m","name":"M","phases":[{"id":"p1","tasks":[
            {"id":"t1","steps":[{"id":"s1","kind":"procedural.noop"}]}
        ]}]}"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.phases[0].tasks[0].steps[0].gate, None);
        assert!(cfg.validate(&["procedural.noop"]).is_empty());
    }

    #[test]
    fn a_gate_operator_step_round_trips_through_json() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &[], vec![gated_step("s1", "procedural.noop", crate::gate::GATE_KIND_OPERATOR)])],
        )]);
        assert_eq!(cfg.phases[0].tasks[0].steps[0].gate.as_deref(), Some(crate::gate::GATE_KIND_OPERATOR));
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"gate\":\"operator\""), "{json}");
        let back: MissionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
        assert!(
            cfg.validate(&["procedural.noop"]).is_empty(),
            "a recognized gate value must validate clean: {:?}",
            cfg.validate(&["procedural.noop"])
        );
    }

    #[test]
    fn an_unrecognized_gate_value_is_a_validate_time_warning_not_an_error() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t1", &[], vec![gated_step("s1", "procedural.noop", "some-future-kind")])],
        )]);
        let findings = cfg.validate(&["procedural.noop"]);
        let f = findings
            .iter()
            .find(|f| f.path.ends_with(".gate"))
            .unwrap_or_else(|| panic!("expected a `.gate` finding, got {findings:?}"));
        assert_eq!(f.severity, FindingSeverity::Warning, "unrecognized ≠ malformed — a Warning, not an Error");
        assert!(f.message.contains("some-future-kind"), "{}", f.message);
        assert!(
            f.message.contains("FAILS CLOSED"),
            "the finding must say the RUN-time behavior is fail-closed, not silently ungated: {}",
            f.message
        );
        assert!(cfg.is_valid(&["procedural.noop"]));
    }


    #[test]
    fn phase_and_task_display_name_parse_and_round_trip() {
        let json = r#"{
            "id": "m", "name": "M",
            "phases": [{
                "id": "p1", "display_name": "Investigate",
                "tasks": [{"id": "t1", "display_name": "Bundle"}]
            }]
        }"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.phases[0].display_name.as_deref(), Some("Investigate"));
        assert_eq!(cfg.phases[0].tasks[0].display_name.as_deref(), Some("Bundle"));
        let back = serde_json::to_string(&cfg).unwrap();
        let cfg2: MissionConfig = serde_json::from_str(&back).unwrap();
        assert_eq!(cfg, cfg2);
    }

    #[test]
    fn display_name_absent_is_not_drift() {
        let cfg = doc(vec![phase("p1", vec![task("t1", &[], vec![step("s1", "dispatch.internal")])])]);
        assert!(cfg.phases[0].display_name.is_none());
        assert!(cfg.phases[0].tasks[0].display_name.is_none());
        assert!(cfg.validate(&["dispatch.internal"]).is_empty());
    }

    #[test]
    fn schema_version_constant_is_4_1() {
        // History per bump: #1550, #1684, #1685, #2299, #2300, #2310.
        assert_eq!(MISSION_CONFIG_SCHEMA, "4.1");
    }


    fn grow_doc(from_phase: &str, consumer_phase: &str) -> MissionConfig {
        let producer = task("plan-task", &[], vec![step("plan-step", "procedural.shell")]);
        let mut template = task("unit-task", &[], vec![step("unit-step", "procedural.noop")]);
        template.grow = Some(GrowSpec {
            from: "plan-task".into(),
            items: "units".into(),
            id: "{{item.id}}".into(),
            config: serde_json::json!({ "unit": "{{item.id}}" }),
            extras: BTreeMap::new(),
        });
        let mut phases = vec![phase("p1", vec![]), phase("p2", vec![])];
        for p in &mut phases {
            if p.id == from_phase {
                p.tasks.push(producer.clone());
            }
            if p.id == consumer_phase {
                p.tasks.push(template.clone());
            }
        }
        MissionConfig { phases, ..doc(Vec::new()) }
    }

    fn grow_errors(config: &MissionConfig) -> Vec<String> {
        config
            .validate(&["procedural.shell", "procedural.noop"])
            .into_iter()
            .filter(|f| f.severity == FindingSeverity::Error)
            .map(|f| format!("{}: {}", f.path, f.message))
            .collect()
    }

    fn grow_warnings(config: &MissionConfig) -> Vec<String> {
        config
            .validate(&["procedural.shell", "procedural.noop"])
            .into_iter()
            .filter(|f| f.severity == FindingSeverity::Warning)
            .map(|f| format!("{}: {}", f.path, f.message))
            .collect()
    }

    fn input_named(name: &str) -> MissionInput {
        MissionInput {
            name: name.to_string(),
            description: None,
            required: None,
            default: None,
            ignored: None,
            ignored_reason: None,
            whole_number: None,
            extras: BTreeMap::new(),
        }
    }


    #[test]
    fn a_static_step_typo_is_a_validate_error() {
        let mut s = step("s", "procedural.noop");
        s.config = serde_json::json!({"intent_file": "{{intent_fle}}"});
        let cfg = doc(vec![phase("p1", vec![task("t", &[], vec![s])])]);
        let errs = grow_errors(&cfg);
        assert!(errs.iter().any(|e| e.contains("step `s`") && e.contains("intent_fle")), "{errs:?}");
    }

    #[test]
    fn a_grow_config_typo_is_a_validate_error() {
        let mut t = task("t", &[], vec![step("s", "procedural.noop")]);
        t.grow = Some(GrowSpec {
            from: "other".to_string(),
            items: "units".to_string(),
            id: "{{item.id}}".to_string(),
            config: serde_json::json!({"intent_file": "{{intent_fle}}"}),
            extras: BTreeMap::new(),
        });
        let cfg = doc(vec![phase("p1", vec![t])]);
        let errs = grow_errors(&cfg);
        assert!(
            errs.iter().any(|e| e.contains("grow.config") && e.contains("intent_fle")),
            "{errs:?}"
        );
    }

    #[test]
    fn a_from_dot_typo_is_a_validate_error_naming_the_grow_namespace() {
        let mut t = task("t", &[], vec![step("s", "procedural.noop")]);
        t.grow = Some(GrowSpec {
            from: "other".to_string(),
            items: "units".to_string(),
            id: "{{item.id}}".to_string(),
            config: serde_json::json!({"plan": "{{from.typo}}"}),
            extras: BTreeMap::new(),
        });
        let cfg = doc(vec![phase("p1", vec![t])]);
        let errs = grow_errors(&cfg);
        assert!(errs.iter().any(|e| e.contains("from.output")), "{errs:?}");
    }


    #[test]
    fn an_embedded_placeholder_naming_an_optional_input_is_a_validate_warning() {
        let mut s = step("s", "procedural.noop");
        s.config = serde_json::json!({"label": "run-{{tag}}"});
        let cfg = MissionConfig {
            inputs: vec![input_named("workspace"), MissionInput { required: Some(false), ..input_named("tag") }],
            ..doc(vec![phase("p1", vec![task("t", &[], vec![s])])])
        };
        assert!(grow_errors(&cfg).is_empty(), "a document is still USABLE, just flagged");
        let warns = grow_warnings(&cfg);
        assert!(warns.iter().any(|w| w.contains("tag") && w.contains("optional")), "{warns:?}");
    }

    #[test]
    fn an_embedded_placeholder_naming_a_required_input_is_never_flagged() {
        let mut s = step("s", "procedural.noop");
        s.config = serde_json::json!({"label": "run-{{tag}}"});
        let cfg = MissionConfig {
            inputs: vec![MissionInput { required: Some(true), ..input_named("tag") }],
            ..doc(vec![phase("p1", vec![task("t", &[], vec![s])])])
        };
        let warns = grow_warnings(&cfg);
        assert!(!warns.iter().any(|w| w.contains("tag")), "{warns:?}");
    }

    #[test]
    fn a_whole_value_placeholder_for_an_optional_input_is_never_flagged() {
        let mut s = step("s", "procedural.noop");
        s.config = serde_json::json!({"tag": "{{tag}}"});
        let cfg = MissionConfig {
            inputs: vec![MissionInput { required: Some(false), ..input_named("tag") }],
            ..doc(vec![phase("p1", vec![task("t", &[], vec![s])])])
        };
        let warns = grow_warnings(&cfg);
        assert!(!warns.iter().any(|w| w.contains("tag")), "{warns:?}");
    }


    #[test]
    fn ignored_true_with_required_true_is_a_validate_error() {
        let cfg = MissionConfig {
            inputs: vec![MissionInput { required: Some(true), ignored: Some(true), ..input_named("x") }],
            ..doc(vec![])
        };
        let errs = grow_errors(&cfg);
        assert!(errs.iter().any(|e| e.contains('x') && e.contains("ignored") && e.contains("required")), "{errs:?}");
    }

    #[test]
    fn required_true_with_a_default_is_a_validate_error() {
        let cfg = MissionConfig {
            inputs: vec![MissionInput {
                required: Some(true),
                default: Some(serde_json::json!("0")),
                ..input_named("x")
            }],
            ..doc(vec![])
        };
        let errs = grow_errors(&cfg);
        assert!(
            errs.iter().any(|e| e.contains('x') && e.contains("required") && e.contains("default")),
            "{errs:?}"
        );
    }

    #[test]
    fn an_optional_input_with_a_default_is_clean() {
        let cfg = MissionConfig {
            inputs: vec![MissionInput {
                required: Some(false),
                default: Some(serde_json::json!("0")),
                ..input_named("x")
            }],
            ..doc(vec![])
        };
        assert!(grow_errors(&cfg).is_empty(), "{:?}", grow_errors(&cfg));
        assert!(
            grow_warnings(&cfg).iter().all(|w| !w.contains("default")),
            "{:?}",
            grow_warnings(&cfg)
        );
    }

    #[test]
    fn ignored_true_without_a_reason_is_a_validate_warning_not_an_error() {
        let cfg = MissionConfig {
            inputs: vec![MissionInput { ignored: Some(true), ..input_named("x") }],
            ..doc(vec![])
        };
        assert!(grow_errors(&cfg).is_empty(), "no reason is a smell, not a hard error");
        let warns = grow_warnings(&cfg);
        assert!(warns.iter().any(|w| w.contains('x') && w.contains("ignored_reason")), "{warns:?}");
    }

    #[test]
    fn ignored_true_with_a_reason_is_clean() {
        let cfg = MissionConfig {
            inputs: vec![MissionInput {
                ignored: Some(true),
                ignored_reason: Some("kept for parity".to_string()),
                whole_number: None,
                ..input_named("x")
            }],
            ..doc(vec![])
        };
        assert!(grow_errors(&cfg).is_empty());
        assert!(grow_warnings(&cfg).iter().all(|w| !w.contains("ignored_reason")), "{:?}", grow_warnings(&cfg));
    }

    #[test]
    fn a_grow_block_parses_off_the_wire_and_round_trips() {
        let json = r#"{
            "id": "g", "name": "G", "phases": [
              {"id": "p1", "tasks": [{"id": "plan-task", "steps": [
                 {"id": "plan-step", "kind": "procedural.shell", "config": {}}]}]},
              {"id": "p2", "tasks": [{"id": "unit-task",
                 "grow": {"from": "plan-task", "items": "units", "id": "{{item.id}}",
                          "config": {"unit": "{{item.id}}", "rule": "{{item.rule}}"}},
                 "steps": [{"id": "unit-step", "kind": "procedural.noop", "config": {}}]}]}
            ]}"#;
        let cfg: MissionConfig = serde_json::from_str(json).expect("a 3.2 document parses");
        let grow = cfg.phases[1].tasks[0].grow.as_ref().expect("grow parsed");
        assert_eq!(grow.from, "plan-task");
        assert_eq!(grow.items, "units");
        assert_eq!(grow.id, "{{item.id}}");
        assert_eq!(grow.config["rule"], serde_json::json!("{{item.rule}}"));
        let again: MissionConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(again, cfg);
        assert!(grow_errors(&cfg).is_empty(), "{:?}", grow_errors(&cfg));
    }

    #[test]
    fn a_task_with_no_grow_omits_the_key_entirely() {
        let cfg = doc(vec![phase(
            "p1",
            vec![task("t", &[], vec![step("s", "procedural.noop")])],
        )]);
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(!text.contains("grow"), "an absent grow must not serialize: {text}");
    }

    #[test]
    fn a_same_phase_grow_from_is_an_error_naming_the_phase_boundary() {
        let errs = grow_errors(&grow_doc("p2", "p2"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("same phase"), "{errs:?}");
        assert!(errs[0].contains("PHASE BOUNDARY"), "{errs:?}");
    }

    #[test]
    fn a_later_phase_grow_from_is_an_error() {
        let errs = grow_errors(&grow_doc("p2", "p1"));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("later phase"), "{errs:?}");
    }

    #[test]
    fn an_earlier_phase_grow_from_validates_clean() {
        assert!(grow_errors(&grow_doc("p1", "p2")).is_empty());
    }

    #[test]
    fn an_unknown_or_self_referential_grow_from_is_an_error() {
        let mut cfg = grow_doc("p1", "p2");
        cfg.phases[1].tasks[0].grow.as_mut().unwrap().from = "nope".into();
        assert!(grow_errors(&cfg).iter().any(|e| e.contains("unknown task id")), "{:?}", grow_errors(&cfg));
        cfg.phases[1].tasks[0].grow.as_mut().unwrap().from = "unit-task".into();
        assert!(grow_errors(&cfg).iter().any(|e| e.contains("grows from itself")), "{:?}", grow_errors(&cfg));
    }

    #[test]
    fn empty_grow_fields_and_a_non_object_config_are_errors() {
        let mut cfg = grow_doc("p1", "p2");
        {
            let g = cfg.phases[1].tasks[0].grow.as_mut().unwrap();
            g.items = "  ".into();
            g.id = String::new();
            g.config = serde_json::json!([1, 2]);
        }
        let errs = grow_errors(&cfg);
        assert_eq!(errs.len(), 3, "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("grow.items")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("grow.id")), "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("must be an object")), "{errs:?}");
    }

    #[test]
    fn depending_on_a_grow_template_is_an_error() {
        let mut cfg = grow_doc("p1", "p2");
        let mut consumer = task("after", &["unit-task"], vec![step("after-step", "procedural.noop")]);
        consumer.reads = vec!["unit-task".into()];
        cfg.phases.push(phase("p3", vec![consumer]));
        let errs = grow_errors(&cfg);
        assert_eq!(errs.len(), 2, "one per relation: {errs:?}");
        assert!(errs.iter().all(|e| e.contains("grow` TEMPLATE")), "{errs:?}");
    }


    #[test]
    fn outcome_from_naming_a_real_task_validates_clean() {
        let cfg = MissionConfig {
            outcome_from: Some("t".into()),
            ..doc(vec![phase("p1", vec![task("t", &[], vec![step("s", "procedural.noop")])])])
        };
        assert!(grow_errors(&cfg).is_empty(), "{:?}", grow_errors(&cfg));
    }

    #[test]
    fn outcome_from_naming_an_unknown_task_is_an_error() {
        let cfg = MissionConfig {
            outcome_from: Some("no-such-task".into()),
            ..doc(vec![phase("p1", vec![task("t", &[], vec![step("s", "procedural.noop")])])])
        };
        let errs = grow_errors(&cfg);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].starts_with("outcome_from:"), "{errs:?}");
        assert!(errs[0].contains("unknown task id \"no-such-task\""), "{errs:?}");
    }

    #[test]
    fn outcome_from_naming_a_grow_template_is_an_error() {
        let mut cfg = grow_doc("p1", "p2");
        cfg.outcome_from = Some("unit-task".into());
        let errs = grow_errors(&cfg);
        assert!(
            errs.iter().any(|e| e.starts_with("outcome_from:") && e.contains("TEMPLATE")),
            "{errs:?}"
        );
    }

    #[test]
    fn outcome_from_naming_a_disabled_task_is_an_error() {
        let mut cfg = doc(vec![phase("p1", vec![task("t", &[], vec![step("s", "procedural.noop")])])]);
        cfg.phases[0].tasks[0].enabled = Some(false);
        cfg.outcome_from = Some("t".into());
        let errs = grow_errors(&cfg);
        assert!(
            errs.iter().any(|e| e.starts_with("outcome_from:") && e.contains("disabled")),
            "{errs:?}"
        );
    }

    #[test]
    fn outcome_from_naming_a_task_under_a_disabled_phase_is_an_error() {
        let mut cfg = doc(vec![phase("p1", vec![task("t", &[], vec![step("s", "procedural.noop")])])]);
        cfg.phases[0].enabled = Some(false);
        cfg.outcome_from = Some("t".into());
        let errs = grow_errors(&cfg);
        assert!(
            errs.iter().any(|e| e.starts_with("outcome_from:") && e.contains("disabled")),
            "{errs:?}"
        );
    }

    #[test]
    fn outcome_from_naming_an_enabled_task_in_a_document_with_other_disabled_tasks_validates_clean() {
        let mut cfg = doc(vec![phase(
            "p1",
            vec![
                task("live", &[], vec![step("s1", "procedural.noop")]),
                task("dead", &[], vec![step("s2", "procedural.noop")]),
            ],
        )]);
        cfg.phases[0].tasks[1].enabled = Some(false);
        cfg.outcome_from = Some("live".into());
        assert!(grow_errors(&cfg).is_empty(), "{:?}", grow_errors(&cfg));
    }

    #[test]
    fn absent_outcome_from_is_never_a_validation_error() {
        let cfg = doc(vec![phase("p1", vec![task("t", &[], vec![step("s", "procedural.noop")])])]);
        assert!(cfg.outcome_from.is_none());
        assert!(grow_errors(&cfg).is_empty(), "{:?}", grow_errors(&cfg));
    }


    #[test]
    fn a_document_carrying_a_panel_block_is_refused_naming_the_replacement() {
        let json = r#"{"id":"x","name":"X","panel":{"description":"d"}}"#;
        let cfg: MissionConfig = serde_json::from_str(json).unwrap();
        let findings = cfg.validate(&[]);
        let hit = findings
            .iter()
            .find(|f| f.path == "panel")
            .expect("a document still declaring `panel` must be flagged");
        assert_eq!(hit.severity, FindingSeverity::Error);
        assert!(hit.message.contains("/mission launch <id>"), "{}", hit.message);
    }

    #[test]
    fn the_unknown_key_gate_names_the_replacement_for_panel() {
        let reason = retired_key("panel").expect("`panel` is a retired key");
        assert!(reason.contains("/mission launch <id>"), "{reason}");
    }

    #[test]
    fn a_document_without_panel_validates_clean() {
        assert!(doc(vec![]).validate(&[]).is_empty());
    }

    #[test]
    fn every_builtin_config_is_free_of_the_retired_panel_block() {
        for (id, _) in load::EMBEDDED_MISSION_CONFIGS {
            let cfg = embedded_config(id);
            assert!(!cfg.extras.contains_key("panel"), "built-in `{id}` still carries `panel`");
        }
    }


    #[test]
    fn reads_naming_the_reserved_panel_args_id_never_dangles() {
        let mut t = task("t1", &[], vec![step("s1", "procedural.shell")]);
        t.reads = vec![PANEL_ARGS_TASK_ID.to_string()];
        let cfg = doc(vec![phase("p1", vec![t])]);
        let findings = cfg.validate(&["procedural.shell"]);
        assert!(
            findings.iter().all(|f| f.severity != FindingSeverity::Error),
            "a reads entry naming the reserved panel-args id must never be treated as dangling: {findings:?}"
        );
    }

    #[test]
    fn depends_on_naming_the_reserved_panel_args_id_never_dangles() {
        let mut t = task("t1", &[], vec![step("s1", "procedural.shell")]);
        t.depends_on = vec![PANEL_ARGS_TASK_ID.to_string()];
        let cfg = doc(vec![phase("p1", vec![t])]);
        let findings = cfg.validate(&["procedural.shell"]);
        assert!(
            findings.iter().all(|f| f.severity != FindingSeverity::Error),
            "a depends_on entry naming the reserved panel-args id must never be treated as dangling: {findings:?}"
        );
    }

    /// Why: #3741.
    #[test]
    fn validate_refuses_path_traversal_and_invalid_phase_task_and_step_ids() {
        let mut cfg = doc(vec![phase(
            "../bad-phase",
            vec![task("bad/task", &[], vec![step("../bad-step", "procedural.shell")])],
        )]);
        cfg.id = "../bad-config".to_string();
        let findings = cfg.validate(&["procedural.shell"]);
        let errors: Vec<&str> = findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::Error)
            .map(|f| f.path.as_str())
            .collect();
        assert!(errors.contains(&"id"), "{findings:?}");
        assert!(errors.contains(&"phases[0].id"), "{findings:?}");
        assert!(errors.contains(&"phases[0].tasks[0].id"), "{findings:?}");
        assert!(errors.contains(&"phases[0].tasks[0].steps[0].id"), "{findings:?}");
    }
}
