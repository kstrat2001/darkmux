//! The initial node-link snapshot for `GET /mission/:id/graph.json`; the lens layers live status on it from SSE.
//! Steps are rows inside their task node. Why: #1284, #1401.

use darkmux_crew::types::{Mission, MissionStatus, NodeStatus, Phase, PhaseStatus, Step, Task};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// What a graph node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    Phase,
    Task,
}

/// What an edge means: `Contains` (phase to task) or `DependsOn` (a real
/// `Task::depends_on`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Contains,
    DependsOn,
}

/// A node's display status: a task's own display status, or a phase's. The two
/// sets differ (`Degraded` is a phase-only verdict), so the wire type is their
/// union and each variant serializes as its bare status word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(untagged)]
pub enum GraphNodeStatus {
    Task(TaskDisplayStatus),
    Phase(PhaseDisplayStatus),
}

/// One node in the rendered graph — a Phase or a Task (steps render as
/// rows inside a Task node, see the module doc — #1401).
///
/// **Wire casing contract:** serialized `camelCase` (`parentId`,
/// `startedTs`, `completedTs`) because the CONSUMER is JS/TS
/// (`ui/src/lenses/mission/graph.ts` reads `n.parentId` in `computeLayout`).
/// The review gate on the first cut of this feature caught the mismatch
/// (Rust emitted `parent_id`, JS read `parentId` — every task grouped
/// under a missing parent and the whole layout collapsed to the origin);
/// the `mission_graph_json_fan_in_shape` route test now pins the exact
/// key the JS reads so a rename on either side fails a test instead of
/// silently flattening the layout.
#[derive(Debug, Clone, Serialize, PartialEq, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub id: String,
    pub label: String,
    pub kind: NodeKind,
    pub status: GraphNodeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub started_ts: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub completed_ts: Option<u64>,
    /// Layering depth for layout (0 = a root with no known upstream
    /// dependency). Phase nodes use their position in
    /// `Mission::phase_ids`; task nodes use the task-dependency
    /// longest-path depth computed by [`layer_tasks_by_depth`].
    /// Diagram-only, never scheduler-authoritative — see that function's
    /// doc for the cycle/dangling-reference fallback.
    #[cfg_attr(test, ts(type = "number"))]
    pub depth: usize,
    /// (#1398) The FULL phase/task description, for a tooltip/detail
    /// affordance — `label` above is the short operator-facing name
    /// (`display_name` → `id`, never `description`), so the long text
    /// (which for `coder-phase` doubles as the coder's dispatch brief)
    /// stays one hover away rather than truncating the node itself. `None`
    /// when the phase/task has no description text at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub description: Option<String>,
    /// (#1401) One row per Step in `Task.step_ids` order — empty for a
    /// phase node. The page renders each row as `label` + a status dot (a
    /// `"running"` row pulses); `id` is what the page's SSE handler
    /// matches an incoming step-lifecycle record's `handle` against to
    /// flip a row's status in place, without needing a separate node to
    /// look up.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub steps: Option<Vec<StepRow>>,
    /// (#2406, extended #2343) A phase node's task-count breakdown, e.g.
    /// `"7 complete · 1 errored · 4 running"` — populated ONLY for a phase
    /// node whose rolled-up status is `running`, `waiting`, or `degraded`
    /// (the cases where a bare status word hides a real mix; see
    /// [`phase_task_rollup`]). The page renders this as the status chip's
    /// tooltip/sub-label so the operator's first read of a live, waiting,
    /// or degraded phase carries the counts, not just the one word. `None`
    /// for every task/step node, and for a phase node whose tasks are
    /// uniform (all-complete, all-planned, …) — a breakdown of a uniform
    /// set adds nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub status_note: Option<String>,
    /// Why an `abandoned` node was abandoned, in the run row's own vocabulary
    /// (`Run::abandoned_reason`): `aborted` when an operator's stop ended a step
    /// under this node ([`abandoned_reason_of`]), so the node reads "aborted"
    /// as the run's row does. Absent for every other status, and for a node
    /// abandoned for another reason (a failed dependency, a phase that stopped
    /// early on its own). Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub abandoned_reason: Option<crate::runs::AbandonReason>,
}

/// One row inside a Task node's card (#1401). Same `camelCase` wire
/// contract as [`GraphNode`].
#[derive(Debug, Clone, Serialize, PartialEq, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "camelCase")]
pub struct StepRow {
    pub id: String,
    /// Resolved via [`resolve_step_label`] — StepKind display name → kind
    /// id → step id → `"unknown"` (#1402).
    pub label: String,
    /// (#1403) The RAW step kind id (`"dispatch.internal"`, `"dispatch.map"`,
    /// `"mission.coder"`, `"procedural.shell"`, …) — distinct from the
    /// human `label`. The page gates the live token/turn meter on this: an
    /// AI-DISPATCHING kind (`dispatch.*` except `dispatch.summary`,
    /// `mission.coder/verify`) shows a meter; a procedural kind
    /// (`procedural.*`, `records.gather`, `mission.worktree`) shows
    /// none. Empty string when the kind is genuinely unknown (a synthesized
    /// step with no config-snapshot recovery — see `build_mission_graph`);
    /// the page then falls back to showing a meter only if metrics arrive.
    pub kind: String,
    pub status: NodeStatus,
    /// (#3195) The step waits for its turn ([`step_waiting`]): `running` by
    /// the scheduler's word, but admitted and not yet dispatching, queued
    /// for its call slot or its wave's model. Absent when it does not wait.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub waiting: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub started_ts: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub completed_ts: Option<u64>,
    /// (#1432 item 4) The step's token/turn totals folded from this
    /// mission's flow records at page-load time, so a completed step whose
    /// dispatch ran BEFORE the page opened shows its real total immediately
    /// (the page's SSE channel is tail-from-now, so without this a page
    /// opened after a step finished renders its meter blank). Absent (None)
    /// for a step that never dispatched or whose records aren't on disk (a
    /// mixed-era mission) — the page then shows the idle placeholder, an
    /// honest "no data" rather than a wrong zero. MIXED-ERA also includes
    /// records from before the #1436 session-id rename: a colon-era
    /// `step:<id>` session id matches none of the fold's correlation keys
    /// (which read the `step-<id>` and 4.0 shapes), so pre-rename steps stay
    /// honest-absent rather than mis-folding — pinned by
    /// `fold_finals_colon_era_session_ids_do_not_fold`. The SSE stream stays
    /// the LIVE-increment channel; `tokensFinal` is the sum of the step's usage
    /// records (#3067: the one token sum) and `turnsFinal` its terminals' turns.
    /// Additive camelCase (`tokensFinal`/`turnsFinal`); pre-#1432
    /// consumers ignore them.
    ///
    /// **Gated on `started_ts.is_some()` (#1488 follow-up).** `review.json`'s
    /// step ids (`unit-intent-vs-diff-step`, `deliver-step`, …) are literal
    /// constants reused by EVERY review mission instance, not scoped to one
    /// mission run, and the backfill's day-file window has no
    /// upper bound — so an unrelated, earlier same-day mission's real
    /// completed dispatch can fold onto a same-named step that hasn't
    /// started in THIS mission. A not-yet-started step (no `started_ts`)
    /// therefore always carries `tokens_final: None`, regardless of what the
    /// fold found — "the graph tells the truth" extends to the finalized
    /// total, not just the live SSE meter (which #1488 already gated
    /// client-side on `startTs > 0`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub tokens_final: Option<u64>,
    /// (#3067) The utility share of `tokens_final` (darkmux's own compaction
    /// and routing calls inside the step), named so every surface can show the
    /// one total with its utility part. Absent when none was measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub tokens_utility: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub turns_final: Option<u64>,
    /// (#1481) The resolved model this step's dispatch ran against, read from
    /// the persisted `Step.config` (`model`, else `model_key`). A
    /// `dispatch.map` seat stamps its launch-resolved model here, so the
    /// page can render WHICH model staffed a seat directly on its card
    /// (the graph payload otherwise carried no model at all, forcing a full
    /// re-navigate to the run view). Historical records from the retired
    /// review funnel (`review-probe-*`/`review-judge`/`review-verify`,
    /// minted by the since-deleted `build_review_graph`'s per-role
    /// role→profile→model rollup, #1475) still carry this field, so the
    /// viewer renders those old runs the same way. `None` when the step
    /// config declares no
    /// model: a procedural step (bundle/dedup), a not-yet-materialized
    /// synthesized step (unresolved template config), or a Tier 3 kind
    /// (`mission.coder`) whose model resolves at dispatch time and isn't
    /// stamped into the step config — the page omits the chip cleanly in
    /// every such case (operator sovereignty #44: show provenance where it
    /// exists, never fabricate it).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    /// (F9) Why an errored step errored: its error message, bounded to one
    /// line exactly as its `step.error` flow record carries it
    /// (`StepErrorPayload::from_message`, the one owner of that bound).
    /// Absent for a step that did not error.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
    /// `aborted` for a step an operator's stop ended (`Step::stop_reason`,
    /// beside `status: abandoned`): the step reads "aborted", as the run's
    /// row does. Absent otherwise. Additive.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub abandoned_reason: Option<crate::runs::AbandonReason>,
}

/// An operator's stop reads `aborted` on every surface. Why: #3158.
pub fn abandoned_reason_of<'a>(
    abandoned: bool,
    steps: impl IntoIterator<Item = &'a Step>,
) -> Option<crate::runs::AbandonReason> {
    (abandoned && steps.into_iter().any(Step::stopped_by_operator)).then_some(crate::runs::AbandonReason::Aborted)
}

impl GraphNode {
    pub fn status_word(&self) -> String {
        shown_word(&self.status, self.abandoned_reason)
    }
}

impl StepRow {
    /// `waiting` for a step that waits for its turn, as its task reads. Why: #3195.
    pub fn status_word(&self) -> String {
        if self.waiting {
            return "waiting".to_string();
        }
        shown_word(&self.status, self.abandoned_reason)
    }
}

fn shown_word<T: Serialize>(status: &T, reason: Option<crate::runs::AbandonReason>) -> String {
    if reason == Some(crate::runs::AbandonReason::Aborted) {
        return "aborted".to_string();
    }
    serde_json::to_value(status).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// One edge in the rendered graph. Same `camelCase` wire contract as
/// [`GraphNode`] (a no-op for the current single-word field names, but the
/// attribute keeps a future two-word field from re-introducing the
/// casing trap).
#[derive(Debug, Clone, Serialize, PartialEq, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub id: String,
    pub source: String,
    pub target: String,
    /// `"contains"` (phase→task) or `"depends_on"` (a real `Task::depends_on`
    /// dependency — #1401 retired the derived step-granularity edges this
    /// used to carry; every dependency edge connects two TASK nodes now).
    pub kind: EdgeKind,
}

/// The full graph payload for one mission.
///
/// Deliberately snake_case on the wire (NO `rename_all` — `mission_id`,
/// `mission_status`, `generated_at_ms`), matching every other daemon
/// endpoint's envelope convention (`/missions`, `/phases`, `/lab/*`), and
/// the page's JS reads it that way (`g.mission_id`, `g.mission_status`).
/// Only the node/edge OBJECTS are camelCase — see [`GraphNode`]'s casing
/// contract. The `mission_graph_json_fan_in_shape` test pins both casings.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct MissionGraph {
    pub mission_id: String,
    pub mission_status: MissionStatus,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// `true` when the mission has phase data but NO task/step graph
    /// underneath any phase — a pre-registry instance (#1284 Packet 4a) or
    /// a freeform hand-authored mission with step-less phases. The page renders a phases-only
    /// graph with a note instead of an error.
    pub legacy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub note: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub generated_at_ms: u64,
}

