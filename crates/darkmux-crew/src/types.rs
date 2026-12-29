//! Schema types for the crew architecture. User files under `~/.darkmux/<entity-type>/` take precedence over
//! bundled templates, which are starting points only.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use darkmux_types::{Capability, CapabilityProfile};

/// A named skill: keyword weights the allocator routes mission work by, and the capability profile model
/// selection composes per role (union-via-max). Why: #450.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Skill {
    pub id: String,
    /// (#3035) Data-shape version (`darkmux_types::data_version::SKILL_SCHEMA_VERSION`). Absent is accepted; a
    /// newer value is refused by the unknown-key gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    pub description: String,
    #[serde(default)]
    pub keywords: Vec<KeywordWeight>,
    /// (#450) The AI capabilities this skill demands, by relative weight. Absent is empty: the skill demands nothing.
    #[serde(default)]
    #[schemars(with = "darkmux_types::CapabilityProfileSchema")]
    pub capabilities: CapabilityProfile,
}

/// A keyword paired with a relevance weight (0.0–1.0).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct KeywordWeight {
    pub keyword: String,
    pub weight: f32,
}

/// Role positioning within a crew.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    Lead,
    Support,
}

/// Escalation contract — what a role does when it can't solve an issue.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EscalationContract {
    BailWithExplanation,
    RetryWithHint,
    HandOffTo(String), // role id to hand off to
}

impl EscalationContract {
    pub fn kind(&self) -> EscalationKind {
        match self {
            EscalationContract::BailWithExplanation => EscalationKind::BailWithExplanation,
            EscalationContract::RetryWithHint => EscalationKind::RetryWithHint,
            EscalationContract::HandOffTo(_) => EscalationKind::HandOffTo,
        }
    }
}

/// The three escalation contracts by name: what the role index stores and
/// `darkmux role` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EscalationKind {
    BailWithExplanation,
    RetryWithHint,
    HandOffTo,
}

impl EscalationKind {
    /// The kebab-case tag, as stored in the index and printed.
    pub fn tag(self) -> &'static str {
        match self {
            EscalationKind::BailWithExplanation => "bail-with-explanation",
            EscalationKind::RetryWithHint => "retry-with-hint",
            EscalationKind::HandOffTo => "hand-off-to",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        [Self::BailWithExplanation, Self::RetryWithHint, Self::HandOffTo]
            .into_iter()
            .find(|k| k.tag() == tag)
    }
}

/// A single role definition: skills, tool palette, escalation behavior.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Role {
    pub id: String,
    /// (#3035) Data-shape version (`darkmux_types::data_version::ROLE_SCHEMA_VERSION`). Absent is accepted; a
    /// newer value is refused by the unknown-key gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    pub description: String,
    #[serde(default)]
    pub skills: Vec<String>, // skill ids
    pub tool_palette: ToolPalette,
    pub escalation_contract: EscalationContract,
    /// (#1038) JSON Schema the endpoint grammar-constrains the final output to, for tool-less roles only: a grammar
    /// lock precludes `tool_calls`. Free-form by contract (#3035).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    /// The sibling `<role-id>.md` prompt file's path; the loader resolves it and never reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_path: Option<PathBuf>,
    /// (#377) Per-role escalation bound; overrides the profile's `bail_after_compactions` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bail_after_compactions: Option<u32>,
    /// (#425, #590) `specialist` (agent loop, autonomous-dispatch preamble) or `utility` (bounded I/O, no preamble).
    /// Absent is `specialist`; `validate_role_family` in `loader.rs` refuses any other value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_family: Option<String>,
    /// (#457) Per-role overrides of the runtime's feedback-injection templates, keyed by signal kind (`cycle_suspected`,
    /// `tool_failure_cascade`); a missing key uses the built-in default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_templates: Option<std::collections::BTreeMap<String, String>>,
}

impl Role {
    /// (#425) Absent `role_family` is a specialist and gets the autonomous-dispatch preamble; only `utility` opts out.
    pub fn is_specialist(&self) -> bool {
        !matches!(self.role_family.as_deref(), Some("utility"))
    }

    /// (#450) Union-via-max of the skills' profiles: each dimension takes its strongest demand. Unknown skill ids are
    /// skipped, since the index rebuild validates them.
    pub fn capabilities<'a, F>(&self, skill_lookup: F) -> CapabilityProfile
    where
        F: Fn(&str) -> Option<&'a Skill>,
    {
        let mut profile: CapabilityProfile = CapabilityProfile::new();
        for skill_id in &self.skills {
            let Some(skill) = skill_lookup(skill_id) else {
                continue;
            };
            for (cap, weight) in &skill.capabilities {
                // Why: #450. `NaN > x` is always false, so a NaN or negative weight from an edited manifest is skipped explicitly.
                if !weight.is_finite() || *weight < 0.0 {
                    continue;
                }
                let entry = profile.entry(*cap).or_insert(0.0);
                if *weight > *entry {
                    *entry = *weight;
                }
            }
        }
        profile
    }
}

/// Which tool operations a role is allowed or denied.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ToolPalette {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// A single crew member: which role they play and their position.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CrewMember {
    pub role_id: String,
    pub position: Position,
}

