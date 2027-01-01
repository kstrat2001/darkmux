//! Payloads of a role execution's own records: `dispatch.*` (its bookends and the
//! events inside it) and `dispatch.route`.

use super::{Attribution, RecordContext};
use serde::{Deserialize, Serialize};

/// How a dispatch ended, as its terminal record classes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum ResultClass {
    /// It ran to a clean end.
    Ok,
    /// It failed, or was cut before completion.
    Error,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

impl ResultClass {
    /// The one exit-code rule, read by the terminal and by a `darkmux dispatch` run's envelope: #3158.
    pub fn of_exit(exit_code: i32) -> Self {
        if exit_code == 0 {
            ResultClass::Ok
        } else {
            ResultClass::Error
        }
    }
}

/// What ended an execution that was killed, where darkmux knows it: an exit code cannot say, since a time limit, a
/// memory limit and an outside `kill -9` all read 137. Why: #3772.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum KilledBy {
    /// darkmux's watchdog: nothing happened for the inactivity budget.
    InactivityTimeout,
    /// darkmux's memory watch: the sandbox went over `sandbox.memory` with the model's commands counted in. Docker's
    /// own limit says nothing, so a container it ended has no cause here.
    MemoryLimit,
    /// The same watch, when darkmux's own runtime was over the limit alone. Why: #3999.
    RuntimeMemoryLimit,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// How a tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum ToolOutcome {
    /// Ran and reported success.
    Ok,
    /// Ran and reported a non-zero result (a red test is work).
    Reported,
    /// Did not run, or could not complete.
    Failed,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// What the model is doing mid-stream, when it is more than writing text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum StreamPhase {
    /// A tool call has been named and its arguments are being written.
    WritingToolCall,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// What a reasoning checkpoint decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum CheckpointVerdict {
    /// Let the turn keep going.
    Continue,
    /// Close the thought and ask for the answer.
    Conclude,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// The verdict of a `dispatch.route`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum RouteDecision {
    /// The operator named the machine.
    Pinned,
    /// No machine was named; it runs here.
    Local,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// Where a resolved runtime knob's value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum KnobSource {
    /// The environment variable.
    Env,
    /// `config.json`.
    Config,
    /// The built-in default.
    #[serde(rename = "built-in")]
    BuiltIn,
    /// The launcher's own per-run ceiling.
    Launcher,
    /// A command-line flag.
    Cli,
    /// Forced by an agentic-remote dispatch, which takes no rest.
    #[serde(rename = "forced-agentic-remote")]
    ForcedAgenticRemote,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[schemars(skip)]
    #[serde(other)]
    Unknown,
}

/// Which record store a brief ref's key addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum BriefRefKind {
    /// A finding: something an earlier dispatch observed.
    Finding,
    /// A mod: a change someone proposed.
    Mod,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// (#3461, flow 2.7.0) How a `--workdir` checkout's own `.git` directory
/// was mounted into the dispatch container. Recorded only when the workdir's
/// `.git` is a real directory on a read-write workspace mount: read-only by
/// default, read-write only when the dispatch opted in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum WorkdirGitMount {
    /// The default: the run can change the work tree but not the repository.
    ReadOnly,
    /// `--workdir-git-writable` (or a step's `workdir_git_writable`): the run
    /// can write the repository's config and hooks, which git run on the host
    /// afterwards honors.
    ReadWrite,
}

/// What a checkout's `.git` pointer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum GitdirKind {
    /// A linked worktree.
    Worktree,
    /// A submodule.
    Submodule,
    /// A separate git dir.
    Separate,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// One record a dispatch's brief carries: a kind plus the key its store answers to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct BriefRef {
    /// Which store the key addresses.
    pub kind: BriefRefKind,
    /// The key.
    pub key: String,
}

/// A resolved knob's value: a boolean, a number or a string, by knob.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum KnobValue {
    Bool(bool),
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    Number(serde_json::Number),
    Text(String),
    /// A value no darkmux wrote (an array, an object), kept verbatim from an archive written by
    /// another version. It reads as UNKNOWN: it is never `null`, which means uncapped. Never
    /// written by this build.
    #[cfg_attr(feature = "ts-export", ts(skip))]
    #[schemars(skip)]
    Unrecognized(serde_json::Value),
}

impl KnobValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            KnobValue::Text(s) => Some(s),
            _ => None,
        }
    }
}

impl From<bool> for KnobValue {
    fn from(v: bool) -> Self {
        KnobValue::Bool(v)
    }
}

impl From<u64> for KnobValue {
    fn from(v: u64) -> Self {
        KnobValue::Number(v.into())
    }
}

impl From<u8> for KnobValue {
    fn from(v: u8) -> Self {
        KnobValue::Number(v.into())
    }
}

impl From<u32> for KnobValue {
    fn from(v: u32) -> Self {
        KnobValue::Number(v.into())
    }
}