/// Why: #1472.
fn phase_status_to_node(s: PhaseStatus) -> NodeStatus {
    match s {
        PhaseStatus::Planned => NodeStatus::Planned,
        PhaseStatus::Running => NodeStatus::Running,
        PhaseStatus::Complete => NodeStatus::Complete,
        PhaseStatus::Abandoned => NodeStatus::Abandoned,
        PhaseStatus::Unknown => NodeStatus::Unknown,
    }
}

/// An empty description (every literal's default) is no tooltip. Why: #1398.
fn description_or_none(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

/// Why: #1481.
fn step_model_from_config(config: &serde_json::Value) -> Option<String> {
    let read = |key: &str| {
        config
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    read("model").or_else(|| read("model_key"))
}

/// A Task's DISPLAY status — a superset of `NodeStatus` at the TASK level
/// only, adding `Waiting` (#2343). Deliberately its OWN type rather than a
/// new `NodeStatus` variant, same reasoning as [`PhaseDisplayStatus`] one
/// level up: `NodeStatus` is the SCHEDULER's own step lifecycle type (a
/// `Step`'s real state machine — `run_step_graph`'s wave loop flips it
/// `Planned` -> `Running` -> `Complete`/`Error`/`Abandoned`, and nothing
/// about that transition table should widen for a concept that exists only
/// in DISPLAY), while a Task's own status is read-only, derived fresh from
/// its steps on every graph build (`Task` carries no `status` field of its
/// own — #1230/#1341).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum TaskDisplayStatus {
    Planned,
    /// (#2343) The task has made progress but nothing is genuinely
    /// executing right now — see [`derive_task_status`]'s own doc for the
    /// two shapes this covers. Distinct from `Planned` (nothing has
    /// happened at all) and from `Running` (a step is ACTUALLY
    /// dispatching this instant).
    Waiting,
    Running,
    Complete,
    Error,
    Abandoned,
}

impl TaskDisplayStatus {
}

/// `Running` without `started_ts` is admitted, not dispatching, so it reads `Waiting`. Why: #2343.
/// `Abandoned` outranks an admitted sibling; whether the scheduler can produce that pair is unverified.
fn derive_task_status(steps: &[(NodeStatus, Option<u64>)]) -> TaskDisplayStatus {
    if steps.iter().any(|(s, _)| *s == NodeStatus::Error) {
        return TaskDisplayStatus::Error;
    }
    if steps.iter().any(|(s, started)| *s == NodeStatus::Running && started.is_some()) {
        return TaskDisplayStatus::Running;
    }
    if !steps.is_empty() && steps.iter().all(|(s, _)| *s == NodeStatus::Complete) {
        return TaskDisplayStatus::Complete;
    }
    if steps.iter().any(|(s, _)| *s == NodeStatus::Abandoned) {
        return TaskDisplayStatus::Abandoned;
    }
    if steps
        .iter()
        .any(|(s, started)| *s == NodeStatus::Complete || (*s == NodeStatus::Running && started.is_none()))
    {
        return TaskDisplayStatus::Waiting;
    }
    TaskDisplayStatus::Planned
}

/// Why: #3195.
pub(crate) fn step_waiting(status: NodeStatus, started_ts: Option<u64>) -> bool {
    status == NodeStatus::Running && derive_task_status(&[(status, started_ts)]) == TaskDisplayStatus::Waiting
}

/// (#2406, extended #2343) A phase's DISPLAY status — a superset of
/// `NodeStatus` at the PHASE level only, adding `Degraded` and `Waiting`.
/// Deliberately its OWN type rather than a new `NodeStatus` variant:
/// `NodeStatus` is the SCHEDULER's own step/task lifecycle type
/// (`NodeStatus::next_variant`/`ALL` drive real state-machine transitions),
/// and a phase's rolled-up "how is this SET of independent tasks doing"
/// never drives one — it is read-only display derived fresh from current
/// task statuses on every graph build. Giving `NodeStatus` a `Degraded`/
/// `Waiting` a task could never legitimately reach (task level keeps "any
/// Error wins" unchanged, see `derive_task_status`) would widen the
/// scheduler's own vocabulary for a concept that only exists one level up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum PhaseDisplayStatus {
    Planned,
    /// (#2343) None of the phase's tasks is GENUINELY running (see
    /// [`TaskDisplayStatus::Waiting`]'s own doc), but the phase is not
    /// done — the same concept as the task-level word, one level up: at
    /// least one task has made progress (or is admitted-not-dispatched)
    /// while no task is actively executing this instant. See
    /// [`phase_task_rollup`]'s own doc for the exact rollup rule.
    Waiting,
    Running,
    Complete,
    /// (#2406) Terminal, but a genuine MIX of `Complete` and `Error`/
    /// `Abandoned` among the phase's own tasks. Matches
    /// `crew::envelope::PhaseOutcomeKind::Degraded`'s spelling and
    /// semantics exactly (see that type's own doc) — this is the SAME
    /// concept, read from live task data instead of the persisted
    /// envelope.
    Degraded,
    Error,
    Abandoned,
}

impl PhaseDisplayStatus {
    /// Mirrors the lens's `statusRank` (`ui/src/lenses/mission/graph.ts`). Why: #1868.
    fn rank(self) -> u8 {
        match self {
            PhaseDisplayStatus::Planned => 0,
            PhaseDisplayStatus::Waiting | PhaseDisplayStatus::Running => 1,
            PhaseDisplayStatus::Complete
            | PhaseDisplayStatus::Degraded
            | PhaseDisplayStatus::Error
            | PhaseDisplayStatus::Abandoned => 2,
        }
    }

    /// Never `Waiting` or `Degraded`: both are derived only. Why: #2343.
    fn from_node_status(s: NodeStatus) -> Self {
        match s {
            // A status a newer darkmux wrote reads as not started. Why: #3035.
            NodeStatus::Planned | NodeStatus::Unknown => PhaseDisplayStatus::Planned,
            NodeStatus::Running => PhaseDisplayStatus::Running,
            NodeStatus::Complete => PhaseDisplayStatus::Complete,
            NodeStatus::Abandoned => PhaseDisplayStatus::Abandoned,
            NodeStatus::Error => PhaseDisplayStatus::Error,
        }
    }
}

/// Counts of derived task statuses, never raw step counts. Why: #2406.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PhaseTaskCounts {
    complete: usize,
    errored: usize,
    running: usize,
    waiting: usize,
    planned: usize,
    abandoned: usize,
}

impl PhaseTaskCounts {
    fn from_task_statuses(statuses: &[TaskDisplayStatus]) -> Self {
        let mut c = PhaseTaskCounts::default();
        for s in statuses {
            match s {
                TaskDisplayStatus::Complete => c.complete += 1,
                TaskDisplayStatus::Error => c.errored += 1,
                TaskDisplayStatus::Running => c.running += 1,
                TaskDisplayStatus::Waiting => c.waiting += 1,
                TaskDisplayStatus::Planned => c.planned += 1,
                TaskDisplayStatus::Abandoned => c.abandoned += 1,
            }
        }
        c
    }

    fn total(&self) -> usize {
        self.complete + self.errored + self.running + self.waiting + self.planned + self.abandoned
    }

    fn any_terminal(&self) -> bool {
        self.complete + self.errored + self.abandoned > 0
    }
}

/// A phase is a set of independent tasks, so one errored task never makes it `error`. Why: #2406, #2343.
fn phase_task_rollup(task_statuses: &[TaskDisplayStatus]) -> (PhaseDisplayStatus, PhaseTaskCounts) {
    let counts = PhaseTaskCounts::from_task_statuses(task_statuses);
    let live_running = counts.running > 0;
    let live_waiting = !live_running && (counts.waiting > 0 || (counts.planned > 0 && counts.any_terminal()));
    let status = if live_running {
        PhaseDisplayStatus::Running
    } else if live_waiting {
        PhaseDisplayStatus::Waiting
    } else if counts.total() == 0 || counts.planned == counts.total() {
        PhaseDisplayStatus::Planned
    } else if counts.complete == counts.total() {
        PhaseDisplayStatus::Complete
    } else if counts.complete > 0 {
        PhaseDisplayStatus::Degraded
    } else if counts.errored > 0 {
        PhaseDisplayStatus::Error
    } else {
        PhaseDisplayStatus::Abandoned
    };
    (status, counts)
}

/// Only for `Running`, `Waiting` and `Degraded`, where one word hides a mix. Why: #2406, #2343.
fn phase_status_note(status: PhaseDisplayStatus, counts: &PhaseTaskCounts) -> Option<String> {
    if !matches!(
        status,
        PhaseDisplayStatus::Running | PhaseDisplayStatus::Waiting | PhaseDisplayStatus::Degraded
    ) {
        return None;
    }
    let mut parts = Vec::new();
    if counts.complete > 0 {
        parts.push(format!("{} complete", counts.complete));
    }
    if counts.errored > 0 {
        parts.push(format!("{} errored", counts.errored));
    }
    if counts.abandoned > 0 {
        parts.push(format!("{} abandoned", counts.abandoned));
    }
    if counts.running > 0 {
        parts.push(format!("{} running", counts.running));
    }
    if counts.waiting > 0 {
        parts.push(format!("{} waiting", counts.waiting));
    }
    if counts.planned > 0 {
        parts.push(format!("{} planned", counts.planned));
    }
    if parts.is_empty() { None } else { Some(parts.join(" · ")) }
}

/// Named ties go to the derived side so a persisted word cannot launder it; a persisted abort loses to none.
/// Why: #2406, #3074, #2343.
fn derived_overrides_persisted(derived: PhaseDisplayStatus, persisted: PhaseDisplayStatus) -> bool {
    let complete_hides = persisted == PhaseDisplayStatus::Complete
        && matches!(
            derived,
            PhaseDisplayStatus::Degraded | PhaseDisplayStatus::Error | PhaseDisplayStatus::Abandoned
        );
    let running_hides =
        derived == PhaseDisplayStatus::Waiting && persisted == PhaseDisplayStatus::Running;
    complete_hides || running_hides || derived.rank() > persisted.rank()
}

/// The persisted status wins unless the rollup outranks it or wins a named tie: `PhaseStatus` cannot say
/// "terminal with a mix" or "in flight, nothing executing". Why: #1472, #2406, #2343.
fn phase_display_status(
    persisted: PhaseStatus,
    task_statuses: &[TaskDisplayStatus],
) -> (PhaseDisplayStatus, PhaseTaskCounts) {
    let (derived, counts) = phase_task_rollup(task_statuses);
    let persisted_status = PhaseDisplayStatus::from_node_status(phase_status_to_node(persisted));
    let winner = if derived_overrides_persisted(derived, persisted_status) { derived } else { persisted_status };
    (winner, counts)
}