/// A crew — a named collection of role assignments.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Crew {
    pub id: String,
    /// (#3035) Data-shape version (`darkmux_types::data_version::CREW_SCHEMA_VERSION`). Absent is accepted; a
    /// newer value is refused by the unknown-key gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    pub description: String,
    #[serde(default)]
    pub members: Vec<CrewMember>,
}

/// Status of a mission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum MissionStatus {
    /// A mission that is running or ready to run.
    ///
    /// RETIRED FOREVER (5.0, #2954, #2996): `paused`, `paused_ts`,
    /// `mission.pause` and `mission.resume` are never to be reused. An
    /// archive holds the no-op pauses those names recorded, and reusing a
    /// name for a real pause would resurrect them as one. A future operator
    /// pause is a separate mission field (`hold`) with new flow actions
    /// (`mission.hold` / `mission.release`).
    #[default]
    Active,
    /// Terminal (SUCCESS path). Named for the `mission finalize` verb.
    Finalized,
    /// Terminal (FAILURE path). A mission the operator tore down with
    /// `mission abort`, or one reconciled after its process died.
    ///
    /// (#1627) Before this existed, `abort` wrote `Finalized` — the status
    /// whose own doc, one line up, calls it the SUCCESS path. So a review that
    /// completed and a review someone killed were the same value on disk, and
    /// the board could not tell them apart: 6 of 51 phase-bearing missions on
    /// the operator's machine read `FINALIZED` with ZERO phases complete.
    /// Failures wearing the success label, which is the one thing a status
    /// column must never do.
    ///
    /// Deliberately a distinct TERMINAL rather than a flavor of Finalized:
    /// both end the mission, but only one of them means the work happened.
    Aborted,
    /// (#3035) A status a newer darkmux wrote that this build does not know.
    /// Never written by this build, and never read as a success, a failure or
    /// work to run: every consumer treats it as a mission it cannot reason
    /// about, and no lifecycle verb moves it.
    #[serde(other)]
    Unknown,
}

/// A mission — a named objective tying phases together.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Mission {
    pub id: String,
    pub description: String,
    #[serde(default)]
    pub status: MissionStatus,
    /// The mission's phases.
    #[serde(default)]
    pub phase_ids: Vec<String>,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub created_ts: u64,
    /// When the mission first transitioned to `Active`. None until
    /// `mission launch` starts it. Used by the wall-clock UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub started_ts: Option<u64>,
    /// When the mission transitioned to `Finalized`. Finalized is
    /// terminal — once set, lifecycle verbs can't move the mission
    /// elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub finalized_ts: Option<u64>,
    /// (#815) The operator's VERBATIM intent (a config's `source_input` key) — the
    /// unabridged prose that was summarized into the
    /// description + phase descriptions. `mission run` dispatches this
    /// alongside each phase's compiled description so exact strings and
    /// constraints survive the compiler's compression (the lost-in-
    /// translation seam from the 2026-06-12 dogfood). None on
    /// hand-authored or pre-#815 missions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub source_input: Option<String>,
    /// (#816) Work-item / ticket id this mission realizes (e.g.
    /// `SAMPLE-4101`), set via the config's `ticket` key. Referenced as
    /// `{ticket}` by the target repo's `.darkmux/conventions.json`
    /// templates for branch names, commit subjects, and PR titles. None
    /// on ticketless missions — templates referencing `{ticket}` then
    /// fall back to darkmux defaults with a soft warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub ticket: Option<String>,
    /// (#1503) The spec this run was launched from — a GROUPING key
    /// (which config + which resolved inputs), never identity. A mission's
    /// `id` is now minted uniquely per launch (see
    /// `mission_launch::mint_run_id`): two launches of the same config with
    /// the same inputs are two DIFFERENT runs (AI work is non-deterministic),
    /// so they get two different ids. `spec` is what still lets those runs be
    /// grouped for corpus analysis — a first-class queryable field, not a
    /// string-prefix on the id. `None` on missions minted before this field
    /// existed, or on a run with no meaningful input spec — they simply read
    /// as ungrouped; no migration needed (lenient-on-read, contract 7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub spec: Option<MissionSpec>,
    /// (#1810) The machine this mission was minted on, stamped once at
    /// creation from `darkmux_flow::resolve_machine_id()` — the SAME
    /// resolution every flow record uses (env `DARKMUX_MACHINE_ID` >
    /// `config.machine_id` > cached `hostname(1)`).
    ///
    /// Exists because `darkmux-serve`'s `/runs` previously had no durable
    /// source for a mission's machine at all: it derived `machine` by
    /// joining the mission to its flow SESSIONS, and that join is bounded
    /// by `RUNS_FLOW_SCAN_WINDOW_DAYS` — so a mission older than the
    /// window lost its machine even though the mission record itself, and
    /// the flow day-file holding the fact, were both still on disk and
    /// fully intact. A doc comment on that window claimed tracked records
    /// were "unaffected... read in full regardless of age" — true of the
    /// mission's EXISTENCE, false of this ATTRIBUTE. This field makes
    /// `machine` a durable mission fact like `created_ts` or `ticket`,
    /// independent of flow retention, closing that gap for good.
    ///
    /// `None` on missions minted before this field existed (and on any
    /// mission created where `resolve_machine_id()` itself returns `None`,
    /// e.g. a sandboxed CI run with no `hostname` binary) — `mission_to_
    /// run` falls back to the flow-derived value for those, same as
    /// before. `route`/`model` are deliberately NOT given the same
    /// treatment ON THIS TYPE: a mission can span many dispatches across
    /// many endpoints and models, so there is no single durable value to
    /// stamp for those the way there is for machine (a mission runs on
    /// exactly one host); they stay flow-derived and therefore still
    /// windowed. `role` is a different case, not a third instance of the
    /// same gap: it has no field on `Mission` either, but a Dispatch-kind
    /// mission (a crew-of-one) already has its OWN durable, per-mission
    /// role source — the structural `Task.role_id`, on disk on the Task —
    /// which `mission_to_run` prefers over the flow-derived value. Only a
    /// Mission-kind run, which genuinely can span many steps and
    /// therefore many distinct roles, has no single durable value and
    /// stays flow-derived (and therefore windowed) for role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub machine: Option<String>,
}