impl From<usize> for KnobValue {
    fn from(v: usize) -> Self {
        KnobValue::Number(v.into())
    }
}

impl From<&str> for KnobValue {
    fn from(v: &str) -> Self {
        KnobValue::Text(v.to_string())
    }
}

impl From<String> for KnobValue {
    fn from(v: String) -> Self {
        KnobValue::Text(v)
    }
}

/// One resolved runtime knob, with where its value came from: the operator never has to wonder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Knob {
    /// The resolved value; `null` for an uncapped knob. A value no darkmux wrote reads as
    /// [`KnobValue::Unrecognized`], never as `null`.
    #[serde(default)]
    pub value: Option<KnobValue>,
    /// The tier that resolved it.
    pub source: KnobSource,
    /// What the operator's own knob resolved to, when a forced override replaced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub configured_value: Option<Box<Knob>>,
}

/// The runtime knobs a dispatch ran under, each with its provenance. The same block rides the
/// mission envelope, from one producer, so a reader watching the flow stream and one reading the
/// finished envelope cannot disagree about what governed the run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct RuntimeBounds {
    pub max_tokens_per_call: Knob,
    pub inactivity_timeout_seconds: Knob,
    pub max_turns: Knob,
    pub max_tokens: Knob,
    // The knobs below were added over time, so an older archive's block lacks them.
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub reasoning_checkpoint_interval_tokens: Option<Knob>,
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub turn_delay_ms: Option<Knob>,
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub feedback_injection: Option<Knob>,
    /// The detection regime the run executed under.
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub detection_degeneracy_policy: Option<Knob>,
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub thermal_pacing_enabled: Option<Knob>,
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub battery_pause_enabled: Option<Knob>,
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub battery_pause_floor_pct: Option<Knob>,
    /// (#3395, flow 2.12.0) A null value is the runtime's own default.
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub generation_checkpoint_interval_tokens: Option<Knob>,
    /// (#3395, flow 2.12.0) A null value is the runtime's own default.
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub max_stall_recoveries: Option<Knob>,
    /// (#3395, flow 2.12.0) As `sandbox.memory` writes it; a null value is a sandbox that holds no memory limit.
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub sandbox_memory: Option<Knob>,
}

/// (#3363, flow 2.6.0) Which of darkmux's own additions reached a dispatch's
/// system prompt, beyond the role's prompt and the compiled-in preamble. Every
/// one is `false` on a lab dispatch, which uses none of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct PromptAdditions {
    /// The operator's identity file (`identity.md`) was appended.
    pub identity: bool,
    /// A workspace note (git is not available in a checkout) was appended.
    pub workspace_notes: bool,
    /// The role came from the home folder (`<root>/roles/`): its manifest, its
    /// `.md`, or a `prompt_path` its manifest declares.
    pub role_override: bool,
    /// The preamble was the home folder's `AUTONOMOUS_DISPATCH_PREAMBLE.md`.
    pub preamble_override: bool,
}

/// (#3363) Where a lab dispatch's role came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum RoleInputSource {
    /// The eval's own `<eval_dir>/roles/<id>.json` and `.md`: an eval whose
    /// `.fixture.json` declares schema 1.2 or newer owns its roles there.
    /// Read once from the fixture checkout the workload binds, before the
    /// run started.
    Eval,
    /// darkmux's compiled-in role: for a workload bound to no fixture, and
    /// for a legacy eval (fixture schema below 1.2, or none) that carries no
    /// `roles/<id>.*` at its root.
    Builtin,
    /// A legacy eval's `roles/<id>.json` and `.md` at the fixture root
    /// (fixture schema below 1.2, or none). That folder is cloned into the model's
    /// sandbox, so the model can see it.
    LegacyRoot,
    /// (#4056, flow 2.11.0) A project's own `.darkmux/roles/<id>.json` and
    /// `.md`, read from one commit of its repository (`project`, `commit`).
    Project,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// (#3363, flow 2.6.0) The role a lab dispatch ran, with the SHA-256 of the
/// bytes it loaded: hashed as read, never read again to hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchRoleInputs {
    /// The role's id.
    pub id: String,
    /// Where the role came from.
    pub source: RoleInputSource,
    /// The role manifest (`<id>.json`).
    pub json_sha256: String,
    /// The role's system prompt (`<id>.md`).
    pub md_sha256: String,
    /// darkmux's compiled-in preamble, `null` when the role is not a
    /// specialist and so gets none. It hashes the preamble file exactly as
    /// the release ships it (`templates/builtin/AUTONOMOUS_DISPATCH_PREAMBLE.md`
    /// at the release's commit, trailing newline included), while the prompt
    /// carries it with trailing whitespace trimmed: verify it against that
    /// file, not against the prompt's text.
    pub preamble_sha256: Option<String>,
    /// (#4056, flow 2.11.0) The project a `project` role belongs to: the
    /// workspace it ran for. Absent for every other source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// (#4056, flow 2.11.0) The commit a `project` role was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// A role execution began: the payload of `dispatch.start`. One type for every producer of the