/// Diagram layering only, never the scheduler's: a dangling dependency adds nothing, a cycle gets depth 0. Why: #1384.
pub fn layer_tasks_by_depth(tasks: &[Task]) -> BTreeMap<String, usize> {
    let by_id: BTreeMap<&str, &Task> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let cyclic = cyclic_task_ids(tasks, &by_id);
    let mut memo: BTreeMap<String, usize> = BTreeMap::new();

    fn visit(
        id: &str,
        by_id: &BTreeMap<&str, &Task>,
        cyclic: &BTreeSet<String>,
        memo: &mut BTreeMap<String, usize>,
    ) -> usize {
        if let Some(d) = memo.get(id) {
            return *d;
        }
        let Some(task) = by_id.get(id) else {
            return 0;
        };
        // Edges into a cyclic node are filtered out first, so this never re-enters a node. Why: #1384.
        let depth = task
            .depends_on
            .iter()
            .filter(|dep| by_id.contains_key(dep.as_str()) && !cyclic.contains(dep.as_str()))
            .map(|dep| 1 + visit(dep, by_id, cyclic, memo))
            .max()
            .unwrap_or(0);
        memo.insert(id.to_string(), depth);
        depth
    }

    for task in tasks {
        visit(&task.id, &by_id, &cyclic, &mut memo);
    }
    memo
}

/// Collects cycle members instead of erroring, so each gets a deterministic depth 0. Why: #1384.
fn cyclic_task_ids(tasks: &[Task], by_id: &BTreeMap<&str, &Task>) -> BTreeSet<String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Color {
        Gray,
        Black,
    }

    fn visit(
        id: &str,
        by_id: &BTreeMap<&str, &Task>,
        colors: &mut BTreeMap<String, Color>,
        path: &mut Vec<String>,
        cyclic: &mut BTreeSet<String>,
    ) {
        match colors.get(id).copied() {
            Some(Color::Black) => return,
            Some(Color::Gray) => {
                if let Some(pos) = path.iter().position(|p| p == id) {
                    for n in &path[pos..] {
                        cyclic.insert(n.clone());
                    }
                }
                return;
            }
            None => {}
        }
        colors.insert(id.to_string(), Color::Gray);
        path.push(id.to_string());
        if let Some(task) = by_id.get(id) {
            for dep in &task.depends_on {
                if by_id.contains_key(dep.as_str()) {
                    visit(dep, by_id, colors, path, cyclic);
                }
            }
        }
        path.pop();
        colors.insert(id.to_string(), Color::Black);
    }

    let mut colors = BTreeMap::new();
    let mut path = Vec::new();
    let mut cyclic = BTreeSet::new();
    for task in tasks {
        visit(&task.id, by_id, &mut colors, &mut path, &mut cyclic);
    }
    cyclic
}

fn current_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ─── Step kind display-name fallback chain (#1402) ─────────────────────

/// A copy: this crate cannot depend on the root crate, whose test pins this table against the impls.
/// Why: #1402, #1352.
pub fn mission_step_kind_display_name(kind: &str) -> Option<&'static str> {
    match kind {
        "mission.worktree" => Some("Worktree"),
        "mission.coder" => Some("Coder"),
        "mission.verify" => Some("Verify (QA)"),
        _ => None,
    }
}

fn step_kind_display_name(kind: &str) -> Option<&'static str> {
    if let Ok(k) = darkmux_crew::step_kinds::StepKindRegistry::with_builtins().get(kind) {
        return Some(k.display_name());
    }
    mission_step_kind_display_name(kind)
}

pub fn resolve_step_label(kind: &str, step_id: &str) -> String {
    if kind.is_empty() {
        return if step_id.is_empty() { "unknown".to_string() } else { step_id.to_string() };
    }
    step_kind_display_name(kind).map(str::to_string).unwrap_or_else(|| kind.to_string())
}

// ─── config-snapshot kind recovery for synthesized steps (#1402) ───────

/// Mid-run, with no Step file yet: the kind was frozen at mint time in the snapshot. Why: #1402.
fn kind_from_config_snapshot(mission_id: &str, real_task_id: &str, real_step_id: &str) -> Option<String> {
    let config = darkmux_crew::lifecycle::load_config_snapshot(mission_id).ok().flatten()?;
    for phase in &config.phases {
        // Mirrors `mission_launch`'s phase id rule, so no launch-time state is needed. Why: #1402.
        let real_phase_id = format!("{mission_id}-{}", phase.id);
        for task_cfg in &phase.tasks {
            let candidate_task_id = substitute_id_placeholder_prefix(&task_cfg.id, &phase.id, &real_phase_id);
            if candidate_task_id != real_task_id {
                continue;
            }
            for step_cfg in &task_cfg.steps {
                let candidate_step_id =
                    substitute_id_placeholder_prefix(&step_cfg.id, &phase.id, &real_phase_id);
                if candidate_step_id == real_step_id {
                    return Some(step_cfg.kind.clone());
                }
            }
        }
    }
    None
}

/// A local copy of `mission_config::interpret`'s private `substitute_id`. Why: #1402.
fn substitute_id_placeholder_prefix(id: &str, doc_phase_id: &str, real_phase_id: &str) -> String {
    if real_phase_id == doc_phase_id {
        return id.to_string();
    }
    let prefix = format!("{doc_phase_id}-");
    match id.strip_prefix(prefix.as_str()) {
        Some(rest) => format!("{real_phase_id}-{rest}"),
        None => id.to_string(),
    }
}


/// The lens folds the same usage records live, and the display takes the larger. Why: #1432.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct StepFinals {
    pub tokens: Option<u64>,
    pub utility: Option<u64>,
    pub turns: Option<u64>,
}

/// The lens's `stepForRecord` keys, in its order. Another mission's `mission_id` is refused first: step ids are
/// config-scoped. A legacy record with none still matches. Why: #1641.
fn step_for_record<'a>(
    rec: &serde_json::Value,
    step_ids: &'a BTreeSet<String>,
    mission_id: &str,
) -> Option<&'a str> {
    if let Some(rec_mid) = rec.get("mission_id").and_then(|m| m.as_str()) {
        if !rec_mid.is_empty() && rec_mid != mission_id {
            return None;
        }
    }
    if let Some(payload) = darkmux_flow::reader::payload_of(rec) {
        if let Some(found) = payload.step_id().and_then(|sid| step_ids.get(sid)) {
            return Some(found.as_str());
        }
    }
    if let Some(found) = session_step(rec, mission_id).and_then(|id| step_ids.get(&id)) {
        return Some(found.as_str());
    }
    if let Some(handle) = rec.get("handle").and_then(|s| s.as_str()) {
        if let Some(found) = step_ids.get(handle) {
            return Some(found.as_str());
        }
    }
    None
}

/// Why: #2993.
fn session_step(rec: &serde_json::Value, mission_id: &str) -> Option<String> {
    let session = rec.get("session_id")?.as_str()?;
    darkmux_types::session_id::SessionId::parse(session)
        .ok()
        .filter(|s| s.mission_id() == Some(mission_id))?
        .step_id()
        .map(str::to_string)
}

/// So the viewer reads a typed field and never parses a session id. Why: #2993.
pub fn stamp_session_steps(records: &mut [serde_json::Value], mission_id: &str) {
    for rec in records {
        if rec.pointer("/payload/step_id").is_some() {
            continue;
        }
        let Some(step) = session_step(rec, mission_id) else { continue };
        let Some(obj) = rec.as_object_mut() else { continue };
        let payload = obj.entry("payload").or_insert_with(|| serde_json::json!({}));
        if payload.is_null() {
            *payload = serde_json::json!({});
        }
        if let Some(p) = payload.as_object_mut() {
            p.insert("step_id".into(), serde_json::Value::String(step));
        }
    }
}

/// Tokens are the usage records' sum, never a terminal's `total_tokens`; turns sum every terminal, so a retry
/// counts both attempts. The lens takes the larger of this and its live fold. Why: #1432, #3067.
pub(crate) fn fold_step_finals<I>(
    records: I,
    step_ids: &BTreeSet<String>,
    mission_id: &str,
) -> BTreeMap<String, StepFinals>
where
    I: IntoIterator<Item = serde_json::Value>,
{
    let mut acc: BTreeMap<String, FinalsAcc> = BTreeMap::new();
    for rec in records {
        let Some(sid) = step_for_record(&rec, step_ids, mission_id) else {
            continue;
        };
        if let Some(usage) = darkmux_crew::usage::usage_contribution(&rec) {
            let entry = acc.entry(sid.to_string()).or_default();
            entry.tokens = entry.tokens.saturating_add(usage.total);
            if usage.purpose == darkmux_crew::usage::UsagePurpose::Utility {
                entry.utility = entry.utility.saturating_add(usage.total);
            }
            entry.reported |= usage.reported;
            continue;
        }
        // One execution's terminal (an attempt, a map item): its own turns.
        if let Some(darkmux_flow::Payload::DispatchComplete(p) | darkmux_flow::Payload::DispatchError(p)) =
            darkmux_flow::reader::payload_of(&rec)
        {
            let entry = acc.entry(sid.to_string()).or_default();
            if let Some(n) = p.total_turns {
                entry.turns = Some(entry.turns.unwrap_or(0).saturating_add(n));
            }
        }
    }
    acc.into_iter()
        .map(|(sid, a)| {
            let utility = (a.reported && a.utility > 0).then_some(a.utility);
            (sid, StepFinals { tokens: a.reported.then_some(a.tokens), utility, turns: a.turns })
        })
        .collect()
}

#[derive(Default)]
struct FinalsAcc {
    tokens: u64,
    utility: u64,
    /// None reported means unmeasured, not 0.
    reported: bool,
    turns: Option<u64>,
}

/// Step ids like `deliver-step` repeat across missions and the window has no upper bound, so a step not
/// started owns no tokens. Why: #1488.
fn gate_finals_by_started(started: bool, fin: Option<&StepFinals>) -> (Option<u64>, Option<u64>, Option<u64>) {
    if !started {
        return (None, None, None);
    }
    (fin.and_then(|f| f.tokens), fin.and_then(|f| f.utility), fin.and_then(|f| f.turns))
}

/// Also keeps non-day `.jsonl` files out of the scan. Why: #1459.
fn day_stem_to_epoch_days(stem: &str) -> Option<i64> {
    let b = stem.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = stem[0..4].parse().ok()?;
    let m: u32 = stem[5..7].parse().ok()?;
    let d: u32 = stem[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(darkmux_flow::days_from_civil(y, i64::from(m), i64::from(d)))
}

/// Test-only: names today's flow file without a date crate.
#[cfg(test)]
pub(crate) fn epoch_days_to_stem(days: i64) -> String {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Timezone and rollover skew between `created_ts`'s clock and the flow file's UTC day. Why: #3916.
const BACKFILL_DAY_MARGIN_DAYS: i64 = 1;

/// A long-lived mission stops folding here on a polled endpoint; files scan oldest-first, so the kept prefix is
/// deterministic. Why: #3916.
pub(crate) const MAX_BACKFILL_RECORDS: usize = 100_000;

/// Only day files from the mission's creation day, less the margin; anything unreadable is skipped. Why: #1459.
fn backfill_step_finals(
    flows_dir: &std::path::Path,
    step_ids: &BTreeSet<String>,
    mission_id: &str,
    mission_created_ts: u64,
) -> BTreeMap<String, StepFinals> {
    backfill_step_finals_bounded(flows_dir, step_ids, mission_id, mission_created_ts, MAX_BACKFILL_RECORDS)
}

fn backfill_step_finals_bounded(
    flows_dir: &std::path::Path,
    step_ids: &BTreeSet<String>,
    mission_id: &str,
    mission_created_ts: u64,
    max_records: usize,
) -> BTreeMap<String, StepFinals> {
    use std::ops::ControlFlow;
    if step_ids.is_empty() || max_records == 0 {
        return BTreeMap::new();
    }
    let Ok(dir) = std::fs::read_dir(flows_dir) else {
        return BTreeMap::new();
    };
    let min_day = (mission_created_ts / 86400) as i64 - BACKFILL_DAY_MARGIN_DAYS;
    let mut day_files: Vec<std::path::PathBuf> = dir
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                return false;
            }
            p.file_stem()
                .and_then(|s| s.to_str())
                .and_then(day_stem_to_epoch_days)
                .is_some_and(|days| days >= min_day)
        })
        .collect();
    day_files.sort();
    let mut records: Vec<serde_json::Value> = Vec::new();
    for path in day_files {
        let walked = darkmux_flow::reader::for_each_utf8_line(&path, |line| {
            records.extend(darkmux_flow::reader::parse_value(line));
            if records.len() >= max_records { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        });
        if matches!(walked, Ok(ControlFlow::Break(()))) {
            break;
        }
    }
    fold_step_finals(records, step_ids, mission_id)
}