impl Mission {
    /// (#1562, #1717) The recorded `spec.origin` decides; a pre-origin `spec` is minted. With no `spec` (pre-#1503), an id
    /// holding a 10-digit unix segment is minted: tighter than a hex test, so `1616-compactor-fix` stays operator-named.
    pub fn is_minted_run(&self) -> bool {
        match &self.spec {
            Some(spec) => spec.origin != Some(MissionSpecOrigin::UserConfig),
            None => has_epoch_segment(&self.id),
        }
    }
}

fn has_epoch_segment(id: &str) -> bool {
    id.split('-').any(|seg| seg.len() == 10 && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// (#1503) A run's spec — which config, with which resolved inputs. Kept
/// deliberately generic (no mission-specific fields) so it's
/// consolidation-ready: a future dispatch or lab-run record could carry the
/// same shape as its own grouping key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct MissionSpec {
    /// The mission config id this run was launched from (e.g. `coder-phase`,
    /// `review`).
    pub config_id: String,
    /// (#1562) Which TIER the launched config came from — recorded at mint,
    /// because the mission board classifies on it and a board-time registry
    /// lookup would go stale the moment the operator deletes or renames the
    /// config. `UserConfig` = the operator's own config (a hand-written config
    /// product, or hand-authored under the user mission-configs dir): its
    /// launches are the operator's NAMED engagement work and stay on the
    /// default board. `Builtin` = a shipped config (`review`, `coder-phase`,
    /// the `dispatch` crew-of-one): its launches are run instances the board
    /// collapses. `None` = a mission minted before this field existed —
    /// every such spec-bearing mission was a launched run, so readers treat
    /// absent as `Builtin`-equivalent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub origin: Option<MissionSpecOrigin>,
    /// A compact fingerprint over the resolved inputs — the blake3 digest
    /// that, pre-#1503, WAS the mission id. Two runs of the same config with
    /// the same inputs fingerprint identically (they group); different
    /// inputs fingerprint differently.
    pub inputs_fingerprint: String,
}

/// (#1562) See [`MissionSpec::origin`]. Lowercase on the wire, lenient on
/// read (an unrecognized future value deserializes as if absent via the
/// field's `Option` + default — contract 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum MissionSpecOrigin {
    /// Launched from the operator's own config (user tier).
    UserConfig,
    /// Launched from a shipped built-in config.
    Builtin,
    /// (#3035) A value a newer darkmux wrote that this build does not know.
    /// Never written by this build; read, never treated as any known value.
    #[serde(other)]
    Unknown,
}

/// Status of a phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum PhaseStatus {
    #[default]
    Planned,
    Running,
    Complete,
    Abandoned,
    /// (#3035) A status a newer darkmux wrote that this build does not know.
    /// Never written here; read as neither complete nor runnable.
    #[serde(other)]
    Unknown,
}