/// record: the container path (image, tools, bounds), the hosted and local single-shot paths
/// (endpoint, prompt), and a step kind's per-call bookend (kind, item index). A field a producer
/// has no reading for is absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchStartPayload {
    /// The resolved runtime image: the environment the coder ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub image: Option<String>,
    /// The tool names the dispatch requested of the runtime, from the role's palette; absent when
    /// the role declares none and the runtime's full catalog applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub tools_requested: Option<Vec<String>>,
    /// The darkmux records `dispatch --finding` / `--mod` appended to the brief. Empty on every
    /// other dispatch: an absent key would be indistinguishable from a record written before the
    /// field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub brief_refs: Option<Vec<BriefRef>>,
    /// The full length of the prompt; `prompt` is capped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub prompt_chars: Option<u64>,
    /// The prompt text, capped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub prompt: Option<String>,
    /// The system prompt's length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub system_chars: Option<u64>,
    /// The workspace the dispatch ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub workspace: Option<String>,
    /// The resolved inter-turn rest the container was given; zero for an agentic-remote dispatch,
    /// which takes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub turn_delay_ms: Option<u64>,
    /// The resolved runtime knobs with provenance. A malformed block costs the bounds, never the
    /// record around it.
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub bounds: Option<RuntimeBounds>,
    /// The flow schema this run's own records were written against, so a consumer can tell a run
    /// recorded before a forwarder fix from one with no findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub flow_schema: Option<String>,
    /// The hosted endpoint the dispatch called. Its absence means local LMStudio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub endpoint: Option<String>,
    /// The prior dispatch's output directory this one resumed; absent when it started fresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub resumed_from: Option<String>,
    /// The step kind that ran the execution, on a step's per-call bookend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub kind: Option<String>,
    /// On a `dispatch.map` item's bookend: the item's position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub item_index: Option<u64>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied (the crawl launcher's workspace, source, sha,
    /// rule, unit), a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
    /// (#3125, flow schema 2.2.0) The writer beats this session's presence
    /// key (`darkmux:session-presence:<sid>`) for as long as the execution
    /// runs, and its first beat landed. A reader may then read the beat gone,
    /// on a machine still reporting, as the execution having ended. Absent
    /// (every record before 2.2.0, and a writer whose beat is not published)
    /// promises nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<bool>", optional))]
    pub beats: bool,
    /// (#3363, flow 2.6.0) SHA-256 of the assembled system prompt, taken
    /// where its length is. Absent on a record from before 2.6.0, and on a
    /// step kind's per-call bookend, whose system text is the step's own
    /// `config.system` from its mission config, not an assembled prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub system_sha256: Option<String>,
    /// (#3363, flow 2.6.0) Which of darkmux's prompt additions applied.
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub prompt_additions: Option<PromptAdditions>,
    /// (#3363, flow 2.6.0) A lab dispatch's role and the hashes of what it
    /// loaded. Absent on every other dispatch.
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub role: Option<DispatchRoleInputs>,
    /// (#3461, flow 2.7.0) How the `--workdir` checkout's own `.git`
    /// directory was mounted. Absent when the workdir has none (no
    /// `--workdir`, a plain folder, a worktree's pointer file) or the whole
    /// workspace is read-only, and on every record before 2.7.0 (when such a
    /// `.git` was always read-write).
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub workdir_git: Option<WorkdirGitMount>,
}

impl Attribution for DispatchStartPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// The live channel's own cost for one execution. The live samples themselves are never records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct LiveSummary {
    pub enabled: bool,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub cadence_ms: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub samples_sent: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub dropped_no_receiver: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub dropped_full: u64,
    pub sampler_ms: f64,
    pub forward_ms: f64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub bytes: u64,
}

/// How comfortable the host was over one execution: the compact host-pressure summary the
/// envelope's `host` block carries too. A field the sampler could not read is `null`, never zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct HostWindow {
    pub thermal_worst_state: Option<String>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub above_nominal_ms: Option<u64>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub min_cpu_speed_limit_pct: Option<u64>,
    /// How many times the machine reached `serious`; `null` when the sampler thread panicked and
    /// the ladder was never recovered.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub thermal_serious_episodes: Option<u64>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub thermal_duty_delay_ms: Option<u64>,
    /// The scenario file that produced the thermal and battery numbers, `null` on a real run. An
    /// artifact is read by eye long after the run, and an explicit null says "these were real".
    pub simulated_host_source: Option<String>,
    pub power_mw_total: Option<super::machine::MetricWindow>,
    pub energy_mwh: Option<f64>,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub samples: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub span_ms: u64,
}