/// One corrupt step file drops its phase's whole step set (`load_json_dir`). Why: #1384. A step with no file
/// yet gets a planned row, kind from `config-snapshot.json`, so SSE has a row to animate. Why: #1402.
pub fn build_mission_graph(
    mission_id: &str,
    flows_dir: &std::path::Path,
) -> anyhow::Result<Option<MissionGraph>> {
    let missions = darkmux_crew::loader::load_missions().unwrap_or_default();
    let Some(mission) = missions.into_iter().find(|m: &Mission| m.id == mission_id) else {
        return Ok(None);
    };

    let all_phases = darkmux_crew::loader::load_phases().unwrap_or_default();
    let mut phase_by_id: BTreeMap<String, Phase> = all_phases
        .into_iter()
        .filter(|p| p.mission_id == mission_id)
        .map(|p| (p.id.clone(), p))
        .collect();

    let mut nodes: Vec<GraphNode> = Vec::new();
    let mut edges: Vec<GraphEdge> = Vec::new();
    let mut any_tasks = false;
    // Duplicate `depends_on` entries would repeat edge ids, and React keys must be unique. Why: #1384.
    let mut seen_dep_edges: BTreeSet<String> = BTreeSet::new();

    // Every phase's tasks first: a task may depend on one in an earlier phase. Why: #1384.
    let mut tasks_by_phase: BTreeMap<String, Vec<Task>> = BTreeMap::new();
    let mut steps_by_phase: BTreeMap<String, BTreeMap<String, Step>> = BTreeMap::new();
    let mut all_tasks: Vec<Task> = Vec::new();
    for phase_id in &mission.phase_ids {
        let tasks =
            darkmux_crew::lifecycle::load_tasks_for_phase(mission_id, phase_id).unwrap_or_default();
        let steps: BTreeMap<String, Step> =
            darkmux_crew::lifecycle::load_steps_for_phase(mission_id, phase_id)
                .unwrap_or_default()
                .into_iter()
                .map(|s| (s.id.clone(), s))
                .collect();
        if !tasks.is_empty() {
            any_tasks = true;
        }
        all_tasks.extend(tasks.iter().cloned());
        tasks_by_phase.insert(phase_id.clone(), tasks);
        steps_by_phase.insert(phase_id.clone(), steps);
    }
    let task_depth = layer_tasks_by_depth(&all_tasks);
    let all_task_ids: std::collections::HashSet<String> =
        all_tasks.iter().map(|t| t.id.clone()).collect();

    let all_step_ids: BTreeSet<String> =
        all_tasks.iter().flat_map(|t| t.step_ids.iter().cloned()).collect();
    let step_finals = backfill_step_finals(flows_dir, &all_step_ids, &mission.id, mission.created_ts);

    for (phase_index, phase_id) in mission.phase_ids.iter().enumerate() {
        let Some(phase) = phase_by_id.remove(phase_id) else {
            continue;
        };
        let tasks = tasks_by_phase.remove(phase_id).unwrap_or_default();
        let steps = steps_by_phase.remove(phase_id).unwrap_or_default();

        // Task nodes first, so the phase's display status rolls up from them. Why: #1472.
        let mut task_statuses: Vec<TaskDisplayStatus> = Vec::new();
        let mut task_completed_ts: Vec<Option<u64>> = Vec::new();
        let mut task_nodes: Vec<GraphNode> = Vec::new();

        for task in &tasks {
            edges.push(GraphEdge {
                id: format!("contains:{}:{}", phase.id, task.id),
                source: phase.id.clone(),
                target: task.id.clone(),
                kind: EdgeKind::Contains,
            });

            // A missing step file counts as `(Planned, None)`, so a task cannot read complete early. Why: #2343.
            let step_signals: Vec<(NodeStatus, Option<u64>)> = task
                .step_ids
                .iter()
                .map(|sid| {
                    steps
                        .get(sid)
                        .map(|s| (s.status, s.started_ts))
                        .unwrap_or((NodeStatus::Planned, None))
                })
                .collect();
            let status = derive_task_status(&step_signals);
            let persisted: Vec<&Step> =
                task.step_ids.iter().filter_map(|sid| steps.get(sid)).collect();
            let started_ts = persisted.iter().filter_map(|s| s.started_ts).min();
            let completed_ts = if status == TaskDisplayStatus::Complete {
                persisted.iter().filter_map(|s| s.completed_ts).max()
            } else {
                None
            };
            task_statuses.push(status);
            task_completed_ts.push(completed_ts);

            let step_rows: Vec<StepRow> = task
                .step_ids
                .iter()
                .map(|step_id| {
                    // Only a started step gets backfilled totals: a literal step id repeats across missions. Why: #1488.
                    let started = steps.get(step_id).is_some_and(|s| s.started_ts.is_some());
                    let (tokens_final, tokens_utility, turns_final) =
                        gate_finals_by_started(started, step_finals.get(step_id));
                    match steps.get(step_id) {
                        Some(step) => StepRow {
                            id: step.id.clone(),
                            label: resolve_step_label(&step.kind, &step.id),
                            kind: step.kind.clone(),
                            status: step.status,
                            waiting: step_waiting(step.status, step.started_ts),
                            started_ts: step.started_ts,
                            completed_ts: step.completed_ts,
                            tokens_final,
                            tokens_utility,
                            turns_final,
                            model: step_model_from_config(&step.config),
                            error: step_error_cause(step),
                            abandoned_reason: abandoned_reason_of(true, [step]),
                        },
                        None => {
                            let kind = kind_from_config_snapshot(mission_id, &task.id, step_id)
                                .unwrap_or_default();
                            StepRow {
                                id: step_id.clone(),
                                label: resolve_step_label(&kind, step_id),
                                kind,
                                status: NodeStatus::Planned,
                                waiting: false,
                                started_ts: None,
                                completed_ts: None,
                                tokens_final,
                                tokens_utility,
                                turns_final,
                                // The model resolves at launch; a synthesized step's null config names none. Why: #1481.
                                model: None,
                                error: None,
                                abandoned_reason: None,
                            }
                        }
                    }
                })
                .collect();

            task_nodes.push(GraphNode {
                id: task.id.clone(),
                label: task.display_name.clone().unwrap_or_else(|| task.id.clone()),
                kind: NodeKind::Task,
                status: GraphNodeStatus::Task(status),
                parent_id: Some(phase.id.clone()),
                started_ts,
                completed_ts,
                depth: *task_depth.get(&task.id).unwrap_or(&0),
                description: description_or_none(&task.description),
                steps: (!step_rows.is_empty()).then_some(step_rows),
                // A task is one unit of work: no mix to name. Why: #2406.
                status_note: None,
                abandoned_reason: abandoned_reason_of(status == TaskDisplayStatus::Abandoned, persisted.iter().copied()),
            });

            for dep_task_id in &task.depends_on {
                // Why: #3074.
                if !all_task_ids.contains(dep_task_id) {
                    continue;
                }
                let edge_id = format!("depends_on:{dep_task_id}:{}", task.id);
                if !seen_dep_edges.insert(edge_id.clone()) {
                    continue;
                }
                edges.push(GraphEdge {
                    id: edge_id,
                    source: dep_task_id.clone(),
                    target: task.id.clone(),
                    kind: EdgeKind::DependsOn,
                });
            }
        }

        // Why: #1472, #2406.
        let (phase_display, phase_counts) = phase_display_status(phase.status, &task_statuses);
        let phase_abandoned_reason = abandoned_reason_of(
            phase_display == PhaseDisplayStatus::Abandoned,
            tasks.iter().flat_map(|t| t.step_ids.iter().filter_map(|sid| steps.get(sid))),
        );
        // A derived terminal phase gets its tasks' latest `completed_ts` when none is persisted; never invented.
        // Why: #1472, #2406.
        let phase_completed_ts = phase.completed_ts.or_else(|| {
            if matches!(phase_display, PhaseDisplayStatus::Complete | PhaseDisplayStatus::Degraded) {
                task_completed_ts.iter().flatten().copied().max()
            } else {
                None
            }
        });

        nodes.push(GraphNode {
            id: phase.id.clone(),
            label: phase.display_name.clone().unwrap_or_else(|| phase.id.clone()),
            kind: NodeKind::Phase,
            status: GraphNodeStatus::Phase(phase_display),
            parent_id: None,
            started_ts: phase.started_ts,
            completed_ts: phase_completed_ts,
            depth: phase_index,
            description: description_or_none(&phase.description),
            steps: None,
            status_note: phase_status_note(phase_display, &phase_counts),
            abandoned_reason: phase_abandoned_reason,
        });
        nodes.extend(task_nodes);
    }

    let legacy = !any_tasks;
    // Empty first: a mission with no phases is also `legacy`, and an empty canvas has nothing to draw. Why: #1384.
    let note = if nodes.is_empty() {
        Some("No phase data recorded for this mission yet.".to_string())
    } else if legacy {
        Some(
            "This mission predates the Task/Step registry (or has no dispatch-bearing steps) — \
             showing phases only."
                .to_string(),
        )
    } else {
        None
    };

    Ok(Some(MissionGraph {
        mission_id: mission.id.clone(),
        mission_status: mission.status,
        nodes,
        edges,
        legacy,
        note,
        generated_at_ms: current_millis(),
    }))
}