/// A phase — a time-boxed work unit within a mission. **Strictly linear
/// (#1341, verified against real NASA mission-phase documentation: Launch
/// → Cruise → Encounter → Extended Operations, each explicitly bounded by
/// its neighbors, no branching)** — ordered PURELY by position in
/// `Mission::phase_ids`, with zero scheduling semantics of its own (no
/// `depends_on` field). All real dependency/concurrency/data-flow lives
/// one level down, at `Task::depends_on` — a Task in one Phase may depend
/// on a Task in an EARLIER Phase (this is how cross-phase data actually
/// flows, e.g. `adjudicate`'s `judge` Task depending on `investigate`'s
/// `dedup` Task); Phase itself carries no dependency semantics to check.
/// "The phase before this one" (needed by `coder_phase::select_phase`'s
/// "next runnable phase" scan) is simply `Mission::phase_ids[i - 1]` for
/// a phase at index `i`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Phase {
    pub id: String,
    pub mission_id: String,
    pub description: String,
    /// (#1398) Operator-facing short label — `description` is deliberately
    /// LONG (for `coder-phase` it doubles as the coder's dispatch brief;
    /// for `review` it's multi-sentence transcription prose), so a single
    /// overloaded field can't serve as both the model-facing brief AND a
    /// clean node/row label. Threaded from `PhaseConfig::display_name`
    /// through `mission_launch::new_planned_phase` at mint time. `None` on
    /// a hand-authored or pre-#1398 phase — every renderer falls back to
    /// `id` (never `description` — a truncated brief reads worse than a
    /// clean id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub display_name: Option<String>,
    #[serde(default)]
    pub status: PhaseStatus,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub created_ts: u64,
    /// When the phase first transitioned to `Running` (or last transitioned
    /// to `Running` after being `Abandoned` and restarted). None until
    /// the phase's first step starts. Wall-clock UI shows live elapsed when
    /// `status == Running` (now - started_ts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub started_ts: Option<u64>,
    /// When the phase transitioned to `Complete`. Complete is terminal —
    /// once set, lifecycle verbs can't move the phase elsewhere. Wall-clock
    /// duration = completed_ts - started_ts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub completed_ts: Option<u64>,
    /// When the phase transitioned to `Abandoned`. Cleared when the
    /// phase restarts — the state machine treats `Abandoned → Running` as a
    /// legal restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub abandoned_ts: Option<u64>,
    /// (#1230 Packet 2) IDs of the DAG-native `Task`s that make up this
    /// phase's actual execution graph. Additive-only field — everything
    /// else about `Phase`'s own lifecycle (`status`, `*_ts`) is unchanged;
    /// a Phase stays the real operator-gated unit it always was.
    /// `#[serde(default)]` so every pre-#1230 phase JSON on disk continues
    /// to parse with an empty `task_ids` (no Task/Step graph underneath it
    /// yet).
    #[serde(default)]
    pub task_ids: Vec<String>,
}

/// (#1230 Packet 2) Status of a DAG node (`Step`, and — via the
/// `DependencyNode` adapter in `scheduler.rs` — `Phase` too). Distinct
/// from `PhaseStatus`: a Phase is an operator-gated planning unit
/// (`start`/`complete`/`abandon` are explicit operator verbs); a `Step` is
/// scheduler-driven (`Planned` → `Running` → `Complete`/`Error` happens
/// automatically as `run_step_graph` walks the graph). `Error` has no
/// `PhaseStatus` analog — a Phase either completes or is abandoned by
/// the operator; a Step can fail its own execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum NodeStatus {
    #[default]
    Planned,
    Running,
    Complete,
    Abandoned,
    Error,
    /// (#3035) A status a newer darkmux wrote that this build does not know.
    /// Never written here; neither terminal nor runnable, so the scheduler
    /// neither runs the node nor counts it as a satisfied dependency.
    #[serde(other)]
    Unknown,
}

impl NodeStatus {
    /// (#2310) Every variant, so callers iterate rather than re-list; the tests check it against `variant_count`.
    pub const ALL: [NodeStatus; 6] = [
        NodeStatus::Planned,
        NodeStatus::Running,
        NodeStatus::Complete,
        NodeStatus::Abandoned,
        NodeStatus::Error,
        NodeStatus::Unknown,
    ];

    /// (#2374) Exists so [`Self::variant_count`] derives from an exhaustive `match`, never a literal.
    const fn next_variant(self) -> Option<NodeStatus> {
        match self {
            NodeStatus::Planned => Some(NodeStatus::Running),
            NodeStatus::Running => Some(NodeStatus::Complete),
            NodeStatus::Complete => Some(NodeStatus::Abandoned),
            NodeStatus::Abandoned => Some(NodeStatus::Error),
            NodeStatus::Error => Some(NodeStatus::Unknown),
            NodeStatus::Unknown => None,
        }
    }

    pub const fn variant_count() -> usize {
        let mut n = 1usize;
        let mut cur = NodeStatus::Planned;
        loop {
            match cur.next_variant() {
                Some(next) => {
                    n += 1;
                    cur = next;
                }
                None => return n,
            }
        }
    }

    /// (#2310) The stable wire string, byte-identical to serde's. Never `Debug`, which no schema governs.
    pub fn as_str(&self) -> &'static str {
        match self {
            NodeStatus::Planned => "planned",
            NodeStatus::Running => "running",
            NodeStatus::Complete => "complete",
            NodeStatus::Abandoned => "abandoned",
            NodeStatus::Error => "error",
            NodeStatus::Unknown => "unknown",
        }
    }

    /// (#2594) The one word every surface uses for how a step ended, so the crawl summary and the review's scope line agree.
    pub fn outcome_word(&self, output: Option<&str>) -> &'static str {
        match self {
            NodeStatus::Complete => "complete",
            NodeStatus::Abandoned => "interrupted",
            NodeStatus::Error if output.is_some_and(|o| o.contains(INTERRUPTED_MARKER)) => "interrupted",
            NodeStatus::Error => "error",
            NodeStatus::Planned | NodeStatus::Running | NodeStatus::Unknown => "not_run",
        }
    }
}

/// (#2594) Found in a step's free-form error text by substring, never parsed.
pub const INTERRUPTED_MARKER: &str = "\"result\":\"interrupted\"";