/// A role execution ended: the payload of `dispatch.complete` and `dispatch.error`. One type for
/// every producer of the two: the container path (full run accounting), the hosted and local
/// single-shot paths, a step kind's per-call bookend, and the guard that writes an error when a
/// dispatch ends before completing. A field a producer has no reading for is absent, except the
/// turn count: every producer states it (`new` takes it, and there is deliberately no `Default`),
/// so no path leaves a run's turns for a reader to guess at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchEndPayload {
    /// The runtime's own measure of the execution. "Wall stays wall": it includes any rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub wall_ms: Option<u64>,
    /// The sum of every inter-turn rest: routine cool-downs, thermal and battery pauses and
    /// operator holds all land here, so this is not a thermal-only figure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub rest_ms: Option<u64>,
    /// How many rests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub rests: Option<u64>,
    /// Of `rest_ms`, the part that was a paced rest (a manual pause or a governor), so a reader
    /// need not subtract the routine cool-down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub paced_rest_ms: Option<u64>,
    /// The post-clamp cadence the runtime applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub turn_delay_effective_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub stdout_chars: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub stderr_chars: Option<u64>,
    /// On the error path, a bounded stderr tail, so a failed dispatch is diagnosable from the flow
    /// stream alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub stderr_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub exit_code: Option<i64>,
    /// (#3772, flow 2.11.0) On a `dispatch.error` only. Absent means darkmux did not end it or does not know what
    /// did, never that it was not killed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub killed_by: Option<KilledBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub result_class: Option<ResultClass>,
    /// Why a dispatch that ended without a result did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub error: Option<String>,
    /// On a `dispatch.error` only: the operator's stop that ended the execution, named (`SIGINT`,
    /// `SIGTERM`, `SIGHUP`, `darkmux mission abort`, `darkmux mission abort --phase`, or
    /// `interrupted` when a host raised its own interrupt). Present
    /// means the operator stopped it, the way a `budget.stop` that names a reason does: the
    /// lifecycle rule (`ui/src/lib/lifecycle.ts`, `crates/darkmux-serve/src/run_lifecycle.rs`)
    /// reads it as abandoned, aborted, never as an error. Absent (every terminal written before
    /// flow schema 2.2.0) means darkmux did not record a stop, never that there was none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub stop_reason: Option<String>,
    /// (#3448) On a `dispatch.error` only: a stable code an app branches on,
    /// beside `error` for a person: `busy` (the endpoint or the memory is
    /// held by a running dispatch, or a start in flight; retry later),
    /// `wont_fit` (the model is larger than the machine), `model_start_failed`,
    /// `model_stop_failed` (darkmux's own server would not stop when it was
    /// replaced or evicted), `port_in_use`, `engine_unavailable`,
    /// `engine_in_use` (#3453: the engine's own server, one darkmux did not
    /// start, is running, as rec's can be), and (#3510) `memory_in_use`
    /// (held by programs darkmux did not start; retry later). Absent when
    /// the failure has no code, and on a queued wait its run's stop ended
    /// (#3504).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub code: Option<String>,
    /// The model turns the execution took: a direct single-shot call or a map item is 1, a
    /// container loop its fold's count, an execution that ended before any call 0. Every
    /// producer states it: `new` takes it and there is no `Default`, so a struct built without
    /// it must spell out every field. `Option` only so an archived terminal written before that
    /// reads back as absent, not as a fabricated 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub total_turns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub total_tools: Option<u64>,
    /// Dispatched calls that came back `ok: false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub tool_calls_failed: Option<u64>,
    /// Structured calls that never ran because the name is no tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub tool_calls_invalid_name: Option<u64>,
    /// Structured calls that never ran because the role was not granted the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub tool_calls_ungranted: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub total_compactions: Option<u64>,
    /// The live channel's own cost for this execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub live: Option<LiveSummary>,
    /// This execution's own tokens, never a prior resume's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub completion_tokens: Option<u64>,
    /// Each call's own total, summed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub total_tokens: Option<u64>,
    /// Absent when no call reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub reasoning_tokens: Option<u64>,
    /// Absent when no call reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub cached_tokens: Option<u64>,
    /// The hosted endpoint the dispatch called; its absence means local LMStudio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub endpoint: Option<String>,
    /// The host-pressure summary over the execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub host_window: Option<HostWindow>,
    /// (#3236, flow 2.10.0) What the execution's workspace changed, as counts. Absent where no
    /// workspace was read (a one-call dispatch, a step's per-call bookend, a terminal written
    /// before the sandbox started, a record from before 2.10.0): absent never means "no changes".
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub workspace_changes: Option<WorkspaceChanges>,
    /// The prior dispatch's output directory this one resumed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub resumed_from: Option<String>,
    /// The step kind that ran the execution, on a step's per-call bookend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub kind: Option<String>,
    /// On a `dispatch.map` item's bookend: the item's position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub item_index: Option<u64>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchEndPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// (#3236, flow 2.10.0) What a dispatch's workspace changed, measured on the host from the