/// An errored step stores its message in `output`. Why: #3038.
fn step_error_cause(step: &Step) -> Option<String> {
    let message = step.output.as_deref().filter(|_| step.status == NodeStatus::Error)?;
    let cause = darkmux_flow::payload::StepErrorPayload::from_message(message).cause;
    (!cause.is_empty()).then_some(cause)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, deps: &[&str], step_ids: &[&str]) -> Task {
        Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: id.to_string(),
            phase_id: "p1".to_string(),
            description: format!("task {id}"),
            display_name: None,
            step_ids: step_ids.iter().map(|s| s.to_string()).collect(),
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        }
    }

    // ─── flow-record backfill (#1432) ───────────────────────────────────────

    fn ids(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn usage_rec(total: u64, extra: serde_json::Value) -> serde_json::Value {
        let mut rec = serde_json::json!({
            "action": "telemetry.tokens", "category": "telemetry", "source": "tokens",
            "payload": { "call_kind": "turn", "token_source": "provider", "total_tokens": total }
        });
        for (k, v) in extra.as_object().unwrap() {
            if k == "payload" {
                rec["payload"].as_object_mut().unwrap().extend(v.as_object().unwrap().clone());
            } else {
                rec[k.as_str()] = v.clone();
            }
        }
        rec
    }

    #[test]
    fn fold_finals_usage_record_folds_the_steps_tokens_and_a_terminals_total_is_never_read() {
        let step_ids = ids(&["example-judge-step"]);
        let recs = vec![
            usage_rec(4200, serde_json::json!({ "payload": { "step_id": "example-judge-step" } })),
            // Neither a `step result` nor a terminal states tokens that count.
            serde_json::json!({ "action": "step.result",
                                "payload": { "kind": "k", "step_id": "example-judge-step", "total_tokens": 99 } }),
            serde_json::json!({ "action": "dispatch.complete", "handle": "example-judge-step",
                                "payload": { "total_tokens": 77 } }),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!(out["example-judge-step"].tokens, Some(4200));
        assert_eq!(out["example-judge-step"].turns, None);
    }

    #[test]
    fn fold_finals_names_the_utility_share_of_a_steps_total() {
        let step_ids = ids(&["s1"]);
        let recs = vec![
            usage_rec(100, serde_json::json!({ "payload": { "step_id": "s1" } })),
            usage_rec(30, serde_json::json!({ "payload": { "step_id": "s1", "call_kind": "compaction", "purpose": "utility" } })),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!((out["s1"].tokens, out["s1"].utility), (Some(130), Some(30)), "{out:?}");
    }

    #[test]
    fn fold_finals_a_countless_usage_record_leaves_tokens_unmeasured() {
        let step_ids = ids(&["s1"]);
        let rec = serde_json::json!({
            "action": "telemetry.tokens", "category": "telemetry", "source": "tokens",
            "payload": { "step_id": "s1", "token_source": "absent", "call_kind": "turn" }
        });
        let out = fold_step_finals(vec![rec], &step_ids, "m-this");
        assert_eq!(out["s1"].tokens, None, "{out:?}");
    }

    /// An entry with a zeroed field would read as measured as zero. Why: #1877.
    #[test]
    fn fold_finals_ignores_the_step_timing_action_entirely() {
        let step_ids = ids(&["s1"]);
        let rec = serde_json::json!({
            "action": "step.timing",
            "mission_id": "m-this",
            "payload": { "step_id": "s1", "kind": "procedural.shell", "wall_ms": 42 }
        });
        let out = fold_step_finals(vec![rec], &step_ids, "m-this");
        assert!(
            out.is_empty(),
            "a step.timing record must not be folded into a (wrongly zeroed) entry: {out:?}"
        );
    }

    #[test]
    fn fold_finals_step_timing_record_does_not_disturb_a_sibling_step_result_record() {
        let step_ids = ids(&["s1"]);
        let recs = vec![
            usage_rec(4200, serde_json::json!({ "mission_id": "m-this", "payload": { "step_id": "s1" } })),
            serde_json::json!({
                "action": "step.timing",
                "mission_id": "m-this",
                "payload": { "step_id": "s1", "kind": "procedural.shell", "wall_ms": 42 }
            }),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!(
            out["s1"].tokens,
            Some(4200),
            "the usage record's folded tokens must survive the sibling step-timing \
             record unchanged: {out:?}"
        );
    }

    #[test]
    fn fold_finals_sums_a_steps_turns_across_its_executions() {
        // A step holds one execution per item (`dispatch.map`) or per attempt; each terminal
        // states its own turns, so the step's are their total (3 + 4), not the largest.
        let step_ids = ids(&["s1"]);
        let complete = |turns: u64| {
            serde_json::json!({
                "action": "dispatch.complete",
                "mission_id": "m-this",
                "handle": "s1",
                "payload": { "total_turns": turns }
            })
        };
        let out = fold_step_finals(vec![complete(3), complete(4)], &step_ids, "m-this");
        assert_eq!(out["s1"].turns, Some(7), "{out:?}");
    }

    #[test]
    fn fold_finals_reads_a_single_shot_steps_turns_from_its_only_terminal() {
        // A single-shot step writes no `dispatch.turn` records: this terminal is the only place
        // its one turn is stated.
        let step_ids = ids(&["s1"]);
        let recs = vec![serde_json::json!({
            "action": "dispatch.complete",
            "mission_id": "m-this",
            "handle": "s1",
            "payload": { "total_turns": 1, "total_tokens": 10 }
        })];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!(out["s1"].turns, Some(1), "{out:?}");
    }

    #[test]
    fn fold_finals_a_retried_step_counts_both_attempts_in_tokens_and_turns() {
        // A retry is a new execution with its own terminal (a failed attempt writes a
        // `dispatch.error`), and nothing discards the first: 2 + 3 turns, 100 + 150 tokens.
        let step_ids = ids(&["s1"]);
        let recs = vec![
            serde_json::json!({ "action": "dispatch.error", "handle": "s1", "mission_id": "m-this",
                                "payload": { "total_turns": 2 } }),
            usage_rec(100, serde_json::json!({ "handle": "s1", "mission_id": "m-this" })),
            serde_json::json!({ "action": "dispatch.complete", "handle": "s1", "mission_id": "m-this",
                                "payload": { "total_turns": 3 } }),
            usage_rec(150, serde_json::json!({ "handle": "s1", "mission_id": "m-this" })),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!(out["s1"].turns, Some(5), "{out:?}");
        assert_eq!(out["s1"].tokens, Some(250), "{out:?}");
    }

    #[test]
    fn fold_finals_a_map_step_counts_its_items_once_beside_its_step_results() {
        // A `dispatch.map` step's aggregate `step result` already sums its items: only the usage records count tokens,
        // and only the terminals count turns.
        let step_ids = ids(&["s1"]);
        let mut recs = Vec::new();
        for (i, t) in [10u64, 20, 30].into_iter().enumerate() {
            recs.push(serde_json::json!({ "action": "dispatch.complete", "handle": "s1", "mission_id": "m-this",
                                          "payload": { "item_index": i, "total_turns": 1, "total_tokens": t } }));
            recs.push(usage_rec(t, serde_json::json!({ "handle": "s1", "mission_id": "m-this", "payload": { "call_kind": "map_item", "index": i } })));
            recs.push(serde_json::json!({ "action": "step.result", "handle": "s1", "mission_id": "m-this",
                                          "payload": { "kind": "dispatch.map", "step_id": "s1", "item_index": i, "total_tokens": t } }));
        }
        recs.push(serde_json::json!({ "action": "step.result", "handle": "s1", "mission_id": "m-this",
                                      "payload": { "kind": "dispatch.map", "step_id": "s1", "items_in": 3, "total_tokens": 60 } }));
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!(out["s1"].tokens, Some(60), "{out:?}");
        assert_eq!(out["s1"].turns, Some(3), "{out:?}");
    }

    #[test]
    fn fold_finals_rejects_a_record_stamped_with_a_foreign_mission_id() {
        // All three keys: the gate fires before any key matching. Why: #1641.
        let step_ids = ids(&["example-judge-step"]);
        let foreign = |extra: serde_json::Value| {
            let mut rec = serde_json::json!({
                "action": "step.result",
                "mission_id": "m-other",
                "payload": { "kind": "k", "total_tokens": 4200 }
            });
            rec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            rec
        };
        let recs = vec![
            foreign(serde_json::json!({ "payload": { "kind": "k", "step_id": "example-judge-step", "total_tokens": 4200 } })),
            foreign(serde_json::json!({ "session_id": "step-example-judge-step" })),
            foreign(serde_json::json!({ "handle": "example-judge-step" })),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert!(
            out.is_empty(),
            "a foreign-stamped record matched into this mission's fold: {out:?}"
        );
    }

    #[test]
    fn fold_finals_matching_and_legacy_unstamped_records_still_fold() {
        // Both allow paths: this mission's id, and a legacy record with none. Why: #1641.
        let step_ids = ids(&["s1", "s2"]);
        let recs = vec![
            usage_rec(100, serde_json::json!({ "mission_id": "m-this", "payload": { "step_id": "s1" } })),
            usage_rec(200, serde_json::json!({ "payload": { "step_id": "s2" } })),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!(out["s1"].tokens, Some(100), "own-stamped record must fold");
        assert_eq!(out["s2"].tokens, Some(200), "legacy unstamped record must fold");
    }

    #[test]
    fn fold_finals_dispatch_complete_folds_tokens_turns_via_session_id() {
        // Correlation key 2: the step session `<mission>.step.<id>`.
        let step_ids = ids(&["s1"]);
        let recs = vec![
            serde_json::json!({ "action": "dispatch.complete", "session_id": "m-this.step.s1", "payload": { "total_turns": 9 } }),
            usage_rec(15200, serde_json::json!({ "session_id": "m-this.step.s1" })),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!(out["s1"].tokens, Some(15200));
        assert_eq!(out["s1"].turns, Some(9));
    }

    /// The session is the only key for a `dispatch complete`: no `step_id`, and its `handle` is the role.
    #[test]
    fn fold_finals_dispatch_complete_folds_via_the_step_session() {
        let step_ids = ids(&["s1"]);
        let mission = "twin-mission-1757-abc123";
        let current = darkmux_types::session_id::SessionId::step(
            darkmux_types::session_id::RunId::mission(mission).unwrap(),
            "s1",
        )
        .wire();
        let recs = |session: &str| vec![
            serde_json::json!({ "action": "dispatch.complete", "session_id": session, "mission_id": mission,
                                "payload": { "total_turns": 9 } }),
            usage_rec(15200, serde_json::json!({ "session_id": session, "mission_id": mission })),
        ];
        let out = fold_step_finals(recs(&current), &step_ids, mission);
        assert_eq!(out["s1"].tokens, Some(15200));
        assert_eq!(out["s1"].turns, Some(9));
        let old = fold_step_finals(recs("step-s1-twin-mission-1757-abc123"), &step_ids, mission);
        assert!(old.get("s1").is_none_or(|f| f.tokens.is_none()), "a pre-5.0 step session names no step");
    }

    /// Why: #1918.
    #[test]
    fn stamp_session_steps_names_the_step_a_session_meant() {
        let mut recs = vec![
            serde_json::json!({ "session_id": "step-judge-1", "mission_id": "m1", "payload": {} }),
            serde_json::json!({ "session_id": "step-verify-1-m1", "mission_id": "m1" }),
            serde_json::json!({ "session_id": "m1.step.s1", "mission_id": "m1", "payload": { "total_tokens": 3 } }),
            serde_json::json!({ "session_id": "step-a", "mission_id": "m1", "payload": { "kind": "k", "step_id": "kept" } }),
            serde_json::json!({ "session_id": "mission-other.step.s1", "mission_id": "m1" }),
            serde_json::json!({ "session_id": "task-t1", "mission_id": "m1" }),
            serde_json::json!({ "session_id": "step-s1", "mission_id": "m1", "payload": "not an object" }),
        ];
        stamp_session_steps(&mut recs, "m1");
        let step = |i: usize| recs[i].pointer("/payload/step_id").and_then(|v| v.as_str()).map(str::to_string);
        assert_eq!(step(0), None, "a pre-5.0 step session names no step");
        assert_eq!(step(1), None, "nor does its run-scoped spelling");
        assert_eq!(step(2).as_deref(), Some("s1"));
        assert_eq!(recs[2]["payload"]["total_tokens"], 3, "the rest of the payload is kept");
        assert_eq!(step(3).as_deref(), Some("kept"), "a producer's own step_id is never replaced");
        assert_eq!(step(4), None, "another run's step session names no step of this mission");
        assert_eq!(step(5), None, "a task session names no step");
        assert_eq!(recs[6]["payload"], "not an object", "a payload that is not an object is left alone");
    }

    #[test]
    fn fold_finals_scoped_peel_never_invents_a_foreign_step() {
        let step_ids = ids(&["s1"]);
        let recs = vec![
            // Another mission's scoped session for the same step id. Why: #1918.
            serde_json::json!({
                "action": "dispatch.complete",
                "session_id": "step-s1-mission-other",
                "mission_id": "mission-other",
                "payload": { "total_tokens": 99999, "total_turns": 42 }
            }),
            // Another mission's step session in the 4.0 grammar, on a
            // record that names no mission: its run is not this mission.
            serde_json::json!({
                "action": "dispatch.complete",
                "session_id": "mission-other.step.s1",
                "payload": { "total_tokens": 777, "total_turns": 7 }
            }),
            // A scoped session for a step this mission does not own.
            serde_json::json!({
                "action": "dispatch.complete",
                "session_id": "step-s-nope-m-this",
                "mission_id": "m-this",
                "payload": { "total_tokens": 5, "total_turns": 1 }
            }),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert!(!out.contains_key("s1"), "no foreign totals may reach s1, got {out:#?}");
    }

    #[test]
    fn fold_finals_handle_key_sums_tokens_and_turns_across_records() {
        // Correlation key 3 (handle == step id). Each complete is one execution's own counts,
        // so both figures add.
        let step_ids = ids(&["s1"]);
        let recs = vec![
            serde_json::json!({ "action": "dispatch.complete", "handle": "s1", "payload": { "total_turns": 2 } }),
            usage_rec(100, serde_json::json!({ "handle": "s1" })),
            serde_json::json!({ "action": "dispatch.complete", "handle": "s1", "payload": { "total_turns": 5 } }),
            usage_rec(900, serde_json::json!({ "handle": "s1" })),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert_eq!(out["s1"].tokens, Some(1000), "100 + 900: one term per usage record");
        assert_eq!(out["s1"].turns, Some(7), "2 + 5: one term per execution");
    }

    #[test]
    fn fold_finals_an_endpoint_bearing_usage_record_folds_its_total() {
        let step_ids = ids(&["s1"]);
        let rec = usage_rec(50, serde_json::json!({ "payload": { "step_id": "s1", "endpoint": "https://api.example/v1" } }));
        let out = fold_step_finals(vec![rec], &step_ids, "m-this");
        assert_eq!(out["s1"].tokens, Some(50));
    }

    #[test]
    fn fold_finals_ignores_foreign_steps_and_turn_heartbeats() {
        let step_ids = ids(&["mine"]);
        let recs = vec![
            // Foreign step — not in this mission's set.
            serde_json::json!({ "action": "step.result",
                                "payload": { "kind": "k", "step_id": "someone-else", "total_tokens": 999 } }),
            // A per-turn heartbeat folds nothing.
            serde_json::json!({ "action": "dispatch.turn", "handle": "mine" }),
        ];
        let out = fold_step_finals(recs, &step_ids, "m-this");
        assert!(!out.contains_key("mine"), "no usage record -> no entry (honest absent)");
        assert!(!out.contains_key("someone-else"));
    }

    #[test]
    fn fold_finals_nonterminal_matched_record_folds_nothing() {
        let step_ids = ids(&["s1"]);
        let rec = serde_json::json!({
            "action": "dispatch.start", "handle": "s1",
            "payload": { "kind": "k", "step_id": "s1", "endpoint": "azure:example.azure.com/gpt" }
        });
        let out = fold_step_finals(vec![rec], &step_ids, "m-this");
        assert!(!out.contains_key("s1"), "a start folds no entry: {out:?}");
    }

    #[test]
    fn fold_finals_colon_era_session_ids_do_not_fold() {
        let step_ids = ids(&["s1"]);
        let rec = serde_json::json!({
            "action": "dispatch.complete",
            "session_id": "step:s1",
            "payload": { "total_tokens": 500, "total_turns": 3 }
        });
        let out = fold_step_finals(vec![rec], &step_ids, "m-this");
        assert!(!out.contains_key("s1"), "colon-era session id must not correlate");
    }

    // ─── A step not started shows no tokens from another mission's same-named step. Why: #1488. ───

    #[test]
    fn gate_finals_by_started_blanks_a_planned_steps_collided_total() {
        // Another mission's total found under this step's literal id; the step never started.
        let collided = StepFinals { tokens: Some(46_832), utility: Some(10), turns: Some(12) };
        let (tokens, utility, turns) = gate_finals_by_started(false, Some(&collided));
        assert_eq!(utility, None);
        assert_eq!(tokens, None, "a not-started step must never show a collided total");
        assert_eq!(turns, None);
    }

    #[test]
    fn gate_finals_by_started_keeps_a_started_steps_real_total() {
        let real = StepFinals { tokens: Some(133_785), utility: Some(785), turns: Some(9) };
        let (tokens, utility, turns) = gate_finals_by_started(true, Some(&real));
        assert_eq!(utility, Some(785));
        assert_eq!(tokens, Some(133_785), "a genuinely started step keeps its real total");
        assert_eq!(turns, Some(9));
    }

    #[test]
    fn gate_finals_by_started_started_with_no_fold_is_honest_absent() {
        // Started, but the backfill found nothing for it (mixed-era or
        // truly never-dispatched) — absent, not a manufactured zero.
        let (tokens, _utility, turns) = gate_finals_by_started(true, None);
        assert_eq!(tokens, None);
        assert_eq!(turns, None);
    }

    // ─── bounded backfill scan (#1459) ─────────────────────────────────────

    fn write_day_file(dir: &std::path::Path, stem: &str, lines: &[serde_json::Value]) {
        let body: String =
            lines.iter().map(|v| format!("{}\n", serde_json::to_string(v).unwrap())).collect();
        std::fs::write(dir.join(format!("{stem}.jsonl")), body).unwrap();
    }

    fn step_usage(step: &str, tokens: u64) -> serde_json::Value {
        usage_rec(tokens, serde_json::json!({ "handle": step }))
    }

    #[test]
    fn backfill_ignores_day_files_outside_the_mission_window() {
        let tmp = tempfile::TempDir::new().unwrap();
        let step_ids = ids(&["s1"]);
        // Mission created on 2026-07-17; margin admits 2026-07-16.
        let created_ts = (darkmux_flow::days_from_civil(2026, 7, 17) * 86400) as u64;
        // OUT of window: a matching record that must NOT fold.
        write_day_file(tmp.path(), "2020-01-01", &[step_usage("s1", 999_999)]);
        // Margin day (created minus one): folds.
        write_day_file(tmp.path(), "2026-07-16", &[step_usage("s1", 100)]);
        // Mission-lifetime day: folds (a second execution's terminal adds).
        write_day_file(tmp.path(), "2026-07-18", &[step_usage("s1", 200)]);
        let out = backfill_step_finals(tmp.path(), &step_ids, "m-this", created_ts);
        assert_eq!(
            out["s1"].tokens,
            Some(300),
            "only in-window files fold — the 2020 file's 999999 must never be read"
        );
    }

    #[test]
    fn backfill_caps_total_records_parsed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let step_ids = ids(&["s1"]);
        let created_ts = (darkmux_flow::days_from_civil(2026, 7, 17) * 86400) as u64;
        // Three finalized records, ascending; a cap of 1 keeps only the first.
        write_day_file(
            tmp.path(),
            "2026-07-17",
            &[step_usage("s1", 100), step_usage("s1", 900), step_usage("s1", 950)],
        );
        let out = backfill_step_finals_bounded(tmp.path(), &step_ids, "m-this", created_ts, 1);
        assert_eq!(out["s1"].tokens, Some(100), "cap stops parsing after the first record");
        // The production cap folds all three.
        let out_full = backfill_step_finals(tmp.path(), &step_ids, "m-this", created_ts);
        assert_eq!(out_full["s1"].tokens, Some(1950), "100 + 900 + 950: one term per execution");
    }

    #[test]
    fn backfill_skips_malformed_lines() {
        let tmp = tempfile::TempDir::new().unwrap();
        let step_ids = ids(&["s1"]);
        let created_ts = (darkmux_flow::days_from_civil(2026, 7, 17) * 86400) as u64;
        let good = serde_json::to_string(&step_usage("s1", 4200)).unwrap();
        std::fs::write(
            tmp.path().join("2026-07-17.jsonl"),
            format!("this is not json\n{{\"truncated\": \n{good}\n"),
        )
        .unwrap();
        let out = backfill_step_finals(tmp.path(), &step_ids, "m-this", created_ts);
        assert_eq!(out["s1"].tokens, Some(4200), "malformed lines skip; the good record folds");

        // Why: #3988.
        std::fs::write(tmp.path().join("2026-07-17.jsonl"), [b"\xff\xfe\n", good.to_string().as_bytes()].concat()).unwrap();
        std::fs::create_dir(tmp.path().join("2026-07-18.jsonl")).unwrap();
        let out = backfill_step_finals(tmp.path(), &step_ids, "m-this", created_ts);
        assert_eq!(out["s1"].tokens, Some(4200), "an undecodable line and an unreadable day are skipped");
    }

    #[test]
    fn day_stem_round_trips_through_epoch_days() {
        for stem in ["2020-01-01", "2026-07-17", "1999-12-31", "2026-02-28"] {
            let days = day_stem_to_epoch_days(stem).unwrap();
            assert_eq!(epoch_days_to_stem(days), stem);
        }
        assert!(day_stem_to_epoch_days("not-a-date").is_none());
        assert!(day_stem_to_epoch_days("2026-13-01").is_none());
        assert!(day_stem_to_epoch_days("20260717").is_none());
    }

    // ─── layer_tasks_by_depth ──────────────────────────────────────────

    #[test]
    fn layer_tasks_linear_chain_increases_depth() {
        let tasks = vec![task("a", &[], &[]), task("b", &["a"], &[]), task("c", &["b"], &[])];
        let depths = layer_tasks_by_depth(&tasks);
        assert_eq!(depths["a"], 0);
        assert_eq!(depths["b"], 1);
        assert_eq!(depths["c"], 2);
    }

    #[test]
    fn layer_tasks_diamond_converges_at_max_plus_one() {
        // a -> b, a -> c, {b, c} -> d
        let tasks = vec![
            task("a", &[], &[]),
            task("b", &["a"], &[]),
            task("c", &["a"], &[]),
            task("d", &["b", "c"], &[]),
        ];
        let depths = layer_tasks_by_depth(&tasks);
        assert_eq!(depths["a"], 0);
        assert_eq!(depths["b"], 1);
        assert_eq!(depths["c"], 1);
        assert_eq!(depths["d"], 2);
    }

    #[test]
    fn layer_tasks_disconnected_node_is_depth_zero() {
        let tasks = vec![task("a", &[], &[]), task("lonely", &[], &[])];
        let depths = layer_tasks_by_depth(&tasks);
        assert_eq!(depths["lonely"], 0);
    }

    #[test]
    fn layer_tasks_dangling_dependency_does_not_panic() {
        let tasks = vec![task("a", &["ghost"], &[])];
        let depths = layer_tasks_by_depth(&tasks);
        assert_eq!(depths["a"], 0);
    }

    #[test]
    fn layer_tasks_cycle_falls_back_to_zero_without_hanging() {
        // a -> b -> a (a real scheduler would reject this at load time via
        // `scheduler::detect_cycles`; this function must still terminate).
        let tasks = vec![task("a", &["b"], &[]), task("b", &["a"], &[])];
        let depths = layer_tasks_by_depth(&tasks);
        assert_eq!(depths["a"], 0);
        assert_eq!(depths["b"], 0);
    }

    // ─── derive_task_status ────────────────────────────────────────────

    #[test]
    fn step_waiting_is_admitted_and_not_dispatching() {
        assert!(step_waiting(NodeStatus::Running, None));
        assert!(!step_waiting(NodeStatus::Running, Some(1)));
        for status in [NodeStatus::Planned, NodeStatus::Complete, NodeStatus::Error, NodeStatus::Abandoned, NodeStatus::Unknown] {
            assert!(!step_waiting(status, None), "{status:?}");
        }
    }

    #[test]
    fn derive_task_status_error_wins_over_everything() {
        assert_eq!(
            derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Error, None)]),
            TaskDisplayStatus::Error
        );
    }

    #[test]
    fn derive_task_status_running_when_genuinely_dispatching() {
        // Why: #2343.
        assert_eq!(
            derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Running, Some(100))]),
            TaskDisplayStatus::Running
        );
    }

    #[test]
    fn derive_task_status_waiting_when_admitted_but_not_yet_dispatched() {
        // Admitted, not started: the task must not read `Running`. Why: #2343.
        assert_eq!(
            derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Running, None)]),
            TaskDisplayStatus::Waiting,
            "admitted but not dispatched is Waiting, not Running"
        );
    }

    #[test]
    fn derive_task_status_abandoned_outranks_an_admitted_step() {
        // `Abandoned` outranks an admitted sibling; this pins the derivation, not its reachability. Why: #2343.
        assert_eq!(
            derive_task_status(&[(NodeStatus::Abandoned, None), (NodeStatus::Running, None)]),
            TaskDisplayStatus::Abandoned,
            "a terminal step outranks an admitted-but-queued sibling"
        );
    }

    #[test]
    fn derive_task_status_complete_when_all_complete() {
        assert_eq!(
            derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Complete, None)]),
            TaskDisplayStatus::Complete
        );
    }

    #[test]
    fn derive_task_status_planned_with_no_steps() {
        assert_eq!(derive_task_status(&[]), TaskDisplayStatus::Planned);
    }

    #[test]
    fn derive_task_status_planned_when_nothing_has_happened_at_all() {
        // Nothing admitted and nothing done, unlike the `Waiting` case below.
        assert_eq!(
            derive_task_status(&[(NodeStatus::Planned, None), (NodeStatus::Planned, None)]),
            TaskDisplayStatus::Planned
        );
    }

    #[test]
    fn derive_task_status_waiting_when_mixed_planned_and_complete() {
        // A complete step and one not yet persisted: progress made, so `Waiting`. Why: #2343.
        assert_eq!(
            derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Planned, None)]),
            TaskDisplayStatus::Waiting
        );
    }

    // ─── phase_task_rollup, every combination (#2406, #2343) ───────────────

    #[test]
    fn phase_task_rollup_table_every_combination() {
        use TaskDisplayStatus::*;
        // (task statuses, phase status, counts as [complete, errored, running, waiting, planned, abandoned], name);
        // the counts are what the badge renders.
        let cases: Vec<(Vec<TaskDisplayStatus>, PhaseDisplayStatus, [usize; 6], &str)> = vec![
            // no tasks at all
            (vec![], PhaseDisplayStatus::Planned, [0, 0, 0, 0, 0, 0], "no tasks"),
            // nothing has started
            (vec![Planned], PhaseDisplayStatus::Planned, [0, 0, 0, 0, 1, 0], "single planned"),
            (vec![Planned, Planned], PhaseDisplayStatus::Planned, [0, 0, 0, 0, 2, 0], "all planned"),
            // genuinely live: something running, nothing terminal yet
            (vec![Running], PhaseDisplayStatus::Running, [0, 0, 1, 0, 0, 0], "single running"),
            (vec![Running, Planned], PhaseDisplayStatus::Running, [0, 0, 1, 0, 1, 0], "running + planned, nothing terminal yet"),
            // live: terminal work beside running work. Why: #2406.
            (vec![Complete, Running], PhaseDisplayStatus::Running, [1, 0, 1, 0, 0, 0], "complete + running"),
            (vec![Complete, Error, Running], PhaseDisplayStatus::Running, [1, 1, 1, 0, 0, 0], "complete + error + running, THE #2406 shape"),
            (vec![Error, Running], PhaseDisplayStatus::Running, [0, 1, 1, 0, 0, 0], "errored + running, nothing complete — a genuinely running task still reads the phase Running"),
            (vec![Abandoned, Running], PhaseDisplayStatus::Running, [0, 0, 1, 0, 0, 1], "abandoned + running, nothing complete"),
            // ── Planned beside a terminal sibling, nothing running: `Waiting`. Why: #2343.
            (vec![Complete, Planned], PhaseDisplayStatus::Waiting, [1, 0, 0, 0, 1, 0], "complete + queued (not started yet, nothing genuinely running) — Waiting, not Running (#2343)"),
            (vec![Error, Planned], PhaseDisplayStatus::Waiting, [0, 1, 0, 0, 1, 0], "errored + queued, nothing complete, nothing genuinely running — Waiting, not Running (#2343)"),
            (vec![Abandoned, Planned], PhaseDisplayStatus::Waiting, [0, 0, 0, 0, 1, 1], "abandoned + queued, nothing genuinely running — Waiting, not Running (#2343)"),
            // ── A waiting task makes the phase `Waiting`, unless another is genuinely running. Why: #2343.
            (vec![Waiting], PhaseDisplayStatus::Waiting, [0, 0, 0, 1, 0, 0], "single waiting task"),
            (vec![Waiting, Waiting], PhaseDisplayStatus::Waiting, [0, 0, 0, 2, 0, 0], "all waiting"),
            (vec![Waiting, Complete], PhaseDisplayStatus::Waiting, [1, 0, 0, 1, 0, 0], "waiting + complete, nothing genuinely running"),
            (vec![Waiting, Error], PhaseDisplayStatus::Waiting, [0, 1, 0, 1, 0, 0], "waiting + errored — the phase is not over, a task is still waiting"),
            (vec![Waiting, Running], PhaseDisplayStatus::Running, [0, 0, 1, 1, 0, 0], "waiting + genuinely running — running wins, real work IS in flight"),
            // all terminal, all complete
            (vec![Complete], PhaseDisplayStatus::Complete, [1, 0, 0, 0, 0, 0], "single complete"),
            (vec![Complete, Complete], PhaseDisplayStatus::Complete, [2, 0, 0, 0, 0, 0], "all complete"),
            // all terminal, nothing complete
            (vec![Error], PhaseDisplayStatus::Error, [0, 1, 0, 0, 0, 0], "single error, nothing complete"),
            (vec![Error, Error], PhaseDisplayStatus::Error, [0, 2, 0, 0, 0, 0], "all errored"),
            (vec![Error, Abandoned], PhaseDisplayStatus::Error, [0, 1, 0, 0, 0, 1], "errored + abandoned, nothing complete"),
            (vec![Abandoned], PhaseDisplayStatus::Abandoned, [0, 0, 0, 0, 0, 1], "single abandoned, nothing complete, nothing errored"),
            (vec![Abandoned, Abandoned], PhaseDisplayStatus::Abandoned, [0, 0, 0, 0, 0, 2], "all abandoned"),
            // ── #2406's fix: all terminal, SOME complete + SOME error/abandoned ──
            (vec![Complete, Error], PhaseDisplayStatus::Degraded, [1, 1, 0, 0, 0, 0], "complete + error (THE #2406 bug shape, terminal)"),
            (vec![Complete, Abandoned], PhaseDisplayStatus::Degraded, [1, 0, 0, 0, 0, 1], "complete + abandoned, terminal"),
            (
                vec![Complete, Complete, Error, Abandoned],
                PhaseDisplayStatus::Degraded,
                [2, 1, 0, 0, 0, 1],
                "complete + error + abandoned, all mixed, terminal",
            ),
        ];
        for (statuses, expected, expected_counts, name) in cases {
            let (status, counts) = phase_task_rollup(&statuses);
            assert_eq!(status, expected, "case `{name}`: statuses {statuses:?}");
            let [complete, errored, running, waiting, planned, abandoned] = expected_counts;
            assert_eq!(
                counts,
                PhaseTaskCounts { complete, errored, running, waiting, planned, abandoned },
                "case `{name}`: counts for {statuses:?}"
            );
        }
    }

    #[test]
    fn phase_task_rollup_the_2406_scenario_produces_the_named_counts() {
        // (#2406) The issue's own numbers, verbatim: 7 complete, 1 errored,
        // 4 running.
        let mut statuses = vec![TaskDisplayStatus::Complete; 7];
        statuses.push(TaskDisplayStatus::Error);
        statuses.extend([TaskDisplayStatus::Running; 4]);
        let (status, counts) = phase_task_rollup(&statuses);
        assert_eq!(status, PhaseDisplayStatus::Running, "the phase is not over");
        assert_eq!(
            counts,
            PhaseTaskCounts { complete: 7, errored: 1, running: 4, waiting: 0, planned: 0, abandoned: 0 }
        );
        assert_eq!(
            phase_status_note(status, &counts).as_deref(),
            Some("7 complete · 1 errored · 4 running"),
            "the badge sub/tooltip carries the counts, in this order"
        );
    }

    #[test]
    fn phase_status_note_is_none_for_a_uniform_terminal_or_planned_phase() {
        // Only mixed statuses get a note; a uniform one would restate its word. Why: #2406.
        let counts = PhaseTaskCounts { complete: 3, errored: 0, running: 0, waiting: 0, planned: 0, abandoned: 0 };
        assert_eq!(phase_status_note(PhaseDisplayStatus::Complete, &counts), None);
        assert_eq!(phase_status_note(PhaseDisplayStatus::Error, &counts), None);
        assert_eq!(phase_status_note(PhaseDisplayStatus::Abandoned, &counts), None);
        assert_eq!(phase_status_note(PhaseDisplayStatus::Planned, &counts), None);
    }

    #[test]
    fn phase_status_note_covers_waiting_too() {
        // `Waiting` is mixed too: a bare chip would not say what it waits on. Why: #2343.
        let counts = PhaseTaskCounts { complete: 1, errored: 0, running: 0, waiting: 2, planned: 0, abandoned: 0 };
        assert_eq!(
            phase_status_note(PhaseDisplayStatus::Waiting, &counts).as_deref(),
            Some("1 complete · 2 waiting")
        );
    }

    // ─── phase_display_status (#1472, revised #2406, extended #2343) ────

    #[test]
    fn phase_display_all_tasks_complete_derives_complete_over_persisted_running() {
        // Mid-run, the tasks are complete while the persisted phase is still `Running`. Why: #1472.
        assert_eq!(
            phase_display_status(
                PhaseStatus::Running,
                &[TaskDisplayStatus::Complete, TaskDisplayStatus::Complete, TaskDisplayStatus::Complete]
            )
            .0,
            PhaseDisplayStatus::Complete
        );
    }

    #[test]
    fn phase_display_any_task_running_derives_running() {
        assert_eq!(
            phase_display_status(
                PhaseStatus::Running,
                &[TaskDisplayStatus::Complete, TaskDisplayStatus::Running]
            )
            .0,
            PhaseDisplayStatus::Running
        );
    }

    #[test]
    fn phase_display_mixed_complete_and_error_derives_degraded_not_error() {
        // Some complete and some errored, all terminal: `Degraded`, not `Error`. Why: #2406.
        assert_eq!(
            phase_display_status(PhaseStatus::Running, &[TaskDisplayStatus::Complete, TaskDisplayStatus::Error]).0,
            PhaseDisplayStatus::Degraded
        );
    }

    #[test]
    fn phase_display_persisted_complete_never_hides_an_all_error_phase_3074() {
        // Error ties Complete at rank 2; a persisted Complete must not win. Why: #3074.
        assert_eq!(
            phase_display_status(PhaseStatus::Complete, &[TaskDisplayStatus::Error, TaskDisplayStatus::Error]).0,
            PhaseDisplayStatus::Error
        );
        assert_eq!(
            phase_display_status(PhaseStatus::Complete, &[TaskDisplayStatus::Abandoned]).0,
            PhaseDisplayStatus::Abandoned
        );
    }

    #[test]
    fn phase_display_persisted_abandoned_still_beats_error_rollup_3074() {
        // Inverted case: the operator's abort stays authoritative over an
        // all-error rollup.
        assert_eq!(
            phase_display_status(PhaseStatus::Abandoned, &[TaskDisplayStatus::Error]).0,
            PhaseDisplayStatus::Abandoned
        );
    }

    #[test]
    fn phase_display_all_errored_nothing_complete_stays_error_not_degraded() {
        // Inverted: nothing completed still reads `Error`, and it outranks a persisted `Running`. Why: #2406.
        assert_eq!(
            phase_display_status(PhaseStatus::Running, &[TaskDisplayStatus::Error, TaskDisplayStatus::Error]).0,
            PhaseDisplayStatus::Error
        );
    }

    #[test]
    fn phase_display_persisted_abandoned_wins_over_mixed_tasks() {
        // An abort's persisted `Abandoned` is never regressed by a lower rollup. Why: #1472.
        assert_eq!(
            phase_display_status(
                PhaseStatus::Abandoned,
                &[TaskDisplayStatus::Complete, TaskDisplayStatus::Planned]
            )
            .0,
            PhaseDisplayStatus::Abandoned
        );
    }

    #[test]
    fn phase_display_waiting_wins_a_rank_tie_against_persisted_running() {
        // `Waiting` wins a rank tie with a persisted `Running`, which cannot say nothing is executing. Why: #2343.
        assert_eq!(
            phase_display_status(
                PhaseStatus::Running,
                &[TaskDisplayStatus::Complete, TaskDisplayStatus::Planned]
            )
            .0,
            PhaseDisplayStatus::Waiting,
            "a persisted Running must never launder a phase with nothing genuinely executing back to plain running"
        );
    }

    #[test]
    fn phase_display_persisted_abandoned_beats_a_degraded_derivation() {
        // Derives `Degraded` (rank 2), so the tie exception fires; a persisted abort must still win it. Why: #2406.
        assert_eq!(
            phase_display_status(PhaseStatus::Abandoned, &[TaskDisplayStatus::Complete, TaskDisplayStatus::Error]).0,
            PhaseDisplayStatus::Abandoned,
            "an operator's abort is the authoritative terminal — a mixed rollup never overwrites it"
        );
    }

    #[test]
    fn phase_display_persisted_complete_stays_complete() {
        // A persisted terminal wins an ordinary rank tie.
        assert_eq!(
            phase_display_status(
                PhaseStatus::Complete,
                &[TaskDisplayStatus::Complete, TaskDisplayStatus::Complete]
            )
            .0,
            PhaseDisplayStatus::Complete
        );
    }

    #[test]
    fn phase_display_degraded_wins_a_rank_tie_against_persisted_complete() {
        // A finalized `Degraded` phase persists as `Complete`; `Degraded` must win that tie. Why: #2406.
        assert_eq!(
            phase_display_status(PhaseStatus::Complete, &[TaskDisplayStatus::Complete, TaskDisplayStatus::Error]).0,
            PhaseDisplayStatus::Degraded,
            "a persisted Complete must never launder a genuinely mixed phase back to plain complete"
        );
    }

    #[test]
    fn phase_display_of_a_single_task_with_mixed_steps_agrees_with_the_envelope() {
        // Twin of `mission_launch`'s `phase_finalization_collapses_a_multi_step_task_before_the_mix_rule`, so the two
        // cannot drift. One task of [Complete, Abandoned] is one abandoned unit, not a mix. Why: #2406.
        let task = derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Abandoned, None)]);
        assert_eq!(task, TaskDisplayStatus::Abandoned, "one unit of work, not two independent ones");
        assert_eq!(
            phase_display_status(PhaseStatus::Running, &[task]).0,
            PhaseDisplayStatus::Abandoned,
            "a single-task phase can never be a phase-level MIX — the mix rule is a level up"
        );

        // An errored step makes the task and phase `Error`; the envelope spells it `Abandoned` (no `Error` variant).
        let task = derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Error, None)]);
        assert_eq!(task, TaskDisplayStatus::Error);
        assert_eq!(
            phase_display_status(PhaseStatus::Running, &[task]).0,
            PhaseDisplayStatus::Error
        );

        // And the collapse does not swallow #2406's fix: two tasks, one
        // clean and one failed, IS a phase-level mix on both sides.
        let ok = derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Complete, None)]);
        let bad = derive_task_status(&[(NodeStatus::Complete, None), (NodeStatus::Error, None)]);
        assert_eq!(
            phase_display_status(PhaseStatus::Running, &[ok, bad]).0,
            PhaseDisplayStatus::Degraded
        );
    }

    #[test]
    fn phase_display_all_planned_tasks_stays_planned() {
        assert_eq!(
            phase_display_status(
                PhaseStatus::Planned,
                &[TaskDisplayStatus::Planned, TaskDisplayStatus::Planned]
            )
            .0,
            PhaseDisplayStatus::Planned
        );
    }

    // ─── resolve_step_label (#1402) ─────────────────────────────────────

    #[test]
    fn resolve_step_label_tier1_kind_resolves_via_the_registry() {
        assert_eq!(resolve_step_label("dispatch.internal", "s1"), "Dispatch");
        assert_eq!(resolve_step_label("procedural.noop", "s1"), "No-op");
    }

    #[test]
    fn step_error_cause_is_the_bounded_message_of_an_errored_step_only() {
        let step = |status, output: Option<&str>| Step {
            id: "s".into(),
            task_id: "t".into(),
            gate: None,
            kind: "plan.sites".into(),
            status,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: output.map(String::from),
            stop_reason: None,
        };
        let long = format!("reading workspace spec /x: Is a directory\n{}", "y".repeat(5000));
        let cause = step_error_cause(&step(NodeStatus::Error, Some(&long))).unwrap();
        assert!(cause.starts_with("reading workspace spec /x: Is a directory"), "{cause}");
        assert!(!cause.contains('\n') && cause.chars().count() <= 500, "bounded, one line");
        assert_eq!(step_error_cause(&step(NodeStatus::Complete, Some("{\"ok\":true}"))), None);
        assert_eq!(step_error_cause(&step(NodeStatus::Error, None)), None);
    }

    #[test]
    fn step_model_reads_model_then_model_key_and_omits_when_absent() {
        // `model` wins when present (the namespaced identifier a dispatch.map
        // seat stamps).
        let cfg = serde_json::json!({ "model": "darkmux:qwen/qwen3.6-27b", "model_key": "qwen/qwen3.6-27b" });
        assert_eq!(step_model_from_config(&cfg).as_deref(), Some("darkmux:qwen/qwen3.6-27b"));
        // Falls back to `model_key` when `model` is absent.
        let cfg = serde_json::json!({ "model_key": "qwen/qwen3.6-27b" });
        assert_eq!(step_model_from_config(&cfg).as_deref(), Some("qwen/qwen3.6-27b"));
        // A procedural / Tier 3 step with no model config → None (omit chip).
        assert_eq!(step_model_from_config(&serde_json::Value::Null), None);
        assert_eq!(step_model_from_config(&serde_json::json!({ "concurrency": 3 })), None);
        // Empty / whitespace values are treated as absent, never a blank chip.
        assert_eq!(step_model_from_config(&serde_json::json!({ "model": "   " })), None);
    }

    #[test]
    fn resolve_step_label_mission_kind_resolves_via_the_static_table() {
        assert_eq!(resolve_step_label("mission.coder", "s1"), "Coder");
        assert_eq!(resolve_step_label("mission.verify", "s1"), "Verify (QA)");
    }

    #[test]
    fn resolve_step_label_falls_back_to_the_raw_kind_id_when_unrecognized() {
        assert_eq!(resolve_step_label("some.custom.kind", "s1"), "some.custom.kind");
    }

    #[test]
    fn resolve_step_label_falls_back_to_the_step_id_when_kind_is_empty() {
        assert_eq!(resolve_step_label("", "s1"), "s1");
    }

    #[test]
    fn resolve_step_label_deep_fallback_is_unknown_only_when_both_are_empty() {
        assert_eq!(resolve_step_label("", ""), "unknown");
    }


    // ─── kind_from_config_snapshot (#1402) ──────────────────────────────

    #[test]
    fn kind_from_config_snapshot_none_when_no_snapshot_exists() {
        // No mission dir at all under this id in the test's isolated
        // DARKMUX_HOME — the function must return None, not error.
        assert_eq!(kind_from_config_snapshot("no-such-mission-xyz", "t1", "s1"), None);
    }

    /// Why: #3074. The lifecycle writers give the loader's layout; with another the guard is never reached.
    #[test]
    #[serial_test::serial]
    fn build_mission_graph_omits_depends_on_edge_to_missing_node() {
        let _g = darkmux_types::test_isolation::IsolatedState::new();
        let mission: Mission = serde_json::from_value(serde_json::json!({
            "id": "m-missing-dep",
            "description": "test mission",
            "phase_ids": ["p1"],
            "created_ts": 1_700_000_000u64,
        }))
        .unwrap();
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase: Phase = serde_json::from_value(serde_json::json!({
            "id": "p1",
            "mission_id": "m-missing-dep",
            "description": "phase 1",
            "created_ts": 1_700_000_000u64,
            "task_ids": ["t-a", "t-c"],
        }))
        .unwrap();
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        darkmux_crew::lifecycle::save_task("m-missing-dep", &task("t-a", &[], &[])).unwrap();
        darkmux_crew::lifecycle::save_task("m-missing-dep", &task("t-c", &["t-a", "nonexistent-task"], &[])).unwrap();

        let flows = tempfile::TempDir::new().unwrap();
        let graph = build_mission_graph("m-missing-dep", flows.path()).unwrap().expect("graph emitted");
        assert!(graph.nodes.iter().any(|n| n.id == "t-c"), "the fixture must reach the task nodes: {:?}", graph.nodes.len());
        let dep_edges: Vec<&str> =
            graph.edges.iter().filter(|e| e.kind == EdgeKind::DependsOn).map(|e| e.id.as_str()).collect();
        assert_eq!(dep_edges, ["depends_on:t-a:t-c"], "only the real dependency gets an edge");
    }
}