/// (#1230, #1341) The smallest executable unit: one dispatch, native function or shell command. No `depends_on`:
/// order is position in `Task.step_ids`, so a branching step is unrepresentable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    pub task_id: String,
    pub kind: String,
    /// (#1684) The operator sign-off gate from `StepConfig::gate`. `None` runs ungated; an unknown kind fails closed (`gate::resolve_gate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    #[serde(default)]
    pub status: NodeStatus,
    /// Kind-specific config, kept as JSON because a `{{param}}` placeholder stands in for any value until launch (#3035).
    #[serde(default)]
    pub config: serde_json::Value,
    /// (#2517) Stamped when this step's own dispatch began, not at wave admission. `None` while `Running` means admitted
    /// but not yet dispatching, never unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_ts: Option<u64>,
    /// (#2310) Output text, or an error summary on `Error`; downstream steps read it as input (`scheduler::gather_inputs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// (#3158) The operator's stop that ended this step (`darkmux_types::interrupt::stop_reason`), set only beside `Abandoned`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

impl Step {
    /// (#3158) The one place a failed step's status is decided, so scheduler and reconcile agree. A run's own wall-clock
    /// bound is not an operator's stop: a step it cuts off stays an error.
    pub fn end_unfinished(&mut self) {
        self.end_stopped_by(darkmux_types::interrupt::stop_reason());
    }

    /// [`Step::end_unfinished`] for a caller that knows a stop this process was not interrupted by.
    pub(crate) fn end_stopped_by(&mut self, stop: Option<&str>) {
        match stop {
            Some(stop) => {
                self.status = NodeStatus::Abandoned;
                self.stop_reason = Some(stop.to_string());
            }
            None => self.status = NodeStatus::Error,
        }
    }

    pub fn stopped_by_operator(&self) -> bool {
        self.status == NodeStatus::Abandoned && self.stop_reason.is_some()
    }

    pub fn ended_as_failure(&self) -> bool {
        self.status == NodeStatus::Error || self.stopped_by_operator()
    }
}

/// (#2310) Ready once every dependency is `Complete`: the behavior every config predating `run_on` had.
pub fn default_run_on() -> Vec<String> {
    vec!["complete".to_string()]
}