/// tree as it was before the run started and as it was when the dispatch ended (a process that
/// outlives the dispatch can still write afterward). Counts and totals only: the paths are in the
/// dispatch's envelope, never on the flow stream, so this type has no field that could carry one.
///
/// `files_changed` is `0` only when the workspace was read and nothing changed; it is `null` when
/// it could not be read, and `not_measured` says why. A line total is `null` unless every changed
/// file's lines were measured (a binary file, or a modified file on the snapshot path, has none).
/// `excluded` names what the measure did not look at: the directory names the snapshot skipped,
/// or a marker ([`WorkspaceChanges::GIT_IGNORED`], [`WorkspaceChanges::NESTED_REPOSITORIES`],
/// [`WorkspaceChanges::SUBMODULES`], [`WorkspaceChanges::LARGE_FILES`]), so "no changes" never
/// overclaims. `not_measured` is a fixed reason that names no path.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct WorkspaceChanges {
    pub method: WorkspaceMethod,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub files_changed: Option<u64>,
    pub not_measured: Option<String>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub lines_added: Option<u64>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub lines_removed: Option<u64>,
    pub excluded: Vec<String>,
}

impl WorkspaceChanges {
    /// The `excluded` entry the git path writes: files git ignores were not looked at.
    pub const GIT_IGNORED: &'static str = "git-ignored";
    /// Left out a repository inside the work tree (one the run made with `git init`): #3236.
    pub const NESTED_REPOSITORIES: &'static str = "nested-repositories";
    /// Either tree holds a submodule; uncommitted work inside it is not counted: #3236.
    pub const SUBMODULES: &'static str = "submodules";
    /// A file over the 50 MB hashing cap is compared by size and mtime only: #3236.
    pub const LARGE_FILES: &'static str = "files-over-50mb";
}

/// How a workspace's changes were measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum WorkspaceMethod {
    /// Two git trees of the work tree (tracked and untracked files, ignored ones left out).
    Git,
    /// A walk of every file before and after, compared by size and content hash.
    Snapshot,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[default]
    #[schemars(skip)]
    #[serde(other)]
    Unknown,
}

/// The usage block a turn's model reply carried. A count the provider did not report is `null`,
/// never zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct TurnUsage {
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub prompt_tokens: Option<u64>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub completion_tokens: Option<u64>,
    /// The provider's own total; it can exceed prompt plus completion.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub total_tokens: Option<u64>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub reasoning_tokens: Option<u64>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub cached_tokens: Option<u64>,
}

/// One logical turn ended: the payload of `dispatch.turn`. A `length` finish mid-checkpointing is a
/// continuation, not a turn boundary, and emits `dispatch.checkpoint` instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchTurnPayload {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub turn_seq: u64,
    /// As the endpoint reported it, bounded.
    pub finish_reason: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub tool_calls_count: u64,
    /// `null` when the reply carried no usage block.
    pub usage: Option<TurnUsage>,
    /// The authoritative running turn count (monotonic, 1-based), so a viewer opened mid-dispatch
    /// reads the true count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub turns_so_far: Option<u64>,
    /// The turn's model time, request sent to stream end; absent when no stream was recorded, and
    /// reported once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub generation_ms: Option<u64>,
    /// Each running call's file, in order, so the viewer names the call running now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub tool_paths: Option<Vec<Option<String>>>,
    /// Each running call's tool name, in order; `null` for a name that is no runtime tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub tool_names: Option<Vec<Option<String>>>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchTurnPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// A streamed chunk or a writing tick: the payload of `dispatch.turn.heartbeat`, coalesced to one
/// per interval so topology edges stay animated without flooding the stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchHeartbeatPayload {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub turn_seq: u64,
    /// The chunk's index; absent on a turn's opening heartbeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub partial_index: Option<u64>,
    /// Answer text only: stays 0 while a separate-field-reasoning model reasons.
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub cumulative_chars: u64,
    /// The runtime's own millisecond clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub sampled_at_ms: Option<u64>,
    /// Everything generated, reasoning and tool-call arguments included; `null` when the chunk did
    /// not say.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub generated_chars: Option<u64>,
    /// On a turn's opening heartbeat: the size of the request about to be sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub prompt_chars: Option<u64>,
    /// Present while the model is writing a named tool call, absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub phase: Option<StreamPhase>,
    /// The tool being written, with `phase`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub tool_name: Option<String>,
    /// (#3210, flow 2.3.0) Tokens of this request's uncached prompt the engine
    /// has processed, the latest it reported this turn, with `prompt_total`. Absent when the engine
    /// reports no prefill progress (only the shapes
    /// `darkmux_trajectory::PromptProgressSample` recognizes are read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub prompt_processed: Option<u64>,
    /// (#3210, flow 2.3.0) The size, in tokens, of the part of this request's
    /// prompt the engine has to process: the uncached remainder, not the
    /// whole prompt when a prompt cache holds a prefix (`mlx_lm.server`
    /// passes its cache-miss remainder). With `prompt_processed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub prompt_total: Option<u64>,
    /// (#3210, flow 2.3.0) `true` on the sparse generation beats the writer
    /// picked to ride the fleet hub (at most one per execution every
    /// `HUB_GENERATION_BEAT_INTERVAL_MS`), so another machine's card keeps a
    /// rate and never reads STALL while this one generates. Absent otherwise:
    /// a beat without it stays on this machine unless it is a prompt-phase
    /// beat (`darkmux_flow::is_prompt_phase_heartbeat`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub hub_relay: Option<bool>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchHeartbeatPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// One executed tool call: the payload of `dispatch.tool`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchToolPayload {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub tool_seq: u64,
    /// The authoritative running tool-call count (monotonic, 1-based).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub tool_calls_so_far: Option<u64>,
    pub tool_name: String,
    /// The arguments preview (search pattern, path, command), bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub args: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub args_chars: Option<u64>,
    /// An accepted `create_finding`'s emission, whole (bounded loudly): the model's own JSON,
    /// carried verbatim. Free-form JSON by contract (#3035): the model's own arguments, whatever
    /// keys it chose. `null` for every other call.
    #[cfg_attr(feature = "ts-export", ts(type = "unknown | null"))]
    pub emitted: Option<serde_json::Value>,
    /// The emission's 1-based ordinal; `null` for every other call.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub emit_seq: Option<u64>,
    /// The true result length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub result_chars: Option<u64>,
    /// The result, bounded by eliding its middle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub result: Option<String>,
    /// Whether the tool did its job (true for a red test).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub ok: Option<bool>,
    /// The three-way outcome as classified.
    pub outcome: Option<ToolOutcome>,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub exit_code: Option<i64>,
    pub failure_reason: Option<String>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchToolPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// A compaction was installed: the payload of `dispatch.compaction`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchCompactionPayload {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub generation: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub before_messages: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub after_messages: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub summary_chars: u64,
    /// The utility model that did the work; `null` when none was bound.
    pub compactor_model: Option<String>,
    /// The specialist's model, which stays the record's `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub parent_model: Option<String>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchCompactionPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// The request bound a record names, with its provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct BoundRef {
    /// Which bound: `reasoning_checkpoint_interval`, `max_tokens_per_call`, ...
    pub kind: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub value: Option<u64>,
    /// Which tier resolved it.
    pub source: Option<String>,
}

/// The harness checked in on a turn at the reasoning interval: the payload of
/// `dispatch.checkpoint`. `verdict` is the decision and `tail_ratio` its evidence; `policy` and
/// `would_conclude` tell an enforced conclusion from a recorded finding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchCheckpointPayload {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub turn_seq: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub checkpoint: u64,
    /// `null` when the slice was too short to judge.
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub slice_tokens: Option<u64>,
    /// `null` when the slice was too short to judge, never 0.0, which would read as maximally
    /// repetitive.
    pub tail_ratio: Option<f64>,
    pub verdict: CheckpointVerdict,
    pub bound: Option<BoundRef>,
    /// The degeneracy policy in force, as recorded.
    pub policy: Option<String>,
    /// What the detector found, independent of whether it was allowed to act.
    pub would_conclude: Option<bool>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchCheckpointPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// A turn's reasoning text, bounded: the payload of `dispatch.reasoning`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchReasoningPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub turn_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub reasoning_chars: Option<u64>,
    pub reasoning_text: String,
    /// `inline-think-tags` or `separate-field`.
    pub reasoning_format: String,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchReasoningPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// The runtime delivered system messages to the model: the payload of `dispatch.feedback.injected`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchFeedbackPayload {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub turn_seq: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub message_count: u64,
    pub signal_kinds: Vec<String>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchFeedbackPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// A run rested: the payload of `dispatch.rest`. Two producers: the runtime's own record of a rest
/// it took (`ms`, `turn`, `rest_ms`, `rests`), and a governor's decision to pause, resume or pace
/// (`pause`, and per tier `delay_ms` or `episode`). `reason` names why, `state` the reading behind
/// it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchRestPayload {
    /// Why the loop rested: `turn_delay`, or a paced reason (`thermal`, `thermal-critical`,
    /// `thermal-duty-cycle`, `thermal-episode-limit`, `battery`, `budget`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub reason: Option<String>,
    /// The pace file's own state, an OS thermal-state name when the governor wrote the pause;
    /// absent on a plain turn-delay rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub state: Option<String>,
    /// On the runtime's record: how long it rested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub ms: Option<u64>,
    /// On the runtime's record: the turn it rested after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub turn: Option<u64>,
    /// On the runtime's record: the running total of rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub rest_ms: Option<u64>,
    /// On the runtime's record: the running count of rests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub rests: Option<u64>,
    /// On a governor's record: whether it paused the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub pause: Option<bool>,
    /// On a duty-cycle entry: the delay it instructs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub delay_ms: Option<u64>,
    /// On an episode-limit hold: how many times the machine reached `serious` this mission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub episode: Option<u64>,
    /// On an episode-limit hold: what to check, never a diagnosis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub checklist: Option<String>,
    /// On an episode-limit hold: the command that continues the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub resume_hint: Option<String>,
    /// The scenario file behind a decision made on scripted readings; absent on a real run, so its
    /// presence alone answers "were these readings real".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub simulated_host_source: Option<String>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchRestPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
    fn host_source_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.simulated_host_source)
    }
}