/// (#1230, #1341) The assignable unit: role, profile, workdir and image are fixed for the whole job, and `depends_on`
/// is the only dependency declared above the Step level.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub phase_id: String,
    pub description: String,
    /// (#1398) Operator-facing short label; `None` falls back to `id`, never `description`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub step_ids: Vec<String>,
    /// (#1341, #2310) Orders tasks and wires outputs: every step of a dependent Task receives this Task's last step's output
    /// keyed by its id, chained onto its own previous step's output (`scheduler::gather_inputs`).
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// (#1619) Orders and feeds input like `depends_on`, but is never drawn as a graph edge; see `TaskConfig::reads`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
    /// (#2310) Dependency statuses that satisfy readiness; `"error"` accepts any terminal one, `Abandoned` included.
    /// A failed task's non-accepting dependents are abandoned eagerly (`scheduler::cascade_abandon`).
    #[serde(default = "default_run_on")]
    pub run_on: Vec<String>,
    /// (#1341) The crew role dispatched for this Task; `None` on procedural tasks. Dispatch kinds read role, profile,
    /// workdir and image from the Task first, then `Step.config`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_id: Option<String>,
    /// `None` is the default registry (no `--profiles-file` override).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// (#3457) The branch darkmux created this Task's worktree on. Finalize and abort delete this name, never the worktree's
    /// HEAD, which a run can point anywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// (#3457) The main repo the worktree came from; teardown goes through it, never the cwd's repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_word_names_each_ending_once() {
        let marked = format!("unit failed: {{{INTERRUPTED_MARKER},\"unit\":\"u\"}}");
        assert_eq!(NodeStatus::Abandoned.outcome_word(None), "interrupted");
        assert_eq!(NodeStatus::Error.outcome_word(Some(&marked)), "interrupted", "an interrupt-coincident failure");
        assert_eq!(NodeStatus::Error.outcome_word(Some("boom")), "error");
        assert_eq!(NodeStatus::Error.outcome_word(None), "error");
        assert_eq!(NodeStatus::Complete.outcome_word(None), "complete");
        for s in [NodeStatus::Planned, NodeStatus::Running, NodeStatus::Unknown] {
            assert_eq!(s.outcome_word(None), "not_run", "{s:?}");
        }
    }

    fn skill_with(id: &str, caps: &[(Capability, f32)]) -> Skill {
        Skill {
            schema_version: None,
            id: id.into(),
            description: format!("test skill {id}"),
            keywords: vec![],
            capabilities: caps.iter().copied().collect(),
        }
    }

    fn make_role(id: &str, skill_ids: &[&str]) -> Role {
        Role {
            schema_version: None,
            output_schema: None,
            id: id.into(),
            description: format!("test role {id}"),
            skills: skill_ids.iter().map(|s| s.to_string()).collect(),
            tool_palette: ToolPalette::default(),
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: None,
            feedback_templates: None,
        }
    }

    #[test]
    fn capability_snake_case_round_trip() {
        let cases = [
            (Capability::Code, "\"code\""),
            (Capability::Reasoning, "\"reasoning\""),
            (Capability::InstructionFollowing, "\"instruction_following\""),
            (Capability::AgenticToolUse, "\"agentic_tool_use\""),
        ];
        for (variant, expected_json) in cases {
            let s = serde_json::to_string(&variant).unwrap();
            assert_eq!(s, expected_json, "serialize {:?}", variant);
            let back: Capability = serde_json::from_str(&s).unwrap();
            assert_eq!(back, variant, "round-trip {:?}", variant);
        }
    }

    #[test]
    fn capability_unknown_variant_fails_to_deserialize() {
        let bad_json = "\"coding\""; // not a Capability (it's a Skill id)
        let result: Result<Capability, _> = serde_json::from_str(bad_json);
        assert!(
            result.is_err(),
            "unknown capability name `coding` must fail to deserialize, got {:?}",
            result
        );

        let typo = "\"reason\""; // typo of `reasoning`
        let result: Result<Capability, _> = serde_json::from_str(typo);
        assert!(
            result.is_err(),
            "typo capability name `reason` must fail to deserialize"
        );
    }

    #[test]
    fn skill_capabilities_field_round_trips() {
        let json = r#"{
            "id": "coding",
            "description": "test",
            "keywords": [],
            "capabilities": { "code": 0.9, "reasoning": 0.5 }
        }"#;
        let s: Skill = serde_json::from_str(json).unwrap();
        assert_eq!(s.id, "coding");
        assert_eq!(s.capabilities.len(), 2);
        assert_eq!(s.capabilities.get(&Capability::Code).copied(), Some(0.9));
        assert_eq!(s.capabilities.get(&Capability::Reasoning).copied(), Some(0.5));
        assert!(!s.capabilities.contains_key(&Capability::InstructionFollowing));
        assert!(!s.capabilities.contains_key(&Capability::AgenticToolUse));
    }

    #[test]
    fn skill_without_capabilities_field_parses_with_empty_profile() {
        let legacy_json = r#"{
            "id": "old-skill",
            "description": "from refactor-0 era",
            "keywords": []
        }"#;
        let s: Skill = serde_json::from_str(legacy_json).unwrap();
        assert!(s.capabilities.is_empty());
    }

    #[test]
    fn role_capabilities_union_via_max_composition() {
        let coding = skill_with(
            "coding",
            &[
                (Capability::Code, 0.9),
                (Capability::Reasoning, 0.5),
                (Capability::AgenticToolUse, 0.7),
            ],
        );
        let reviewing = skill_with(
            "code-reviewing",
            &[
                (Capability::Code, 0.7),
                (Capability::Reasoning, 0.85),
                (Capability::InstructionFollowing, 0.7),
            ],
        );
        let skills = [coding.clone(), reviewing.clone()];
        let lookup = |id: &str| skills.iter().find(|s| s.id == id);

        let role = make_role("multi-skill", &["coding", "code-reviewing"]);
        let profile = role.capabilities(lookup);

        assert_eq!(profile.get(&Capability::Code).copied(), Some(0.9));
        assert_eq!(profile.get(&Capability::Reasoning).copied(), Some(0.85));
        assert_eq!(profile.get(&Capability::InstructionFollowing).copied(), Some(0.7));
        assert_eq!(profile.get(&Capability::AgenticToolUse).copied(), Some(0.7));
    }

    #[test]
    fn role_capabilities_absent_dimensions_stay_absent() {
        let analyzing = skill_with(
            "analyzing",
            &[(Capability::Reasoning, 0.9), (Capability::InstructionFollowing, 0.6)],
        );
        let skills = [analyzing.clone()];
        let lookup = |id: &str| skills.iter().find(|s| s.id == id);

        let role = make_role("analyst", &["analyzing"]);
        let profile = role.capabilities(lookup);

        assert_eq!(profile.len(), 2);
        assert!(profile.contains_key(&Capability::Reasoning));
        assert!(profile.contains_key(&Capability::InstructionFollowing));
        assert!(!profile.contains_key(&Capability::Code));
        assert!(!profile.contains_key(&Capability::AgenticToolUse));
    }

    #[test]
    fn role_capabilities_empty_skills_yields_empty_profile() {
        let role = make_role("bare", &[]);
        let profile = role.capabilities(|_: &str| None);
        assert!(profile.is_empty());
    }

    #[test]
    fn role_capabilities_skips_unknown_skill_ids() {
        let coding = skill_with("coding", &[(Capability::Code, 0.9)]);
        let skills = [coding.clone()];
        let lookup = |id: &str| skills.iter().find(|s| s.id == id);

        let role = make_role("partial", &["coding", "ghost-skill"]);
        let profile = role.capabilities(lookup);

        assert_eq!(profile.len(), 1);
        assert_eq!(profile.get(&Capability::Code).copied(), Some(0.9));
    }

    #[test]
    fn role_capabilities_is_idempotent_under_duplicate_skill_ids() {
        let coding = skill_with(
            "coding",
            &[(Capability::Code, 0.9), (Capability::Reasoning, 0.5)],
        );
        let skills = [coding.clone()];
        let lookup = |id: &str| skills.iter().find(|s| s.id == id);

        let single = make_role("single", &["coding"]).capabilities(lookup);
        let duplicate = make_role("duplicate", &["coding", "coding"]).capabilities(lookup);

        assert_eq!(single, duplicate, "same-skill-twice must equal single declaration");
        assert_eq!(duplicate.get(&Capability::Code).copied(), Some(0.9));
    }

    #[test]
    fn role_capabilities_skips_nan_infinity_and_negative_weights() {
        let bad_skill = Skill {
            schema_version: None,
            id: "bad".into(),
            description: "test".into(),
            keywords: vec![],
            capabilities: [
                (Capability::Code, f32::NAN),
                (Capability::Reasoning, f32::INFINITY),
                (Capability::InstructionFollowing, -0.5),
                (Capability::AgenticToolUse, 0.7), // the only valid one
            ]
            .into_iter()
            .collect(),
        };
        let skills = [bad_skill.clone()];
        let lookup = |id: &str| skills.iter().find(|s| s.id == id);

        let role = make_role("defensive", &["bad"]);
        let profile = role.capabilities(lookup);

        assert_eq!(profile.len(), 1);
        assert_eq!(profile.get(&Capability::AgenticToolUse).copied(), Some(0.7));
        assert!(!profile.contains_key(&Capability::Code), "NaN must be skipped");
        assert!(!profile.contains_key(&Capability::Reasoning), "Infinity must be skipped");
        assert!(!profile.contains_key(&Capability::InstructionFollowing), "negative must be skipped");
    }

    #[test]
    fn capability_profile_iteration_is_deterministic() {
        let mut profile = CapabilityProfile::new();
        // Insert in non-enum-declaration order
        profile.insert(Capability::AgenticToolUse, 0.7);
        profile.insert(Capability::Code, 0.9);
        profile.insert(Capability::Reasoning, 0.8);
        profile.insert(Capability::InstructionFollowing, 0.5);

        let keys: Vec<Capability> = profile.keys().copied().collect();
        assert_eq!(
            keys,
            vec![
                Capability::Code,
                Capability::Reasoning,
                Capability::InstructionFollowing,
                Capability::AgenticToolUse,
            ],
        );
    }

    #[test]
    fn mission_with_no_spec_field_deserializes_as_ungrouped() {
        let legacy_json = r#"{
            "id": "coder-phase-a1b2c3d4e5",
            "description": "pre-#1503 input-hash-identity mission",
            "status": "finalized",
            "phase_ids": ["coder-phase-a1b2c3d4e5-build"],
            "created_ts": 1700000000,
            "finalized_ts": 1700000900
        }"#;
        let m: Mission = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(m.id, "coder-phase-a1b2c3d4e5");
        assert!(m.spec.is_none(), "an absent `spec` field must read as ungrouped, never fail to load");
    }

    #[test]
    fn mission_spec_groups_on_config_and_fingerprint_equality() {
        let a = MissionSpec { config_id: "coder-phase".to_string(), inputs_fingerprint: "abc123".to_string(), origin: None };
        let b = MissionSpec { config_id: "coder-phase".to_string(), inputs_fingerprint: "abc123".to_string(), origin: None };
        let different_inputs = MissionSpec { config_id: "coder-phase".to_string(), inputs_fingerprint: "def456".to_string(), origin: None };
        let different_config = MissionSpec { config_id: "review".to_string(), inputs_fingerprint: "abc123".to_string(), origin: None };
        assert_eq!(a, b, "same config + same fingerprint must be equal (they group)");
        assert_ne!(a, different_inputs, "different fingerprint must not be equal (distinct groups)");
        assert_ne!(a, different_config, "different config must not be equal (distinct groups)");

        let s = serde_json::to_string(&a).unwrap();
        let round_tripped: MissionSpec = serde_json::from_str(&s).unwrap();
        assert_eq!(a, round_tripped);
    }

    #[test]
    fn mission_status_finalized_serializes_to_new_wire_shape() {
        let m = Mission {
            id: "m-new".to_string(),
            description: "post-rename mission".to_string(),
            status: MissionStatus::Finalized,
            phase_ids: Vec::new(),
            created_ts: 1700000000,
            started_ts: None,
            finalized_ts: Some(1700000900),
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        };
        let s = serde_json::to_string(&m).unwrap();
        assert!(s.contains(r#""status":"finalized""#), "got {s}");
        assert!(s.contains(r#""finalized_ts":1700000900"#), "got {s}");
        assert!(!s.contains("closed"), "old wire names must not appear on write, got {s}");
    }


    fn mission_fixture(id: &str, status: MissionStatus) -> Mission {
        Mission {
            id: id.into(),
            description: id.into(),
            status,
            phase_ids: vec![],
            created_ts: 0,
            started_ts: None,
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        }
    }

    fn minted_spec() -> MissionSpec {
        MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "x".to_string(), origin: None }
    }

    #[test]
    fn is_minted_run_trusts_the_recorded_spec_over_id_shape() {
        let mut m = mission_fixture("doom-loop-m4", MissionStatus::Active);
        assert!(!m.is_minted_run(), "operator-named id with spec:None must not read as minted");

        m.spec = Some(minted_spec());
        assert!(m.is_minted_run(), "a builtin-origin (or legacy origin-less) spec must classify as minted");
        m.spec.as_mut().unwrap().origin = Some(MissionSpecOrigin::UserConfig);
        assert!(
            !m.is_minted_run(),
            "a USER-tier config launch is the operator's named work and must stay on the board"
        );
    }

    #[test]
    fn is_minted_run_keeps_four_digit_numbered_operator_names_visible() {
        for id in ["1616-compactor-fix", "2026-roadmap", "beef-cache-decade"] {
            let m = mission_fixture(id, MissionStatus::Active);
            assert!(m.spec.is_none());
            assert!(!m.is_minted_run(), "`{id}` is an operator-named id and must stay on the default board");
        }
        let m = mission_fixture("review-1785400940-136e76", MissionStatus::Active);
        assert!(m.is_minted_run(), "an epoch-stamped id must still read as minted");
    }

    #[test]
    fn is_minted_run_falls_back_to_id_shape_for_pre_1503_records() {
        let review = mission_fixture("review-1785400940-136e76", MissionStatus::Active);
        assert!(review.spec.is_none(), "precondition: no recorded spec");
        assert!(review.is_minted_run(), "pre-#1503 review-shaped id must still classify as minted");

        let dispatch = mission_fixture("dispatch-code-reviewer-1785589698-5d6a-0", MissionStatus::Finalized);
        assert!(dispatch.spec.is_none(), "precondition: no recorded spec");
        assert!(dispatch.is_minted_run(), "pre-#1503 dispatch-shaped id must still classify as minted");
    }

    #[test]
    fn is_minted_run_is_false_for_hand_authored_ids_with_no_spec() {
        for id in ["doom-loop-m4", "104-daemon-observability"] {
            let m = mission_fixture(id, MissionStatus::Active);
            assert!(m.spec.is_none());
            assert!(!m.is_minted_run(), "`{id}` must read as operator-named");
        }
    }

    #[test]
    fn every_node_status_has_the_same_stable_string_serde_writes() {
        for status in NodeStatus::ALL {
            let serde_value = serde_json::to_value(status).unwrap();
            assert_eq!(
                serde_json::Value::String(status.as_str().to_string()),
                serde_value,
                "`{status:?}`'s wire string must be exactly what serde writes for it — a \
                 `producer_status` that disagrees with a persisted `Step.status` is two \
                 vocabularies for one value",
            );
        }
    }

    /// (#2374) The expected count comes from `variant_count`, so a variant dropped from `ALL` fails here.
    #[test]
    fn node_status_all_holds_every_variant() {
        assert_eq!(
            NodeStatus::ALL.len(),
            NodeStatus::variant_count(),
            "`NodeStatus::ALL` must hold every variant the enum declares — the expected count \
             is derived from `next_variant`'s exhaustive chain, so this firing means an entry \
             was dropped from `ALL` (a caller that ITERATES it would silently skip that status)",
        );
        // Every entry is reachable through the chain too, so `ALL` cannot pair a duplicate with an omission.
        let mut chained = std::collections::BTreeSet::new();
        let mut cur = Some(NodeStatus::Planned);
        while let Some(status) = cur {
            chained.insert(status.as_str());
            cur = status.next_variant();
        }
        let listed: std::collections::BTreeSet<&str> =
            NodeStatus::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(listed, chained, "`ALL` and the variant chain must name the same statuses");
        assert_eq!(listed.len(), NodeStatus::ALL.len(), "two variants share one wire string");
    }

    #[test]
    fn a_status_from_a_newer_darkmux_reads_as_unknown_not_an_error() {
        let m: MissionStatus = serde_json::from_str("\"suspended\"").unwrap();
        assert_eq!(m, MissionStatus::Unknown);
        let p: PhaseStatus = serde_json::from_str("\"blocked\"").unwrap();
        assert_eq!(p, PhaseStatus::Unknown);
        let n: NodeStatus = serde_json::from_str("\"skipped\"").unwrap();
        assert_eq!(n, NodeStatus::Unknown);
        assert_eq!(serde_json::from_str::<MissionStatus>("\"paused\"").unwrap(), MissionStatus::Unknown);
        assert_eq!(serde_json::from_str::<MissionStatus>("\"aborted\"").unwrap(), MissionStatus::Aborted);
        assert_eq!(serde_json::from_str::<NodeStatus>("\"error\"").unwrap(), NodeStatus::Error);
        let doc = r#"{"id":"m","description":"d","status":"suspended","created_ts":1}"#;
        assert_eq!(serde_json::from_str::<Mission>(doc).unwrap().status, MissionStatus::Unknown);
    }

    #[test]
    fn an_enum_value_from_a_newer_darkmux_reads_as_unknown() {
        fn read<T: serde::de::DeserializeOwned>() -> T {
            serde_json::from_str("\"from_the_future\"").unwrap()
        }
        assert_eq!(read::<MissionSpecOrigin>(), MissionSpecOrigin::Unknown);
    }
}