/// One `warn`-policy degeneracy finding: the payload of `dispatch.degeneracy.warning`. Nothing was
/// cut; the runtime never acts under `warn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchDegeneracyWarningPayload {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub turn_seq: u64,
    /// Which look found it: `checkpoint` or `stream_gate`.
    pub source: String,
    pub tail_ratio: Option<f64>,
    pub policy: String,
    pub acted: bool,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchDegeneracyWarningPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// One checkout whose `.git` pointer resolves outside the mounted workdir.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct GitCheckout {
    pub checkout: String,
    pub gitdir_target: String,
    pub kind: GitdirKind,
    pub superproject: Option<String>,
    /// Where the checkout appears inside the container.
    pub container_path: String,
}

/// The preflight found a workdir whose git metadata the container cannot reach: the payload of
/// `dispatch.workdir_git_unavailable`. Every checkout the scan found, not one arbitrary sibling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchWorkdirGitUnavailablePayload {
    /// The issue this finding is tracked under.
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub issue: u64,
    pub workdir: String,
    pub checkouts: Vec<GitCheckout>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchWorkdirGitUnavailablePayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// (#3448) The payload of `dispatch.model.start`, `.loading` and `.ready`: a
/// dispatch making its model resident on an engine darkmux starts servers
/// for. Written between `dispatch.start` and the first turn, only when the
/// model was not already resident. (#3504) Also the payload of
/// `dispatch.queue.wait` and `.resume`, a dispatch waiting for its model's
/// endpoint or memory to free.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchModelPayload {
    /// The `managed` token (`tensorfold`, `flint`).
    pub engine: String,
    /// The `endpoints` id.
    pub endpoint: String,
    /// The profile model's `id`.
    pub model: String,
    /// On `start`: the model darkmux's server on this endpoint ran, which it
    /// stops to run this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub replacing: Option<String>,
    /// On `start`: darkmux's own residents evicted to make room, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<Vec<String>>", optional))]
    pub evicted: Vec<String>,
    /// On `loading` and `ready`: how long the start has taken. (#3504) On
    /// `dispatch.queue.wait` and `.resume`: how long the dispatch has waited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub elapsed_ms: Option<u64>,
    /// (#3504) On `dispatch.queue.wait`: what the dispatch waits on (the
    /// endpoint serving another model, or the memory running dispatches
    /// hold), in the words its `busy` refusal would use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub waiting_on: Option<String>,
    /// (#3504) On `dispatch.queue.wait`: the longest the dispatch waits (its
    /// timeout), ms; absent when its timeout is unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub wait_bound_ms: Option<u64>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for DispatchModelPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

/// The routing decision of a dispatch: the payload of `dispatch.route`, emitted under the
/// dispatch's own session so the topology view pairs it with the dispatch's later records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct DispatchRoutePayload {
    /// The machine an explicit `--machine` named; `null` when the dispatch runs here.
    pub target_machine: Option<String>,
    /// The operator-visible verdict, the topology view's edge colour.
    pub decision: RouteDecision,
    /// On a routed dispatch: the `profile@machine` it was sent as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub profile_address: Option<String>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
}

impl Attribution for DispatchRoutePayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
}

impl From<darkmux_types::config_access::Source> for KnobSource {
    fn from(source: darkmux_types::config_access::Source) -> Self {
        use darkmux_types::config_access::Source;
        match source {
            Source::BuiltIn => KnobSource::BuiltIn,
            Source::Config => KnobSource::Config,
            Source::Env => KnobSource::Env,
        }
    }
}

impl Knob {
    pub fn new(value: Option<KnobValue>, source: KnobSource) -> Self {
        Knob { value, source, configured_value: None }
    }
}

impl BriefRef {
    pub fn finding(key: impl Into<String>) -> Self {
        BriefRef { kind: BriefRefKind::Finding, key: key.into() }
    }

    pub fn mod_(key: impl Into<String>) -> Self {
        BriefRef { kind: BriefRefKind::Mod, key: key.into() }
    }
}

impl BriefRefKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BriefRefKind::Finding => "finding",
            BriefRefKind::Mod => "mod",
            BriefRefKind::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "finding" => Some(BriefRefKind::Finding),
            "mod" => Some(BriefRefKind::Mod),
            _ => None,
        }
    }
}

impl DispatchEndPayload {
    /// The one constructor, so a producer cannot leave `total_turns` out.
    pub fn new(total_turns: u64) -> Self {
        Self {
            wall_ms: None,
            rest_ms: None,
            rests: None,
            paced_rest_ms: None,
            turn_delay_effective_ms: None,
            stdout_chars: None,
            stderr_chars: None,
            stderr_excerpt: None,
            exit_code: None,
            killed_by: None,
            result_class: None,
            error: None,
            stop_reason: None,
            code: None,
            total_turns: Some(total_turns),
            total_tools: None,
            tool_calls_failed: None,
            tool_calls_invalid_name: None,
            tool_calls_ungranted: None,
            total_compactions: None,
            live: None,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            endpoint: None,
            host_window: None,
            workspace_changes: None,
            resumed_from: None,
            kind: None,
            item_index: None,
            step_id: None,
            context: None,
        }
    }

    /// Written by a bookend guard, so a `dispatch.start` is never left orphaned.
    pub fn aborted(endpoint: Option<String>) -> Self {
        Self {
            result_class: Some(ResultClass::Error),
            error: Some("dispatch terminated before completion (early return or panic)".to_string()),
            endpoint,
            ..Self::new(0)
        }
    }
}

#[cfg(test)]
mod role_source_tests {
    use super::RoleInputSource;

    /// Why: #3363.
    #[test]
    fn role_sources_spell_snake_case_and_an_unknown_one_reads_as_unknown() {
        for (source, wire) in [
            (RoleInputSource::Eval, "eval"),
            (RoleInputSource::Builtin, "builtin"),
            (RoleInputSource::LegacyRoot, "legacy_root"),
        ] {
            assert_eq!(serde_json::to_value(source).unwrap(), wire);
            assert_eq!(serde_json::from_value::<RoleInputSource>(wire.into()).unwrap(), source);
        }
        assert_eq!(serde_json::from_value::<RoleInputSource>("from_the_future".into()).unwrap(), RoleInputSource::Unknown);
    }
}

#[cfg(test)]
mod workspace_changes_tests {
    use super::{DispatchEndPayload, WorkspaceChanges, WorkspaceMethod};
    use serde_json::json;

    fn measured() -> WorkspaceChanges {
        WorkspaceChanges {
            method: WorkspaceMethod::Git,
            files_changed: Some(2),
            not_measured: None,
            lines_added: Some(12),
            lines_removed: Some(3),
            excluded: vec![WorkspaceChanges::GIT_IGNORED.to_string()],
        }
    }

    /// Why: #3236. Counts and totals only; no file list rides the terminal.
    #[test]
    fn the_terminal_payload_carries_counts_and_never_a_file_list() {
        let payload = DispatchEndPayload { workspace_changes: Some(measured()), ..DispatchEndPayload::new(1) };
        let wire = serde_json::to_value(&payload).unwrap();
        let block = wire["workspace_changes"].as_object().expect("present when measured");
        let keys: Vec<&str> = block.keys().map(String::as_str).collect();
        assert_eq!(keys, ["method", "files_changed", "not_measured", "lines_added", "lines_removed", "excluded"]);
        assert!(!wire.to_string().contains("\"files\""), "{wire}");
    }

    /// Why: #3236.
    #[test]
    fn an_unmeasured_count_is_written_as_null() {
        let unread = WorkspaceChanges {
            method: WorkspaceMethod::Snapshot,
            not_measured: Some("reading the workspace failed".into()),
            ..WorkspaceChanges::default()
        };
        let wire = serde_json::to_value(&unread).unwrap();
        assert_eq!(wire["files_changed"], json!(null));
        assert_eq!(wire["lines_added"], json!(null));
        assert_eq!(wire["method"], json!("snapshot"));
    }

    /// Why: #3236 (contract 5).
    #[test]
    fn an_older_or_newer_archive_reads_leniently() {
        let old: DispatchEndPayload = serde_json::from_value(json!({"total_turns": 3, "exit_code": 0})).unwrap();
        assert_eq!(old.workspace_changes, None);
        assert_eq!(old.total_turns, Some(3));

        let garbled: DispatchEndPayload =
            serde_json::from_value(json!({"total_turns": 1, "workspace_changes": {"files_changed": "two"}})).unwrap();
        assert_eq!(garbled.workspace_changes, None, "a wrong-typed block costs the block only");
        assert_eq!(garbled.total_turns, Some(1));

        let newer: DispatchEndPayload = serde_json::from_value(json!({
            "total_turns": 1,
            "workspace_changes": {"method": "from_the_future", "files_changed": 0, "a_newer_key": true}
        }))
        .unwrap();
        let block = newer.workspace_changes.expect("a newer block still reads");
        assert_eq!(block.method, WorkspaceMethod::Unknown);
        assert_eq!(block.files_changed, Some(0));
        assert!(block.excluded.is_empty());
    }
}
