//! `GET /runs`: one union of missions, lab runs and flow, read fresh per request, no new persistence. Why: #1508.
//! [`build_runs`] is the one union `GET /runs` and `darkmux run list` both read; neither computes its own. Why: #1905.

use crate::flow_window::{FlowRecordStore, WindowRecords};
use crate::LabRunSummary;
use crate::{FleetRecord, FleetRecords, RecordIdentity};
use darkmux_crew::envelope::MissionOutcomeStatus;
use darkmux_crew::types::{Mission, MissionStatus, Phase, PhaseStatus, Step, Task};
use darkmux_flow::{Edge, FlowAction, Grain};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path as StdPath;

/// Which of the three sources a [`Run`] came from, and — for a durable run
/// record — whether it's a standalone dispatch or a real multi-phase
/// mission.
///
/// **Kind derivation for a loaded `Mission`** (see [`classify_mission`]):
/// prefer the EXPLICIT marker `Mission.spec.config_id == "dispatch"` — every
/// crew-of-one run (#1509's `dispatch_as_crew_of_one::build_graph`) stamps
/// this literal `config_id` on its `MissionSpec`, and every mission-launch
/// path stamps its OWN config's real id (`"coder-phase"`, `"review"`, …) —
/// so a non-`"dispatch"` spec is unambiguously `Mission`. Only when `spec`
/// is entirely absent (a pre-#1503 hand-authored or very old mission with
/// no spec at all) does this fall back to the STRUCTURAL shape: exactly one
/// phase, whose one task has exactly one step — the same shape
/// `build_graph` always produces — read as `Dispatch`; anything else reads
/// as `Mission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    Mission,
    Dispatch,
    Lab,
}

/// The run's flat lifecycle status. See each source's own mapping:
/// [`mission_run_status`] (missions/dispatches), [`lab_run_status`] (lab
/// runs), [`ghost_runs`] (untracked flow-only sessions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Planned,
    Running,
    Complete,
    /// (F10/F11) The run finished and produced real output, but part of its
    /// work was lost or cut at a bound (a unit hit its turn cap, a step
    /// completed with partial work, the wall-clock bound fired). The mission
    /// envelope's `degraded` status, shown as its own word instead of
    /// `complete` so a cut-off run never reads as a clean one.
    Degraded,
    Error,
    /// (F2) The run's dispatch stopped on purpose and handed the work to a
    /// higher tier (a lab run's manifest names the runtime's `escalation_*`
    /// reason). Not a success and not an error: the work is unfinished by
    /// design, and a reader acts on it differently from a failure.
    Escalated,
    Abandoned,
    /// (#1881) This binary could not determine the run's real outcome —
    /// either its `envelope.json` failed to deserialize at all (a newer
    /// darkmux wrote a shape this reader's `MissionEnvelope`/`RunOutcome`
    /// don't recognize and doesn't yet have `#[serde(other)]` cover for),
    /// or it parsed but reported a `status` value this reader's
    /// `MissionOutcomeStatus` doesn't recognize. Deliberately distinct from
    /// every other value here: `Complete`/`Error`/`Abandoned` are all
    /// verdicts this binary is CONFIDENT in; `Unparseable` is the honest
    /// "I don't know" a viewer must never fold into a green run. See
    /// `mission_run_status`'s `MissionStatus::Finalized` arm for where this
    /// is decided.
    Unparseable,
}

impl RunStatus {
    /// A test pins these words to the serde names.
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Planned => "planned",
            RunStatus::Running => "running",
            RunStatus::Complete => "complete",
            RunStatus::Degraded => "degraded",
            RunStatus::Error => "error",
            RunStatus::Escalated => "escalated",
            RunStatus::Abandoned => "abandoned",
            RunStatus::Unparseable => "unparseable",
        }
    }
}

/// (#1907) Which of two genuinely different situations produced a
/// [`RunStatus::Abandoned`] row — see [`Run::abandoned_reason`]'s own doc
/// for the wire contract and each construction site
/// (`mission_to_run`/`flow_mission_to_run`/`lab_summary_to_run`/
/// `ghost_runs`) for how each is decided. Only meaningful when `status ==
/// RunStatus::Abandoned`; every other status leaves this `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum AbandonReason {
    /// A human explicitly tore the run down: a local `mission abort`
    /// (`MissionStatus::Aborted`), or the remote-mission flow twin of it
    /// (`FlowMissionAgg::terminal_was_abort`). Deliberate teardown, not a
    /// run that failed to finish — #1627's own distinction, now carried to
    /// the wire instead of collapsing into the same word as the case below.
    Aborted,
    /// No terminal record was ever written and nothing is live — killed,
    /// crashed, timed out, or the terminal record simply never landed.
    /// darkmux does not know how (or whether) this run actually ended; this
    /// is the honest "no ending recorded" case, never a claim that the run
    /// gave up on purpose.
    NoTerminal,
    /// (#3035) A value a newer darkmux wrote that this build does not know.
    /// Never written by this build; read, never treated as any known value.
    #[serde(other)]
    Unknown,
}

/// Why an active mission read Abandoned, for `mission status`'s drift rule; never on the wire. Why: #2682.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchSessionEvidence {
    RecordedEnd,
    /// Includes every session refused as ambiguous: the verdict rests on the mission's own age. Why: #2487.
    NoAttributableSession,
    StaleNoTerminal,
}

/// (#3016) Where a relayed run was asked: the other end of a run one machine
/// submitted and another executed (radio's answering seat on a peer,
/// `dispatch --profile p@peer`, a fleet work job). Read from the relay
/// session id (`SessionId::parse`), the only parser of that grammar. The
/// row's own `machine` is the EXECUTOR; this names the asker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct RunRelay {
    /// The machine that asked: the receiver's allow-list name for the
    /// submitter, normally its `machine_id`.
    pub asked_on_machine: String,
    /// The asker's own run id, only when that run is a mission (a row the
    /// asking machine's board lists under this id). A standalone asker (a
    /// radio route, a fleet check) names its run after the operation, not a
    /// row anyone can open, so the field is absent rather than a pointer to
    /// nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sender_run: Option<String>,
}

/// One row of the `/runs` view-model. Lenient-on-read WIRE shape (every
/// field but `id`/`kind`/`status`/`tracked` is optional) — this is NEVER
/// persisted, so there's no schema-version discipline to carry; a future
/// consumer (the step-4 Runs lens) just reads whatever's present.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Run {
    pub id: String,
    pub kind: RunKind,
    pub status: RunStatus,
    /// (#1810) This field carries TWO different meanings depending on
    /// `kind`, both labeled "machine" on the wire. A locally-tracked
    /// mission row (`mission_to_run`) reports the MINT host — the durable
    /// `Mission.machine`, stamped once at creation and never overwritten
    /// by whichever host later executes the dispatches. A remote-mission
    /// row (`flow_mission_to_run`, from `FlowMissionAgg.machine`) and a
    /// lab row (`lab_summary_to_run`, the daemon's own declared
    /// `machine_id`) both report the EXECUTION host instead — there is no
    /// separate durable mint-site fact for either of those paths. A
    /// machine-pinned filter/lens built on this field should know which
    /// question it is answering for a given `kind`, not assume one
    /// consistent meaning across all three.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub machine: Option<String>,
    /// The hardware uid of the machine `machine` names: the canonical
    /// identity, where `machine` is only a display name (one machine has
    /// several names, and two machines can share one). Taken from the same
    /// records that produced `machine` (a tracked mission or a lab row: this
    /// daemon's own uid). Absent when no record carried one; a reader then
    /// falls back to the name, and only then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub machine_uid: Option<String>,
    /// Endpoint label (e.g. `"azure:host/gpt-4o"`) when any of the run's
    /// dispatches used a hosted endpoint; `None` = local LMStudio (or no
    /// flow session found at all). See the module doc's join-key section
    /// for how this is resolved per `kind`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    // `JSON.parse` yields a number, never a bigint; epoch seconds stay safe. Why: #1740.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "number"))]
    pub started_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "number"))]
    pub completed_ts: Option<u64>,
    /// (#1584) **When this run was last active** — the one field the runs
    /// lens can always order by, across all three sources.
    ///
    /// `started_ts`/`completed_ts` are deliberately absent whenever the
    /// source doesn't genuinely know them, which was honest while nothing
    /// sorted on them — but a run with NEITHER is unorderable, and that is
    /// not a rare corner: an unfinished lab run has no start timestamp
    /// (`LabRunSummary` records none) and no completion timestamp (it never
    /// reached `scores.json`), so on a real machine dozens of rows carry no
    /// time at all. This field is populated for every source with the best
    /// activity signal each one actually has — newest-artifact mtime for a
    /// lab run, completion, else the newest flow record, else start for a
    /// mission/dispatch/ghost (#3762) — so
    /// "newest first" is a total order rather than one with a large
    /// arbitrarily-ordered tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "number"))]
    pub updated_ts: Option<u64>,
    /// `false` = a flow-only ghost with no durable record backing it (see
    /// the module doc's "untracked" synthesis). `true` for every mission
    /// and lab run — both have a durable artifact on disk.
    pub tracked: bool,
    /// (#1915) The id this row's dispatch is opened by: the key
    /// `GET /flow-dispatch/:id` and the viewer's `#dispatch=<id>` route take
    /// (the retired `#session=<id>` spelling is refused), the SAME
    /// representative-session pick
    /// [`mission_to_run`]/[`flow_mission_to_run`] already make for
    /// role/model/route, now also carried out to the client instead of
    /// being computed and thrown away. Populated for every `Mission` row
    /// (tracked or not) from its representative session, and for a
    /// [`ghost_runs`] dispatch row from the row's OWN id (a ghost's `id`
    /// already IS a session id — see that function's own `Run` literal).
    /// (#2511) Also populated for a lab row now, from
    /// `LabRunSummary::session_id` (that field's own doc, and the
    /// `session_id` resolution in `crates/darkmux-serve/src/lib.rs`, cover
    /// exactly which lab runs have one and from when — manifest-backed once
    /// finished, lifecycle-backed for the live window before that).
    /// (#2860) `runDestination` (`ui/src/lenses/runs/format.ts`) opens the
    /// shared session view for ANY lab row carrying this field, running or
    /// finished; a lab row without one opens `LabRunDetail`, its own record
    /// page. A finished BENCH run (it wrote `scores.json`) publishes none,
    /// because its trials each ran under their own session and no single
    /// one represents it (see `lab_summary_to_run`). Without this, the same
    /// #1982/#2511 fix that stops a live lab run's session from also
    /// surfacing as a duplicate `ghost_runs` row (see `known_session_ids`
    /// above) would leave that session with NO door in this view at all —
    /// the record-side fix and this display-side one have to land together
    /// or the duplicate-row fix regresses the only way to watch the run.
    ///
    /// **Why every mission carries this, not just untracked ones:** a
    /// TRACKED mission never actually needs it — `runDestination`
    /// (`ui/src/lenses/runs/format.ts`) resolves a tracked row to
    /// `#mission=<id>` (the mission GRAPH) before this field is ever
    /// consulted, and that stays true: `/mission/<id>/graph.json` is
    /// served from THIS machine's own durable `Mission`/`Phase`/`Task`/
    /// `Step` state, which an untracked row — by definition — does not
    /// have here (it either ran on a peer, #1705, or never got a durable
    /// record at all). An untracked mission can open its representative
    /// SESSION, never its graph; that limit is structural, not a gap this
    /// field closes. Carrying it uniformly means the client's own rule
    /// ("untracked and has a `dispatch_id`", see `runDestination`'s doc)
    /// never needs a kind-specific carve-out, for missions OR any future
    /// kind that gains the same shape.
    ///
    /// **`None` also when the representative session is ambiguous
    /// (#1918).** A flow-emitter defect (the scheduler stamps
    /// `session_id` from the TASK id, which carries no per-run identity)
    /// means a "session" can in practice be a bucket several different
    /// missions' records collapsed into — measured live at 49 missions
    /// sharing one session id. `mission_to_run`/`flow_mission_to_run`/
    /// `ghost_runs` each check `SessionAgg::is_ambiguous` before handing
    /// this field a value; when it fires, this stays `None` even though a
    /// representative session technically exists, because that session
    /// cannot be attributed to any one mission. No destination is the
    /// honest answer: an inert row is a smaller failure than a row that
    /// opens a DIFFERENT mission's work while looking like it opened this
    /// one. The root cause (the scheduler's id scheme) is a separate,
    /// deliberately-versioned fix — this field only refuses to act on the
    /// corruption, it does not repair it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dispatch_id: Option<String>,
    /// (#1907) Set only when `status == RunStatus::Abandoned` — see
    /// [`AbandonReason`]'s own doc. `RunStatus::Abandoned` alone collapses
    /// "someone ran `mission abort`" and "no terminal record was ever
    /// written" into one word; this field carries the distinction the
    /// server already computes (`terminal_was_abort` / `MissionStatus::Aborted`)
    /// instead of dropping it on the wire. Absent for every other status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub abandoned_reason: Option<AbandonReason>,
    /// (#2902 step 2b) ALL tokens of this run: the plain sum of every usage
    /// record (`telemetry.tokens`) carrying its `mission_id` or one of its
    /// sessions, utility calls included, through `crate::usage_sum` — the
    /// same fold `darkmux run list`'s TOKENS column and `--usage` read, and
    /// the same rule the viewer's `sumUsage` applies. Absent when nothing was
    /// measured: no record matched, or none reported a count. It is never
    /// `0` for "unknown". Bounded by the same scan window as everything
    /// else on the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "number"))]
    pub tokens: Option<u64>,
    /// The workload a lab run dispatched (`manifest.json`'s `workload`).
    /// Lab rows only; absent for a run with no manifest yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub workload: Option<String>,
    /// Whether a lab run's workload verify passed (`manifest.json`'s
    /// `verify.passed`). Deliberately NOT folded into `status`: `status` is
    /// how the dispatch ended and this is what its tests said, and a run
    /// that dispatched fine but failed its tests is exactly the case the two
    /// must stay separable for (#2494). `None` is "not checked": the
    /// workload declares no verify, or the run has no manifest yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub verify_passed: Option<bool>,
    /// (#3016) Set when this row is relayed work: asked on another machine,
    /// executed on `machine`. Absent for work that ran where it was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub relay: Option<RunRelay>,
    /// (#3017) Where this row sits in the hub's receive order: the newest
    /// record's hub stream id as `ms * 1024 + seq` (the number the viewer's
    /// `receiveKey` reads), so a peer whose clock runs ahead cannot sit above
    /// work the hub received later. A row with no hub record (this machine's
    /// own work) carries this machine's receive time on the same scale, never
    /// an executor's `ts`. The board sorts on this field alone.
    #[cfg_attr(test, ts(type = "number"))]
    pub receive_key: u64,
    /// (5.0) A run recorded as running on a machine the fleet view holds as
    /// down, with no live session beat: nothing says it is still running and
    /// nothing says it stopped. Set by [`mark_not_reporting`], the ONE owner,
    /// so every surface (board, filter, run page, timeline, `run list`) words
    /// it alike (`not reporting`). Absent when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub not_reporting: bool,
    /// (#3467) What a running run is doing besides its turns:
    /// `starting_model` while one of its dispatches starts its model (from
    /// `dispatch.model.start` until `.ready`); (#3504) `queued` while one
    /// waits for a busy endpoint or memory (from `dispatch.queue.wait` until
    /// `.resume`). Decided by the run lifecycle
    /// (`Attempt::starting_model`, `Attempt::queued`), read by every surface (`GET /runs`,
    /// `darkmux run list --json`, the client's work status). Absent when the
    /// run is not running or is doing nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub activity: Option<RunActivity>,
    /// (#3467) With `activity`: how long it has taken so far, ms, from the
    /// latest `dispatch.model.loading` (0 before the first), or the latest
    /// `dispatch.queue.wait`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "number"))]
    pub activity_elapsed_ms: Option<u64>,
}

/// (#3467) What a running run is doing besides its turns. One wire spelling
/// per value; a new one is additive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum RunActivity {
    /// A dispatch is starting its model (an engine server, a load).
    StartingModel,
    /// (#3504) A dispatch is waiting for an endpoint or memory a running
    /// dispatch holds (`fleet.busy_policy` `queue`).
    Queued,
}

/// Why: #3467.
pub(crate) fn running_session_activity(
    visit: impl FnOnce(&mut dyn FnMut(&serde_json::Value)),
) -> (Option<RunActivity>, Option<u64>) {
    let mut idx: HashMap<String, SessionAgg> = HashMap::new();
    visit(&mut |v| fold_session_record(&mut idx, v));
    let mut sessions: Vec<SessionAgg> = idx.into_values().collect();
    sessions.iter_mut().for_each(SessionAgg::settle);
    activity_of(RunStatus::Running, sessions.iter())
}

fn activity_of<'a>(
    status: RunStatus,
    sessions: impl IntoIterator<Item = &'a SessionAgg>,
) -> (Option<RunActivity>, Option<u64>) {
    if status != RunStatus::Running {
        return (None, None);
    }
    let sessions: Vec<&SessionAgg> = sessions.into_iter().collect();
    if let Some(ms) = sessions.iter().find_map(|s| s.model_starting) {
        return (Some(RunActivity::StartingModel), Some(ms));
    }
    match sessions.iter().find_map(|s| s.queued) {
        Some(ms) => (Some(RunActivity::Queued), Some(ms)),
        None => (None, None),
    }
}

#[cfg(test)]
pub(crate) fn tests_support_run(id: &str) -> Run {
    Run {
        id: id.to_string(),
        kind: RunKind::Dispatch,
        status: RunStatus::Running,
        machine: None,
        machine_uid: None,
        route: None,
        role: None,
        model: None,
        started_ts: None,
        completed_ts: None,
        updated_ts: None,
        tracked: false,
        dispatch_id: None,
        abandoned_reason: None,
        tokens: None,
        workload: None,
        verify_passed: None,
        relay: None,
        receive_key: 0,
        not_reporting: false,
        activity: None,
        activity_elapsed_ms: None,
    }
}

/// A machine the view does not hold, this machine, or one whose card was read claims nothing;
/// a peer's bare dispatch still counts through its session beat. Why: #3916.
pub fn mark_not_reporting(runs: &mut [Run], view: &crate::fleet_view::FleetView, live: &HashSet<String>) {
    use crate::fleet_view::{CardOutcome, Liveness};
    for run in runs.iter_mut().filter(|r| r.status == RunStatus::Running) {
        if live.contains(&run.id) || run.dispatch_id.as_ref().is_some_and(|d| live.contains(d)) {
            continue;
        }
        let Some(row) = view.machines.iter().find(|m| row_runs_machine(view, m, run)) else { continue };
        let down = !row.is_this_machine && !matches!(row.card, CardOutcome::Available { .. }) && row.liveness == Liveness::NoBeat;
        run.not_reporting = down;
    }
}

fn row_runs_machine(view: &crate::fleet_view::FleetView, row: &crate::fleet_view::FleetMachine, run: &Run) -> bool {
    if let (Some(a), Some(b)) = (&row.machine_uid, &run.machine_uid) {
        return a.eq_ignore_ascii_case(b);
    }
    let Some(name) = &run.machine else { return false };
    let card_name = match &row.card {
        crate::fleet_view::CardOutcome::Available { card, .. } => card.specs.machine_id.clone(),
        _ => None,
    };
    [card_name, row.entry.as_ref().map(|e| e.id.clone())]
        .into_iter()
        .flatten()
        .chain(row.entry.is_none().then(|| view.row_name(row)))
        .any(|n| n.eq_ignore_ascii_case(name))
}

/// Why: #2902.
pub struct RunsWithUsage {
    pub runs: Vec<Run>,
    pub usage: crate::usage_sum::UsageBreakdown,
    /// Inclusive, in the flow schema's `ts` spelling.
    pub since: String,
    pub default_window: bool,
}

/// One scan: the usage fold rides the session index's record pass. Why: #2902.
pub fn build_runs_with_usage(
    flows_dir: &StdPath,
    lab_dir: Option<&StdPath>,
    fleet: impl Into<FleetRecords>,
    since_secs: Option<u64>,
) -> RunsWithUsage {
    let window = match since_secs {
        Some(secs) => ScanWindow::since(secs),
        None => ScanWindow::default_window(),
    };
    build_runs_in(flows_dir, lab_dir, fleet, &window)
}

/// Reads through the daemon's store, so a repeat request reads only the appended bytes. Why: #2891.
pub(crate) fn build_runs_for_daemon(
    flows_dir: &StdPath,
    lab_dir: Option<&StdPath>,
    fleet: impl Into<FleetRecords>,
) -> RunsWithUsage {
    let window = ScanWindow::default_window();
    build_runs_judged_by(Some(&RUNS_FLOW_RECORDS), flows_dir, lab_dir, fleet, &window, &PeerClocks::cached())
}

/// The one union both `GET /runs` and `darkmux run list` call; never panics on a missing source. Why: #1905.
pub fn build_runs(
    flows_dir: &StdPath,
    lab_dir: Option<&StdPath>,
    fleet: impl Into<FleetRecords>,
) -> Vec<Run> {
    build_runs_within(flows_dir, lab_dir, fleet, RUNS_FLOW_SCAN_WINDOW_DAYS)
}

/// A narrower window for callers that only want what is live now. Why: #2917.
pub fn build_runs_within(
    flows_dir: &StdPath,
    lab_dir: Option<&StdPath>,
    fleet: impl Into<FleetRecords>,
    window_days: i64,
) -> Vec<Run> {
    build_runs_in(flows_dir, lab_dir, fleet, &ScanWindow::within_days(window_days)).runs
}

fn build_runs_in(
    flows_dir: &StdPath,
    lab_dir: Option<&StdPath>,
    fleet: impl Into<FleetRecords>,
    window: &ScanWindow,
) -> RunsWithUsage {
    build_runs_judged_by(None, flows_dir, lab_dir, fleet, window, &PeerClocks::cached())
}

fn build_runs_judged_by(
    store: Option<&FlowRecordStore>,
    flows_dir: &StdPath,
    lab_dir: Option<&StdPath>,
    fleet: impl Into<FleetRecords>,
    window: &ScanWindow,
    peers: &PeerClocks,
) -> RunsWithUsage {
    let fleet: FleetRecords = fleet.into();
    let mut usage_fold = crate::usage_sum::UsageFold::new(window.since_iso.clone());
    // One pass feeds both indexes. Why: #2891.
    let local = LocalRecords::of(store, flows_dir, window);
    let (flow_index, flow_missions) = build_flow_indexes_in(&local, &fleet, window, Some(&mut usage_fold), peers);
    let usage = usage_fold.finish();
    // Grouped once: filtering per mission is O(missions x sessions). Why: #1523.
    let mission_id_index = build_mission_id_index(&flow_index);

    // One clock for the whole build, so every row kind is judged at the same instant. Why: #1621.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let missions = darkmux_crew::loader::load_missions().unwrap_or_default();
    let phases_by_id: HashMap<String, Phase> = darkmux_crew::loader::load_phases()
        .unwrap_or_default()
        .into_iter()
        .map(|p| (p.id.clone(), p))
        .collect();

    let mut runs: Vec<Run> = Vec::with_capacity(missions.len());
    // Why: #3067.
    let mut claims: Vec<(usize, Option<String>, Vec<String>)> = Vec::new();
    // A session a tracked run claims never also yields an untracked ghost. Why: #1508.
    let mut known_mission_ids: HashSet<String> = HashSet::new();
    let mut known_session_ids: HashSet<String> = HashSet::new();

    for mission in &missions {
        known_mission_ids.insert(mission.id.clone());
        let (kind, shape) = classify_mission(mission, &phases_by_id);
        let mut run = mission_to_run(mission, kind, shape.as_ref(), &mission_id_index, &flow_index, now_ms);
        // Why: #2902.
        let sessions = flow_missions.get(&mission.id).map(|a| a.session_ids.clone()).unwrap_or_default();
        claims.push((runs.len(), Some(mission.id.clone()), sessions));
        // The key a peer builds too, so a mission sorts alike whichever machine serves it. Why: #3017.
        if let Some(key) = flow_missions.get(&mission.id).and_then(|a| a.last_key) {
            run.receive_key = key;
        }
        runs.push(run);
    }

    let lab_machine = darkmux_types::config_access::machine_id();
    if let Some(dir) = lab_dir {
        for summary in crate::scan_lab_runs(dir) {
            // Without this claim, `ghost_runs` adds a second row for the same work. Why: #1982.
            if let Some(sid) = &summary.session_id {
                known_session_ids.insert(sid.clone());
            }
            // Why: #2812.
            let session = summary
                .session_id
                .as_deref()
                .and_then(|sid| flow_index.get(sid))
                .map(|agg| LabSession::of(agg, now_ms));
            let run = lab_summary_to_run(&summary, lab_machine.clone(), now_ms, session);
            // A finished tool-bench row has no `session_id` by construction. Why: #2902.
            if let Some(sid) = &summary.session_id {
                claims.push((runs.len(), None, vec![sid.clone()]));
            }
            runs.push(run);
        }
    }

    // Before ghosts, so their sessions are claimed. Why: #1705.
    let (peer_runs, remote_mission_ids) =
        peer_runs_from_index(&flow_missions, &known_mission_ids, &flow_index, now_ms);
    for (i, run) in peer_runs.iter().enumerate() {
        let sessions = flow_missions.get(&run.id).map(|a| a.session_ids.clone()).unwrap_or_default();
        claims.push((runs.len() + i, Some(run.id.clone()), sessions));
    }
    runs.extend(peer_runs);

    let ghosts = ghost_runs(
        &flow_index,
        &known_mission_ids,
        &known_session_ids,
        &remote_mission_ids,
        now_ms,
    );
    for (i, run) in ghosts.iter().enumerate() {
        claims.push((runs.len() + i, None, vec![run.id.clone()]));
    }
    runs.extend(ghosts);
    let rows: Vec<crate::usage_sum::RowClaim> = claims
        .iter()
        .map(|(i, mission_id, session_ids)| {
            let r = &runs[*i];
            crate::usage_sum::RowClaim {
                mission_id: mission_id.clone(),
                session_ids: session_ids.clone(),
                started: r.started_ts,
                ended: r.completed_ts,
                receive_key: r.receive_key,
                id: r.id.clone(),
            }
        })
        .collect();
    for ((i, _, _), tokens) in claims.iter().zip(usage.attribute(&rows)) {
        runs[*i].tokens = tokens;
    }

    // rows + no_run + unlisted always sum to the overall. Why: #3067.
    let mut breakdown = usage.breakdown.clone();
    breakdown.unlisted = usage.unlisted();
    RunsWithUsage {
        runs,
        usage: breakdown,
        since: window.since_label(),
        default_window: window.since_iso.is_none(),
    }
}

/// Flow missions this reader sees but does not own. Why: #1711.
fn peer_runs_from_index(
    flow_missions: &HashMap<String, FlowMissionAgg>,
    known_mission_ids: &HashSet<String>,
    flow_index: &HashMap<String, SessionAgg>,
    now_ms: u64,
) -> (Vec<Run>, HashSet<String>) {
    // A mission stamped with this machine is an orphan, not a peer; a record with no `machine` stays.
    // Why: #1711.
    let local_machine = darkmux_flow::resolve_machine_id();
    let mut runs = Vec::new();
    let mut remote_mission_ids: HashSet<String> = HashSet::new();
    for (mission_id, agg) in flow_missions {
        if known_mission_ids.contains(mission_id) {
            continue;
        }
        if local_machine.is_some() && agg.machine.as_deref() == local_machine.as_deref() {
            continue;
        }
        remote_mission_ids.insert(mission_id.clone());
        runs.push(flow_mission_to_run(mission_id, agg, flow_index, now_ms));
    }
    (runs, remote_mission_ids)
}

/// Only the peer rows, for a caller that already loaded its own missions. Why: #1711.
pub fn peer_mission_runs(
    flows_dir: &StdPath,
    fleet: impl Into<FleetRecords>,
    known_mission_ids: &HashSet<String>,
) -> Vec<Run> {
    let fleet: FleetRecords = fleet.into();
    let flow_index = build_flow_session_index(flows_dir, &fleet, RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::cached());
    let flow_missions = build_flow_mission_index(flows_dir, &fleet, RUNS_FLOW_SCAN_WINDOW_DAYS);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    peer_runs_from_index(&flow_missions, known_mission_ids, &flow_index, now_ms).0
}

/// A non-`None` answer may name this machine; `peer_graph::try_peer_graph` guards against
/// dialing itself. Why: #1466.
pub(crate) fn mission_owner_machine(
    flows_dir: &StdPath,
    fleet: impl Into<FleetRecords>,
    mission_id: &str,
) -> Option<String> {
    build_flow_mission_index(flows_dir, fleet, RUNS_FLOW_SCAN_WINDOW_DAYS)
        .get(mission_id)
        .and_then(|agg| agg.machine.clone())
}

/// Deliberately thin: only what a peer's mission shows off its machine. Why: #1705.
#[derive(Debug, Default, Clone)]
struct FlowMissionAgg {
    machine: Option<String>,
    machine_uid: Option<String>,
    first_ts: Option<String>,
    last_ts: Option<String>,
    /// An abort is never a completion. Why: #1627.
    terminal_ts: Option<String>,
    terminal_status: Option<RunStatus>,
    terminal_was_abort: bool,
    /// Its launch ended and left it Active, for a person to work or sign off. Why: #3760.
    left_active: bool,
    close: crate::run_lifecycle::CloseFold,
    ran: bool,
    session_ids: Vec<String>,
    last_key: Option<u64>,
    /// `None` before FLOW 2.2.0. Why: #3124.
    config_id: Option<String>,
}

impl FlowMissionAgg {
    fn fold_record(&mut self, v: &serde_json::Value) {
        let ts = v.get("ts").and_then(|t| t.as_str()).unwrap_or("");
        self.last_key = self.last_key.max(record_receive_key(v));
        self.ran |= is_of_a_run(v);
        if self.machine.is_none() {
            if let Some(m) = v.get("machine_id").and_then(|m| m.as_str()) {
                if !m.is_empty() {
                    self.machine = Some(m.to_string());
                    self.machine_uid = record_machine_uid(v);
                }
            }
        }
        if !ts.is_empty() {
            if self.first_ts.as_deref().map(|cur| ts < cur).unwrap_or(true) {
                self.first_ts = Some(ts.to_string());
            }
            if self.last_ts.as_deref().map(|cur| ts > cur).unwrap_or(true) {
                self.last_ts = Some(ts.to_string());
            }
        }
        self.fold_terminal(v, ts);
        self.fold_config_id(v);
        if let Some(sid) = v.get("session_id").and_then(|s| s.as_str()) {
            if !sid.is_empty() && !self.session_ids.iter().any(|s| s == sid) {
                self.session_ids.push(sid.to_string());
            }
        }
    }

    fn fold_config_id(&mut self, v: &serde_json::Value) {
        if self.config_id.is_some() || darkmux_flow::reader::action_of(v) != Some(FlowAction::MissionStart) {
            return;
        }
        if let Some(darkmux_flow::Payload::MissionStart(open)) = darkmux_flow::reader::payload_of(v) {
            self.config_id = open
                .0
                .get(darkmux_crew::lifecycle::MISSION_START_CONFIG_ID_KEY)
                .and_then(|c| c.as_str())
                .map(str::to_string);
        }
    }

    /// Never a `dispatch.*` bookend: that ends one role execution, not the run. Why: #3074.
    fn fold_terminal(&mut self, v: &serde_json::Value, ts: &str) {
        let Some(action) = darkmux_flow::reader::action_of(v) else { return };
        if !matches!(
            action,
            FlowAction::MissionClose | FlowAction::MissionAbort | FlowAction::RunComplete | FlowAction::RunError
        ) {
            return;
        }
        if action == FlowAction::RunComplete && leaves_its_mission_active(v) {
            self.left_active = true;
            return;
        }
        let Some(ending) = crate::run_lifecycle::ending_of_record(v) else { return };
        let bookend_terminal = matches!(action, FlowAction::RunComplete | FlowAction::RunError);
        self.close.fold(ts, ending, bookend_terminal);
        self.terminal_ts = self.close.close.as_ref().map(|(ts, _)| ts.clone());
        let ending = self.close.ending();
        self.terminal_status = ending.map(|e| e.status);
        // An abort ranks first and sticks. Why: #3089.
        self.terminal_was_abort |= ending.and_then(|e| e.reason) == Some(AbandonReason::Aborted)
            || matches!(action, FlowAction::MissionAbort);
    }
}

/// Only two launches end and leave their mission Active: one at a sign-off gate, which it names, and a freeform one,
/// which says nothing of how it ended. Any other `run.complete` ends the mission. Why: #3760.
fn leaves_its_mission_active(run_complete: &serde_json::Value) -> bool {
    let payload = darkmux_flow::reader::payload_of(run_complete);
    matches!(payload, Some(darkmux_flow::Payload::RunComplete(p)) if p.gate.is_some() || p.result_class.is_none())
}

fn flow_mission_status(agg: &FlowMissionAgg, sessions: &[&SessionAgg], now_ms: u64) -> RunStatus {
    if agg.terminal_ts.is_some() {
        // Why: #1627.
        return if agg.terminal_was_abort { RunStatus::Abandoned } else { agg.terminal_status.unwrap_or(RunStatus::Complete) };
    }
    if agg.left_active {
        return active_mission_status(sessions, now_ms).0;
    }
    if sessions.iter().any(|s| session_is_live(s, now_ms)) {
        RunStatus::Running
    } else {
        RunStatus::Abandoned
    }
}

fn build_flow_mission_index(
    flows_dir: &StdPath,
    fleet: impl Into<FleetRecords>,
    window_days: i64,
) -> HashMap<String, FlowMissionAgg> {
    let window = ScanWindow::within_days(window_days);
    let local = LocalRecords::Walk { dir: flows_dir, cutoff: &window.cutoff_date };
    build_flow_indexes_in(&local, fleet, &window, None, &PeerClocks::default()).1
}

/// The asker's `dispatch.route` decides where a run goes: alone, it makes no mission. Why: #4049.
pub(crate) fn is_of_a_run(v: &serde_json::Value) -> bool {
    darkmux_flow::reader::action_of(v) != Some(FlowAction::DispatchRoute)
}

fn fold_mission_record(idx: &mut HashMap<String, FlowMissionAgg>, v: &serde_json::Value) {
    let Some(mid) = v.get("mission_id").and_then(|m| m.as_str()) else {
        return;
    };
    if mid.is_empty() {
        return;
    }
    idx.entry(mid.to_string()).or_default().fold_record(v);
}

/// `tracked: false`; Running only while its sessions look live, so a sleeping peer never runs forever.
/// Why: #1705.
fn flow_mission_to_run(
    mission_id: &str,
    agg: &FlowMissionAgg,
    flow_index: &HashMap<String, SessionAgg>,
    now_ms: u64,
) -> Run {
    // Pairs, so `session_id` below knows which session won. Why: #1915.
    let sessions: Vec<(&str, &SessionAgg)> = agg
        .session_ids
        .iter()
        .filter_map(|s| flow_index.get(s.as_str()).map(|a| (s.as_str(), a)))
        .collect();
    let status_sessions = mission_status_sessions(mission_id, &sessions);
    let sessions_bare: Vec<&SessionAgg> = status_sessions.iter().map(|s| s.as_ref()).collect();
    let status = flow_mission_status(agg, &sessions_bare, now_ms);
    // `status` alone cannot tell the two `Abandoned` arms apart. Why: #1907.
    let abandoned_reason = if status == RunStatus::Abandoned {
        Some(if agg.terminal_was_abort { AbandonReason::Aborted } else { AbandonReason::NoTerminal })
    } else {
        None
    };
    let mut sessions_by_start: Vec<(&str, &SessionAgg)> = sessions
        .iter()
        .copied()
        .filter(|(_, s)| s.start_ts.is_some())
        .collect();
    sessions_by_start.sort_by(|(ia, a), (ib, b)| a.start_ts.cmp(&b.start_ts).then_with(|| ia.cmp(ib)));

    let mut sessions_fallback: Vec<(&str, &SessionAgg)> = sessions
        .iter()
        .copied()
        .filter(|(_, s)| s.start_ts.is_none())
        .collect();
    sessions_fallback.sort_by(|(ia, a), (ib, b)| {
        a.last_activity_ts
            .cmp(&b.last_activity_ts)
            .then_with(|| ia.cmp(ib))
    });

    let route = sessions_by_start
        .iter()
        .find_map(|(_, s)| s.endpoint.clone())
        .or_else(|| sessions_fallback.iter().find_map(|(_, s)| s.endpoint.clone()))
        .or_else(|| sessions.iter().find_map(|(_, s)| s.endpoint.clone()));
    let model = sessions_by_start
        .iter()
        .find_map(|(_, s)| s.model.clone())
        .or_else(|| sessions_fallback.iter().find_map(|(_, s)| s.model.clone()))
        .or_else(|| sessions.iter().find_map(|(_, s)| s.model.clone()));
    let role = sessions_by_start
        .iter()
        .filter(|(_, s)| !s.run_grain)
        .find_map(|(_, s)| s.role.clone())
        .or_else(|| sessions_by_start.iter().find_map(|(_, s)| s.role.clone()))
        .or_else(|| sessions_fallback.iter().filter(|(_, s)| !s.run_grain).find_map(|(_, s)| s.role.clone()))
        .or_else(|| sessions_fallback.iter().find_map(|(_, s)| s.role.clone()));
    // The representative rule `mission_to_run` uses, and only an unambiguous session.
    // Why: #1915, #1918.
    let session_id = earliest_by_start(&sessions)
        .filter(|(_, agg)| !agg.is_ambiguous())
        .map(|(sid, _)| sid.to_string());
    let (activity, activity_elapsed_ms) = activity_of(status, status_sessions.iter().map(|s| s.as_ref()));
    Run {
        id: mission_id.to_string(),
        kind: mission_run_kind(agg.config_id.as_deref(), false),
        status,
        machine: agg.machine.clone(),
        machine_uid: agg.machine_uid.clone(),
        route,
        role,
        model,
        started_ts: agg.first_ts.as_deref().and_then(parse_flow_ts),
        // Why: #1627.
        completed_ts: if agg.terminal_was_abort {
            None
        } else {
            agg.terminal_ts.as_deref().and_then(parse_flow_ts)
        },
        updated_ts: agg
            .terminal_ts
            .as_deref()
            .or(agg.last_ts.as_deref())
            .and_then(parse_flow_ts),
        tracked: false,
        dispatch_id: session_id,
        abandoned_reason,
        tokens: None,
        workload: None,
        verify_passed: None,
        relay: None,
        receive_key: agg.last_key.unwrap_or(0),
        not_reporting: false,
        activity,
        activity_elapsed_ms,
    }
}


fn classify_mission(mission: &Mission, phases_by_id: &HashMap<String, Phase>) -> (RunKind, Option<(Task, Step)>) {
    let shape = crew_of_one_shape(mission, phases_by_id);
    let kind = mission_run_kind(mission.spec.as_ref().map(|s| s.config_id.as_str()), shape.is_some());
    // A marker-driven Mission never borrows a crew-of-one shape's role or session. Why: #1508.
    let shape = if kind == RunKind::Dispatch { shape } else { None };
    (kind, shape)
}

/// The one kind decision, so the owning machine and a flow-only reader agree. Why: #3124.
fn mission_run_kind(config_id: Option<&str>, crew_of_one_shape: bool) -> RunKind {
    match config_id {
        Some("dispatch") => RunKind::Dispatch,
        Some(_) => RunKind::Mission,
        None if crew_of_one_shape => RunKind::Dispatch,
        None => RunKind::Mission,
    }
}

fn crew_of_one_shape(mission: &Mission, phases_by_id: &HashMap<String, Phase>) -> Option<(Task, Step)> {
    if mission.phase_ids.len() != 1 {
        return None;
    }
    let phase = phases_by_id.get(&mission.phase_ids[0])?;
    if phase.task_ids.len() != 1 {
        return None;
    }
    let tasks = darkmux_crew::lifecycle::load_tasks_for_phase(&mission.id, &phase.id).ok()?;
    if tasks.len() != 1 {
        return None;
    }
    let task = tasks.into_iter().next()?;
    if task.step_ids.len() != 1 {
        return None;
    }
    let steps = darkmux_crew::lifecycle::load_steps_for_phase(&mission.id, &phase.id).ok()?;
    let step = steps.into_iter().find(|s| s.task_id == task.id)?;
    Some((task, step))
}

fn build_mission_id_index(flow_index: &HashMap<String, SessionAgg>) -> HashMap<String, Vec<String>> {
    let mut idx: HashMap<String, Vec<String>> = HashMap::new();
    for (session_id, agg) in flow_index {
        if let Some(mid) = &agg.mission_id {
            idx.entry(mid.clone()).or_default().push(session_id.clone());
        }
    }
    // Read in id order: the map's iteration order is per-process. Why: #3067.
    for sessions in idx.values_mut() {
        sessions.sort();
    }
    idx
}

/// Raw candidates, before the ambiguity filter; `local_dispatch_status` draws the same pool.
/// Why: #2682.
fn mission_candidate_sessions<'a>(
    mission: &Mission,
    mission_id_index: &'a HashMap<String, Vec<String>>,
    flow_index: &'a HashMap<String, SessionAgg>,
) -> Vec<(&'a str, &'a SessionAgg)> {
    mission_id_index
        .get(&mission.id)
        .into_iter()
        .flatten()
        .filter_map(|sid| flow_index.get(sid).map(|agg| (sid.as_str(), agg)))
        .collect()
}

/// A durable `Mission.machine` names the mint host, so a mission on this disk has this daemon's uid;
/// without one, the uid comes from the representative session. Why: #3916.
fn mission_machine_uid(mission: &Mission, representative: Option<&SessionAgg>) -> Option<String> {
    if mission.machine.is_some() {
        return darkmux_hardware::machine_uid().map(str::to_string);
    }
    representative.and_then(|s| s.machine_uid.clone())
}

fn mission_to_run(
    mission: &Mission,
    kind: RunKind,
    shape: Option<&(Task, Step)>,
    mission_id_index: &HashMap<String, Vec<String>>,
    flow_index: &HashMap<String, SessionAgg>,
    now_ms: u64,
) -> Run {
    // The structural role never depends on flow retention. Why: #1508.
    let dispatch_role = shape.and_then(|(task, _)| task.role_id.clone());

    // Why: #1915, #2682.
    let sessions: Vec<(&str, &SessionAgg)> =
        mission_candidate_sessions(mission, mission_id_index, flow_index);

    // Every attribute and time on the row reads this one pool: half-filtering makes a row contradict
    // itself. Why: #2487.
    let unambiguous_sessions: Vec<(&str, &SessionAgg)> =
        sessions.iter().copied().filter(|(_, s)| !s.is_ambiguous()).collect();
    // The run's own session represents the row, else the earliest. Why: #1877.
    let run_sessions: Vec<(&str, &SessionAgg)> =
        unambiguous_sessions.iter().copied().filter(|(_, s)| s.run_grain).collect();
    let representative = earliest_by_start(&run_sessions).or_else(|| earliest_by_start(&unambiguous_sessions));
    // One route per row (the run page carries per-seat routing), from the unambiguous pool. Why: #2558.
    let routed = earliest_by_start(
        &unambiguous_sessions
            .iter()
            .copied()
            .filter(|(_, s)| s.endpoint.is_some())
            .collect::<Vec<_>>(),
    );

    // Role and model are attribute lookups: start-less sessions are dropped before the sort, and only
    // the unambiguous pool lends one. Why: #1877, #2487.
    let mut sessions_by_start: Vec<&SessionAgg> =
        unambiguous_sessions.iter().map(|(_, s)| *s).filter(|s| s.start_ts.is_some()).collect();
    sessions_by_start.sort_by(|a, b| a.start_ts.cmp(&b.start_ts));

    let mut sessions_fallback: Vec<(&str, &SessionAgg)> = unambiguous_sessions
        .iter()
        .copied()
        .filter(|(_, s)| s.start_ts.is_none())
        .collect();
    sessions_fallback.sort_by(|(ia, a), (ib, b)| {
        a.last_activity_ts
            .cmp(&b.last_activity_ts)
            .then_with(|| ia.cmp(ib))
    });

    // The run bookend never carries a model. Why: #1877.
    let model = sessions_by_start
        .iter()
        .find_map(|s| s.model.clone())
        .or_else(|| sessions_fallback.iter().find_map(|(_, s)| s.model.clone()));

    // The run bookend's `handle` is the config id, so an execution's role comes first. Why: #1877.
    // If dispatch.start has aged out, fall back to sessions that still have a role. Why: #3074.
    let role = dispatch_role
        .or_else(|| sessions_by_start.iter().filter(|s| !s.run_grain).find_map(|s| s.role.clone()))
        .or_else(|| sessions_by_start.iter().find_map(|s| s.role.clone()))
        .or_else(|| sessions_fallback.iter().filter(|(_, s)| !s.run_grain).find_map(|(_, s)| s.role.clone()))
        .or_else(|| sessions_fallback.iter().find_map(|(_, s)| s.role.clone()));

    // The durable `mission.machine` wins, then the representative session. Why: #1810, #2487.
    let machine = mission
        .machine
        .clone()
        .or_else(|| representative.and_then(|(_, s)| s.machine.clone()));
    let machine_uid = mission_machine_uid(mission, representative.map(|(_, s)| s));
    let route = routed.and_then(|(_, s)| s.endpoint.clone());
    let start_ts_str = representative.and_then(|(_, s)| s.start_ts.clone());
    // Filtered too: the terminal sets the first sort key. Why: #2487.
    let terminal_ts_str = unambiguous_sessions.iter().filter_map(|(_, s)| s.terminal_ts.clone()).max();
    // Why: #1915, #2487.
    let session_id = representative.map(|(sid, _)| sid.to_string());

    let started_ts = mission
        .started_ts
        .or_else(|| start_ts_str.as_deref().and_then(parse_flow_ts));
    // A shared session is read through this mission's own attempts, never refused. Why: #1979.
    let status_sessions = mission_status_sessions(&mission.id, &sessions);
    let sessions_bare: Vec<&SessionAgg> = status_sessions.iter().map(|s| s.as_ref()).collect();
    let status = mission_run_status(mission, &sessions_bare, now_ms);
    // One seat's terminal is no ending of a mission that goes on, or whose launch died. Why: #3762.
    let ended = mission.finalized_ts.is_some() || !matches!(status, RunStatus::Running | RunStatus::Abandoned);
    let completed_ts = mission
        .finalized_ts
        .or_else(|| terminal_ts_str.as_deref().and_then(parse_flow_ts))
        .filter(|_| ended);
    let last_activity_ts = newest_activity(unambiguous_sessions.iter().map(|(_, s)| *s));
    let updated_ts = completed_ts.or(last_activity_ts).or(started_ts).unwrap_or(mission.created_ts);
    let (activity, activity_elapsed_ms) = activity_of(status, sessions_bare.iter().copied());
    // Only `MissionStatus::Aborted` is a deliberate teardown. Why: #1907.
    let abandoned_reason = if status == RunStatus::Abandoned {
        Some(if mission_stopped_by_operator(mission) { AbandonReason::Aborted } else { AbandonReason::NoTerminal })
    } else {
        None
    };
    Run {
        id: mission.id.clone(),
        kind,
        status,
        machine,
        machine_uid,
        route,
        role,
        model,
        started_ts,
        completed_ts,
        // At last the mint time, so a planned mission never sorts below old runs. Why: #1584.
        updated_ts: Some(updated_ts),
        tracked: true,
        dispatch_id: session_id,
        abandoned_reason,
        tokens: None,
        workload: None,
        verify_passed: None,
        relay: None,
        receive_key: local_receive_key(updated_ts),
        not_reporting: false,
        activity,
        activity_elapsed_ms,
    }
}

fn newest_activity<'a>(sessions: impl IntoIterator<Item = &'a SessionAgg>) -> Option<u64> {
    sessions.into_iter().filter_map(|s| s.last_activity_ts.as_deref().and_then(parse_flow_ts)).max()
}

/// Cross-checked against its sessions: a crashed mission never stays Running, and the staleness
/// gate applies. Why: #1523, #1642.
fn mission_run_status(mission: &Mission, sessions: &[&SessionAgg], now_ms: u64) -> RunStatus {
    mission_run_status_and_evidence(mission, sessions, now_ms).0
}

/// A shared session through this mission's own attempts; its attributes stay refused. Why: #1918.
fn mission_status_sessions<'a>(mission_id: &str, sessions: &[(&str, &'a SessionAgg)]) -> Vec<Cow<'a, SessionAgg>> {
    sessions
        .iter()
        .filter_map(|(_, s)| if s.is_ambiguous() { s.for_mission(mission_id).map(Cow::Owned) } else { Some(Cow::Borrowed(*s)) })
        .collect()
}

/// What the sessions say of a mission still Active, one rule for its owner and for a peer that sees only its
/// records. `sessions` is not empty. Why: #3760.
fn active_mission_status(sessions: &[&SessionAgg], now_ms: u64) -> (RunStatus, Option<DispatchSessionEvidence>) {
    if sessions.iter().all(|s| s.terminal_status.is_some()) {
        // The most recent terminal decides, not `any()`. A same-session-id retry's later success is lost
        // upstream: a named gap. Why: #2748.
        let most_recent_terminal_is_abandoned = sessions
            .iter()
            .filter(|s| s.terminal_status.is_some())
            .max_by(|a, b| {
                let ts_cmp = a
                    .terminal_ts
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.terminal_ts.as_deref().unwrap_or(""));
                // A tie reads Abandoned: never hide a recorded abandonment. Why: #2748.
                ts_cmp.then_with(|| {
                    let a_abandoned = a.terminal_status == Some(RunStatus::Abandoned);
                    let b_abandoned = b.terminal_status == Some(RunStatus::Abandoned);
                    a_abandoned.cmp(&b_abandoned)
                })
            })
            .is_some_and(|s| s.terminal_status == Some(RunStatus::Abandoned));
        if most_recent_terminal_is_abandoned {
            // Why: #2682.
            return (RunStatus::Abandoned, Some(DispatchSessionEvidence::RecordedEnd));
        }
        if sessions.iter().any(|s| s.terminal_status == Some(RunStatus::Error)) {
            return (RunStatus::Error, None);
        }
        return (RunStatus::Running, None);
    }
    if sessions.iter().any(|s| session_is_live(s, now_ms)) {
        (RunStatus::Running, None)
    } else {
        (RunStatus::Abandoned, Some(DispatchSessionEvidence::StaleNoTerminal))
    }
}

/// The one place the judgment lives; `mission_run_status` wraps it. Why: #2682.
fn mission_run_status_and_evidence(
    mission: &Mission,
    sessions: &[&SessionAgg],
    now_ms: u64,
) -> (RunStatus, Option<DispatchSessionEvidence>) {
    match mission.status {
        // A status a newer darkmux wrote: never folded into a green or a red one. Why: #3035.
        MissionStatus::Unknown => (RunStatus::Unparseable, None),
        MissionStatus::Active => {
            let Some(started_ts) = mission.started_ts else {
                return (RunStatus::Planned, None);
            };
            if sessions.is_empty() {
                // No session was ever attributable: the verdict rests on the mission's own age. Why: #2682.
                let idle_ms = now_ms.saturating_sub(started_ts.saturating_mul(1_000));
                return if idle_ms <= stale_after_ms() {
                    (RunStatus::Running, None)
                } else {
                    (
                        RunStatus::Abandoned,
                        Some(DispatchSessionEvidence::NoAttributableSession),
                    )
                };
            }
            active_mission_status(sessions, now_ms)
        }
        // Never through the envelope: a killed run must not inherit a success. Why: #1627.
        MissionStatus::Aborted => (RunStatus::Abandoned, None),
        MissionStatus::Finalized => (mission_finalized_status(mission), None),
    }
}

fn mission_stopped_by_operator(mission: &Mission) -> bool {
    match mission.status {
        MissionStatus::Aborted => true,
        MissionStatus::Finalized => {
            matches!(darkmux_crew::lifecycle::load_envelope(&mission.id), Ok(Some(e)) if e.stop_reason.is_some())
        }
        MissionStatus::Active | MissionStatus::Unknown => false,
    }
}

fn mission_finalized_status(mission: &Mission) -> RunStatus {
    match darkmux_crew::lifecycle::load_envelope(&mission.id) {
            // An envelope this binary cannot read is never green; the error stays quiet per poll and doctor
            // names it. Why: #1881.
            Err(_) => RunStatus::Unparseable,
            // Why: #1564.
            Ok(None) => envelope_less_status(mission),
            Ok(Some(envelope)) => envelope_status(&envelope),
        }
}

/// Complete when it has no phases or any phase completed, else abandoned. Why: #1564.
fn envelope_less_status(mission: &Mission) -> RunStatus {
    let phases: Vec<Phase> = darkmux_crew::loader::load_phases()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.mission_id == mission.id)
        .collect();
    if phases.is_empty() || phases.iter().any(|p| p.status == PhaseStatus::Complete) {
        RunStatus::Complete
    } else {
        RunStatus::Abandoned
    }
}

fn envelope_status(envelope: &darkmux_crew::envelope::MissionEnvelope) -> RunStatus {
    // The operator's stop reads as the lifecycle rule reads its terminals, never as the envelope's error.
    // Why: #3158.
    if envelope.stop_reason.is_some() {
        return RunStatus::Abandoned;
    }
    // `Partial` already collapses into `Degraded`. Why: #1877.
    // An unrecognized status is `Unparseable`. Why: #1881.
    match envelope.status {
        MissionOutcomeStatus::Error | MissionOutcomeStatus::Degenerate => RunStatus::Error,
        MissionOutcomeStatus::Unknown => RunStatus::Unparseable,
        MissionOutcomeStatus::Degraded => RunStatus::Degraded,
        MissionOutcomeStatus::Clean => RunStatus::Complete,
    }
}

/// The same pool and judgment `run list` applies, so `mission status` never disagrees with it;
/// it loops the caller's missions, so local-only is structural. Why: #2682.
pub fn local_dispatch_status(
    missions: &[Mission],
    flows_dir: &StdPath,
    fleet: impl Into<FleetRecords>,
) -> HashMap<String, (RunStatus, Option<DispatchSessionEvidence>)> {
    let flow_index = build_flow_session_index(flows_dir, fleet, RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::cached());
    let mission_id_index = build_mission_id_index(&flow_index);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    missions
        .iter()
        .map(|mission| {
            let candidates = mission_candidate_sessions(mission, &mission_id_index, &flow_index);
            let status_sessions = mission_status_sessions(&mission.id, &candidates);
            let sessions_bare: Vec<&SessionAgg> = status_sessions.iter().map(|s| s.as_ref()).collect();
            let verdict = mission_run_status_and_evidence(mission, &sessions_bare, now_ms);
            (mission.id.clone(), verdict)
        })
        .collect()
}


fn lab_summary_to_run(
    summary: &LabRunSummary,
    machine: Option<String>,
    now_ms: u64,
    session: Option<LabSession>,
) -> Run {
    let (role, model, route) = lab_staffing_role_model_route(summary.staffing.as_ref());
    let status = lab_run_status(summary, now_ms, session);
    // Only a caught signal (`lifecycle_error` set) is an abort; the drop backstop stays `NoTerminal`.
    // Why: #2462.
    let interrupted_by_signal = summary.lifecycle_status
        == Some(darkmux_lab::lab::lifecycle::LifecycleStatus::Interrupted)
        && summary.lifecycle_error.is_some();
    let abandoned_reason = (status == RunStatus::Abandoned)
        .then_some(if interrupted_by_signal { AbandonReason::Aborted } else { AbandonReason::NoTerminal });
    Run {
        id: summary.dir.clone(),
        kind: RunKind::Lab,
        status,
        machine,
        machine_uid: darkmux_hardware::machine_uid().map(str::to_string),
        route,
        role,
        model,
        // The lifecycle record's start, written before the provider runs. Why: #2812.
        // A signal plus an I/O failure after `scores.json` can still read Abandoned with a completion. Why: #2462.
        started_ts: summary.lifecycle_started_at_ms.map(|ms| ms / 1000),
        completed_ts: if summary.finished && summary.mtime_ms > 0 {
            Some(summary.mtime_ms / 1000)
        } else {
            None
        },
        // `mtime_ms` is last active, never a completion; zero means no artifact. Why: #1584, #2812.
        updated_ts: (summary.mtime_ms > 0).then_some(summary.mtime_ms / 1000),
        tracked: true,
        // A running lab row opens its live session. Why: #2511.
        // A finished bench run has no representative session and keeps its scores page. Why: #2860.
        dispatch_id: if summary.finished { None } else { summary.session_id.clone() },
        abandoned_reason,
        tokens: None,
        workload: summary.workload.clone(),
        verify_passed: summary.verify_passed,
        relay: None,
        receive_key: local_receive_key(summary.mtime_ms / 1000),
        not_reporting: false,
        activity: None,
        activity_elapsed_ms: None,
    }
}

/// A session that ended is not a run that ended: the run verifies after its dispatch. Why: #3158.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LabSession {
    Live,
    Silent,
    Ended { at_ms: u64 },
}

impl LabSession {
    fn of(agg: &SessionAgg, now_ms: u64) -> Self {
        if agg.terminal_status.is_some() {
            let at_s = agg.terminal_ts.as_deref().or(agg.last_activity_ts.as_deref()).and_then(parse_flow_ts);
            LabSession::Ended { at_ms: at_s.map_or(0, |s| s.saturating_mul(1000)) }
        } else if session_is_live(agg, now_ms) {
            LabSession::Live
        } else {
            LabSession::Silent
        }
    }
}

/// Its own flow session outranks the artifact-mtime heuristic, which misreads providers that write
/// everything at the end. Why: #2812.
fn lab_run_status(summary: &LabRunSummary, now_ms: u64, session: Option<LabSession>) -> RunStatus {
    // The run's own terminal record wins; `Running` and `Unknown` fall through to staleness. Why: #1930.
    if let Some(status) = lab_own_verdict(summary) {
        return status;
    }

    // The run's own session answers liveness; an ended one restarts the quiet clock. Why: #2812, #3158.
    let last_alive_ms = match session {
        Some(LabSession::Live) => return RunStatus::Running,
        Some(LabSession::Silent) => return RunStatus::Abandoned,
        Some(LabSession::Ended { at_ms }) => summary.mtime_ms.max(at_ms),
        None => summary.mtime_ms,
    };
    // Unfinished is not running. Past twice the inactivity budget nothing live could have written the
    // newest artifact. Why: #1621.
    let idle_ms = now_ms.saturating_sub(last_alive_ms);
    if idle_ms > stale_after_ms() {
        return RunStatus::Abandoned;
    }
    RunStatus::Running
}

fn lab_own_verdict(summary: &LabRunSummary) -> Option<RunStatus> {
    use darkmux_lab::lab::lifecycle::LifecycleStatus as Lc;
    match summary.lifecycle_status {
        // `Complete` says the harness ran to the end; `run_ok` says how the dispatch did. Why: #2860.
        Some(Lc::Complete) => return Some(settled_lab_status(summary)),
        Some(Lc::Error) => return Some(RunStatus::Error),
        Some(Lc::Interrupted) => return Some(RunStatus::Abandoned),
        // A manifest is written only at the end, so its `ok` is terminal too. Why: #2860.
        None if summary.run_ok.is_some() => return Some(settled_lab_status(summary)),
        _ => {}
    }
    summary.finished.then_some(if summary.degenerate { RunStatus::Error } else { RunStatus::Complete })
}

/// An escalation first: the runtime exits non-zero after one. Why: #2860.
fn settled_lab_status(summary: &LabRunSummary) -> RunStatus {
    if summary.escalation.is_some() {
        RunStatus::Escalated
    } else if summary.degenerate || summary.run_ok == Some(false) {
        RunStatus::Error
    } else {
        RunStatus::Complete
    }
}

/// Twice the runtime's inactivity budget; a `0` budget is unbounded. Why: #1621, #3074.
pub(crate) fn stale_after_ms() -> u64 {
    match darkmux_types::config_access::inactivity_timeout_seconds() {
        0 => UNBOUNDED_STALE_AFTER_MS,
        seconds => seconds.saturating_mul(2_000),
    }
}

/// `Number.MAX_SAFE_INTEGER`, so the value survives the JSON wire exactly.
pub(crate) const UNBOUNDED_STALE_AFTER_MS: u64 = (1 << 53) - 1;

/// A wait silent this long past its resume time has lost its process. Why: #2902.
pub(crate) const BUDGET_WAIT_GRACE_MS: u64 = 60_000;

/// Two session-beat TTLs, so a run that just started never reads dead. Why: #3125.
pub(crate) const BEAT_GONE_GRACE_MS: u64 = 2 * darkmux_flow::session_presence::DEFAULT_TTL_SECS * 1_000;

/// The lifecycle policy every `/runs` row is judged by, published on the
/// response so the viewer judges flow sessions by the same numbers
/// (`ui/src/lib/lifecycle.ts`, one spec in `tests/lifecycle/cases.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct RunsPolicy {
    /// [`stale_after_ms`]: twice the runtime's inactivity budget.
    #[cfg_attr(test, ts(type = "number"))]
    pub stale_after_ms: u64,
    /// [`BUDGET_WAIT_GRACE_MS`].
    #[cfg_attr(test, ts(type = "number"))]
    pub budget_wait_grace_ms: u64,
}

pub fn runs_policy() -> RunsPolicy {
    RunsPolicy { stale_after_ms: stale_after_ms(), budget_wait_grace_ms: BUDGET_WAIT_GRACE_MS }
}

/// Local and today's file only: sampler cadence is per machine, and each tick reads one small file.
/// Why: #2413.
pub(crate) fn any_dispatch_live_locally(now_ms: u64, max_age_ms: u64) -> bool {
    any_dispatch_live_in(&darkmux_types::config_access::flows_dir(), &darkmux_flow::day_utc_now(), now_ms, max_age_ms)
}

fn any_dispatch_live_in(dir: &std::path::Path, day: &str, now_ms: u64, max_age_ms: u64) -> bool {
    let path = dir.join(format!("{day}.jsonl"));
    let mut last_activity_ms: HashMap<String, u64> = HashMap::new();
    // Open only from its own bookend start to its own terminal, never from presence. Why: #2413.
    let mut open: HashSet<String> = HashSet::new();
    let walked = darkmux_flow::reader::for_each_utf8_line(&path, |line| {
        if let Some(rec) = darkmux_flow::reader::parse_record(line) {
            if let (Some(sid), Some(ts_secs)) = (rec.session_id.clone(), parse_flow_ts(&rec.ts)) {
                let ts_ms = ts_secs.saturating_mul(1000);
                let edge = rec.action.bookend().map(|b| b.edge);
                if edge == Some(Edge::Start) {
                    open.insert(sid.clone());
                    last_activity_ms.insert(sid, ts_ms);
                } else if edge.is_some_and(Edge::is_terminal) {
                    open.remove(&sid);
                } else if open.contains(&sid) {
                    last_activity_ms.insert(sid, ts_ms);
                }
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    if walked.is_err() {
        return false;
    }
    open.into_iter()
        .any(|sid| last_activity_ms.get(&sid).is_some_and(|ts| now_ms.saturating_sub(*ts) <= max_age_ms))
}

/// The one liveness decision every `/runs` source shares; a terminal always wins, and a gone beat
/// is not life. Why: #1642, #3125.
fn session_is_live(agg: &SessionAgg, now_ms: u64) -> bool {
    agg.terminal_status.is_none()
        && !bookend_beat_gone(agg, now_ms)
        && crate::run_lifecycle::quiet_clock_live(
            agg.last_activity_ts.as_deref(),
            agg.wait_until_ms,
            agg.clock_now_ms.unwrap_or(now_ms),
            stale_after_ms(),
        )
}

/// Only a session whose start promised its beat is judged by it: a beat never there never stopped.
/// Why: #3125.
fn bookend_beat_gone(agg: &SessionAgg, now_ms: u64) -> bool {
    agg.beat_lost
        && agg.beats_promised
        && agg.has_start
        && !crate::run_lifecycle::quiet_clock_live(
            agg.last_activity_ts.as_deref(),
            None,
            agg.clock_now_ms.unwrap_or(now_ms),
            BEAT_GONE_GRACE_MS,
        )
}

fn lab_staffing_role_model_route(
    staffing: Option<&darkmux_lab::lab::review::StaffingSnapshot>,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(staffing) = staffing else {
        return (None, None, None);
    };
    let seat = staffing.judge.as_ref().or_else(|| staffing.probes.first());
    let role = seat.and_then(|s| s.role_id.clone());
    let model = seat.map(|s| s.model.clone());
    let route = staffing
        .judge
        .as_ref()
        .filter(|s| s.unmanaged)
        .or_else(|| staffing.probes.iter().find(|s| s.unmanaged))
        .and_then(|s| s.endpoint.clone());
    (role, model, route)
}


/// A bound, or `/runs` re-parses the whole archive per request. Tracked runs outlive it but lose
/// flow-derived route and model. Why: #1523, #1810.
const RUNS_FLOW_SCAN_WINDOW_DAYS: i64 = 14;

/// `--since` widens the day-file cutoff, never shrinks it below the default window. Why: #2902.
#[derive(Debug, Clone)]
pub(crate) struct ScanWindow {
    cutoff_date: String,
    since_iso: Option<String>,
}

impl ScanWindow {
    pub(crate) fn default_window() -> Self {
        Self::within_days(RUNS_FLOW_SCAN_WINDOW_DAYS)
    }

    pub(crate) fn within_days(window_days: i64) -> Self {
        Self { cutoff_date: cutoff_date_string(window_days), since_iso: None }
    }

    pub(crate) fn since(since_secs: u64) -> Self {
        let since_iso = crate::usage_sum::iso_from_epoch(since_secs);
        let default_cutoff = cutoff_date_string(RUNS_FLOW_SCAN_WINDOW_DAYS);
        let since_day = since_iso[..10].to_string();
        Self { cutoff_date: since_day.min(default_cutoff), since_iso: Some(since_iso) }
    }

    fn since_label(&self) -> String {
        self.since_iso.clone().unwrap_or_else(|| format!("{}T00:00:00Z", self.cutoff_date))
    }

    fn holds(&self, v: &serde_json::Value) -> bool {
        match v.get("ts").and_then(|t| t.as_str()) {
            Some(ts) if ts.len() >= 10 => ts[..10] >= self.cutoff_date[..],
            _ => true,
        }
    }
}

fn record_machine_uid(v: &serde_json::Value) -> Option<String> {
    v.get("machine_uid").and_then(|u| u.as_str()).filter(|u| !u.is_empty()).map(str::to_string)
}

#[derive(Debug, Default, Clone)]
struct SessionAgg {
    last_key: Option<u64>,
    mission_id: Option<String>,
    /// A set, not a counter: one mission's many steps share a session. It detects a write-side defect,
    /// never repairs it. Why: #1918.
    mission_ids_seen: HashSet<String>,
    role: Option<String>,
    model: Option<String>,
    machine: Option<String>,
    machine_uid: Option<String>,
    /// A run's own session: its `handle` is the launched config id, not a role. Why: #1877.
    run_grain: bool,
    /// From any execution bookend: the review pipeline stamps `endpoint` only on the terminal. Why: #1518.
    endpoint: Option<String>,
    has_start: bool,
    start_ts: Option<String>,
    terminal_status: Option<RunStatus>,
    terminal_ts: Option<String>,
    /// Any record, not just lifecycle ones: heartbeats are the proof of work. Why: #1642.
    last_activity_ts: Option<String>,
    /// A quiet peer session is judged against its own machine's clock, never this daemon's. Why: #3017.
    clock_now_ms: Option<u64>,
    /// Why: #3125.
    beat_lost: bool,
    /// Read from the records alone, so every process reaches the same verdict. Why: #3125.
    beats_promised: bool,
    /// Why: #2902.
    has_wait: bool,
    wait_until_ms: Option<u64>,
    stopped_by_operator: bool,
    /// (#3467) Its current attempt is starting its model: for how long, ms.
    model_starting: Option<u64>,
    /// (#3504) Its current attempt is queued: for how long, ms.
    queued: Option<u64>,
    lifecycle: crate::run_lifecycle::RunFold,
}

impl SessionAgg {
    fn settle(&mut self) {
        self.lifecycle.seal();
        let latest = self.lifecycle.latest().cloned().or_else(|| self.lifecycle.recorded_end(None));
        self.settle_from(latest.as_ref());
    }

    /// From this mission's own latest attempt, so no other mission's activity or terminal reaches it.
    /// Why: #1918.
    fn for_mission(&self, mission: &str) -> Option<SessionAgg> {
        let attempt = self.lifecycle.latest_of(mission).cloned().or_else(|| self.lifecycle.recorded_end(Some(mission)))?;
        let mut scoped = self.clone();
        scoped.settle_from(Some(&attempt));
        Some(scoped)
    }

    fn settle_from(&mut self, attempt: Option<&crate::run_lifecycle::Attempt>) {
        let Some(a) = attempt else { return };
        let ending = a.ending();
        self.has_start = a.has_start;
        self.has_wait = a.waited;
        self.start_ts = a.start_ts.clone();
        self.last_activity_ts = a.last_activity_ts.clone();
        self.wait_until_ms = a.wait_until_ms;
        self.terminal_status = ending.map(|e| e.status);
        self.terminal_ts = a.fold.close.as_ref().map(|(ts, _)| ts.clone());
        self.stopped_by_operator = ending.and_then(|e| e.reason) == Some(AbandonReason::Aborted);
        self.model_starting = a.starting_model();
        self.queued = a.queued();
    }

    /// More than one mission: never a drill target, since an inert row beats opening someone else's
    /// work. Why: #1918.
    fn is_ambiguous(&self) -> bool {
        self.mission_ids_seen.len() > 1
    }
}

/// Local day files and the fleet stream under one window. Why: #1705.
fn build_flow_session_index(
    flows_dir: &StdPath,
    fleet: impl Into<FleetRecords>,
    window_days: i64,
    peers: &PeerClocks,
) -> HashMap<String, SessionAgg> {
    let window = ScanWindow::within_days(window_days);
    let local = LocalRecords::Walk { dir: flows_dir, cutoff: &window.cutoff_date };
    build_flow_indexes_in(&local, fleet, &window, None, peers).0
}

/// One walk feeds both indexes and the usage fold. Why: #2891, #2902.
fn build_flow_indexes_in(
    local: &LocalRecords<'_>,
    fleet: impl Into<FleetRecords>,
    window: &ScanWindow,
    mut usage: Option<&mut crate::usage_sum::UsageFold>,
    peers: &PeerClocks,
) -> (HashMap<String, SessionAgg>, HashMap<String, FlowMissionAgg>) {
    let mut idx: HashMap<String, SessionAgg> = HashMap::new();
    let mut missions: HashMap<String, FlowMissionAgg> = HashMap::new();

    // Fleet first, then local minus what the fleet supplied. Why: #1705.
    // The fleet obeys the same window: lazy `MAXLEN` trimming keeps month-old records. Why: #1707.
    let within_window = |v: &serde_json::Value| -> bool { window.holds(v) };
    let fleet: FleetRecords = fleet.into();

    let fleet_seen: HashSet<RecordIdentity> =
        fleet.iter().filter(|r| within_window(r.value())).map(FleetRecord::identity).collect();
    let mut fold = |v: &serde_json::Value| {
        fold_session_record(&mut idx, v);
        fold_mission_record(&mut missions, v);
        if let Some(u) = usage.as_deref_mut() {
            u.add(v);
        }
    };
    for v in fleet.values().filter(|v| within_window(v)) {
        fold(v);
    }
    local.for_each(|v| {
        if !fleet_seen.is_empty() && fleet_seen.contains(&RecordIdentity::of(v)) {
            return;
        }
        fold(v);
    });
    missions.retain(|_, agg| agg.ran);
    settle_session_index(&mut idx);
    peers.apply(&mut idx);
    (idx, missions)
}

/// The beat interval: a beat cannot change faster than it is written. Why: #3017.
const PEER_CLOCKS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(darkmux_flow::presence::DEFAULT_BEAT_INTERVAL_SECS);

#[derive(Default, Clone)]
struct PeerClocks {
    now_ms: HashMap<String, u64>,
    /// `None` when presence is off or the read failed: no session is judged by its beat. Why: #3125.
    live_sessions: Option<HashSet<String>>,
}

impl PeerClocks {
    fn read() -> Self {
        let Some(url) = crate::presence_hub_url() else { return Self::default() };
        let (beats, _) = crate::machine_beats(&url, crate::PresenceRead::ROUTE);
        // A failed read knows nothing (`None`), never that every beat is gone. Why: #3125.
        let (sessions, state) = crate::session_beats(&url, crate::PresenceRead::ROUTE);
        let live_sessions = matches!(state, crate::source_state::SourceState::Ok)
            .then(|| sessions.into_iter().map(|b| b.session_id).collect());
        Self { live_sessions, ..Self::from_beats(&beats) }
    }

    /// Each read is a Redis SCAN plus a GET per machine. Why: #3017.
    fn cached() -> Self {
        static CACHE: std::sync::Mutex<Option<(std::time::Instant, PeerClocks)>> = std::sync::Mutex::new(None);
        Self::cached_in(&CACHE, std::time::Instant::now(), Self::read)
    }

    fn cached_in(
        cache: &std::sync::Mutex<Option<(std::time::Instant, PeerClocks)>>,
        now: std::time::Instant,
        read: impl FnOnce() -> Self,
    ) -> Self {
        let mut slot = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, clocks)) = slot.as_ref() {
            if now.saturating_duration_since(*at) < PEER_CLOCKS_CACHE_TTL {
                return clocks.clone();
            }
        }
        let fresh = read();
        *slot = Some((now, fresh.clone()));
        fresh
    }

    fn from_beats(beats: &[darkmux_flow::presence::PresenceBeat]) -> Self {
        Self {
            now_ms: beats.iter().map(|b| (b.machine_uid.to_ascii_lowercase(), b.beat_ts_ms)).collect(),
            ..Self::default()
        }
    }

    /// An absent machine beat is `not reporting`, never an ending: its beats may be unwritable.
    /// Why: #3125.
    fn apply(&self, idx: &mut HashMap<String, SessionAgg>) {
        let mine = darkmux_hardware::machine_uid().map(str::to_ascii_lowercase);
        for (session_id, agg) in idx.iter_mut() {
            let Some(uid) = agg.machine_uid.as_deref().map(str::to_ascii_lowercase) else { continue };
            let own = mine.as_deref() == Some(uid.as_str());
            if !own {
                agg.clock_now_ms = self.now_ms.get(&uid).copied();
            }
            let reporting = self.now_ms.contains_key(&uid);
            agg.beat_lost = reporting && self.live_sessions.as_ref().is_some_and(|live| !live.contains(session_id));
        }
    }
}

fn fold_session_record(idx: &mut HashMap<String, SessionAgg>, v: &serde_json::Value) {
    let Some(session_id) = v.get("session_id").and_then(|s| s.as_str()) else {
        return;
    };
    if session_id.is_empty() {
        return;
    }
    let agg = idx.entry(session_id.to_string()).or_default();
    agg.last_key = agg.last_key.max(record_receive_key(v));

    if agg.mission_id.is_none() {
        if let Some(mid) = v.get("mission_id").and_then(|m| m.as_str()) {
            if !mid.is_empty() {
                agg.mission_id = Some(mid.to_string());
            }
        }
    }
    // Every distinct mission id, unconditionally. Why: #1918.
    if let Some(mid) = v.get("mission_id").and_then(|m| m.as_str()) {
        if !mid.is_empty() {
            agg.mission_ids_seen.insert(mid.to_string());
        }
    }
    if agg.role.is_none() {
        if let Some(handle) = v.get("handle").and_then(|h| h.as_str()) {
            if !handle.is_empty() {
                agg.role = Some(handle.to_string());
            }
        }
    }
    if agg.model.is_none() {
        if let Some(model) = v.get("model").and_then(|m| m.as_str()) {
            if !model.is_empty() {
                agg.model = Some(model.to_string());
            }
        }
    }
    if agg.machine.is_none() {
        if let Some(mach) = v.get("machine_id").and_then(|m| m.as_str()) {
            if !mach.is_empty() {
                agg.machine = Some(mach.to_string());
                agg.machine_uid = record_machine_uid(v);
            }
        }
    }
    let action = darkmux_flow::reader::action_of(v);
    let ts = v.get("ts").and_then(|t| t.as_str()).unwrap_or("");
    let grain = action.as_ref().and_then(FlowAction::bookend).map(|b| b.grain);
    agg.run_grain |= grain == Some(Grain::Run);

    // Why: #1518.
    if agg.endpoint.is_none() && grain == Some(Grain::Execution) {
        if let Some(ep) = execution_endpoint(v) {
            agg.endpoint = Some(ep);
        }
    }

    agg.beats_promised |= start_promises_beat(v);
    let mission = v.get("mission_id").and_then(|m| m.as_str()).filter(|m| !m.is_empty());
    agg.lifecycle.fold(action.as_ref(), mission, ts, v);
}

fn start_promises_beat(v: &serde_json::Value) -> bool {
    use darkmux_flow::Payload;
    match darkmux_flow::reader::payload_of(v) {
        Some(Payload::DispatchStart(p)) => p.beats,
        Some(Payload::RunStart(p)) => p.beats,
        _ => false,
    }
}

fn execution_endpoint(v: &serde_json::Value) -> Option<String> {
    use darkmux_flow::Payload;
    let endpoint = match darkmux_flow::reader::payload_of(v)? {
        Payload::DispatchStart(p) => p.endpoint,
        Payload::DispatchComplete(p) | Payload::DispatchError(p) => p.endpoint,
        _ => None,
    };
    endpoint.filter(|e| !e.is_empty())
}

fn settle_session_index(idx: &mut HashMap<String, SessionAgg>) {
    for agg in idx.values_mut() {
        agg.settle();
    }
}

/// The winning id comes from the same comparison that picks the agg; a `None` start is never
/// earliest. Why: #1915.
fn earliest_by_start<'a>(sessions: &[(&'a str, &'a SessionAgg)]) -> Option<(&'a str, &'a SessionAgg)> {
    sessions
        .iter()
        .copied()
        .filter(|(_, s)| s.start_ts.is_some())
        .min_by(|(ia, a), (ib, b)| a.start_ts.cmp(&b.start_ts).then_with(|| ia.cmp(ib)))
        .or_else(|| sessions.iter().copied().min_by_key(|(id, _)| *id))
}

/// One untracked Dispatch row per unclaimed session that opened a dispatch; a terminal always wins
/// over the staleness gate. Why: #1642.
fn ghost_runs(
    flow_index: &HashMap<String, SessionAgg>,
    known_mission_ids: &HashSet<String>,
    known_session_ids: &HashSet<String>,
    remote_mission_ids: &HashSet<String>,
    now_ms: u64,
) -> Vec<Run> {
    let mut out = Vec::new();
    for (session_id, agg) in flow_index {
        if !agg.has_start && !agg.has_wait {
            continue;
        }
        if known_session_ids.contains(session_id) {
            continue;
        }
        if let Some(mid) = &agg.mission_id {
            if known_mission_ids.contains(mid) {
                continue;
            }
            // Why: #1705.
            if remote_mission_ids.contains(mid) {
                continue;
            }
        }
        let status = agg.terminal_status.unwrap_or_else(|| {
            if session_is_live(agg, now_ms) {
                RunStatus::Running
            } else {
                RunStatus::Abandoned
            }
        });
        // No per-dispatch abort exists, so an Abandoned ghost means no ending recorded. Why: #1907.
        let abandoned_reason = (status == RunStatus::Abandoned).then_some(if agg.stopped_by_operator {
            AbandonReason::Aborted
        } else {
            AbandonReason::NoTerminal
        });
        let (activity, activity_elapsed_ms) = activity_of(status, [agg]);
        out.push(Run {
            id: session_id.clone(),
            kind: RunKind::Dispatch,
            status,
            machine: agg.machine.clone(),
            machine_uid: agg.machine_uid.clone(),
            route: agg.endpoint.clone(),
            role: agg.role.clone(),
            model: agg.model.clone(),
            started_ts: agg.start_ts.as_deref().and_then(parse_flow_ts),
            completed_ts: agg.terminal_ts.as_deref().and_then(parse_flow_ts),
            // Why: #1584, #3762.
            updated_ts: agg
                .terminal_ts
                .as_deref()
                .and_then(parse_flow_ts)
                .or_else(|| newest_activity([agg])),
            tracked: false,
            // Carried beside `id` so every kind obeys one drill rule; an ambiguous ghost is itself a finding.
            // Why: #1915, #1918.
            dispatch_id: if agg.is_ambiguous() { None } else { Some(session_id.clone()) },
            abandoned_reason,
            tokens: None,
            workload: None,
            verify_passed: None,
            relay: run_relay(session_id),
            receive_key: agg.last_key.unwrap_or(0),
            not_reporting: false,
            activity,
            activity_elapsed_ms,
        });
    }
    out
}

/// The one place `runs.rs` reads the relay grammar. Why: #3016.
fn run_relay(session_id: &str) -> Option<RunRelay> {
    use darkmux_types::session_id::{SessionId, SessionKind};
    if !session_id.contains(".relay.") {
        return None;
    }
    match SessionId::parse(session_id).ok()?.kind() {
        SessionKind::Relay { sender, peer } => {
            Some(RunRelay { asked_on_machine: peer.clone(), sender_run: sender.mission_id().map(str::to_string) })
        }
        _ => None,
    }
}


/// Records no index folds are not kept by the store. Why: #2891.
fn feeds_runs_index(v: &serde_json::Value) -> bool {
    let named = |key: &str| v.get(key).and_then(|x| x.as_str()).is_some_and(|s| !s.is_empty());
    named("session_id") || named("mission_id") || crate::usage_sum::is_usage_record(v)
}

/// Reads the store as the next build would, so that build finds nothing new on disk. Why: #3534.
pub(crate) fn hash_daemon_runs_records(flows_dir: &StdPath, h: &mut impl std::hash::Hasher) {
    RUNS_FLOW_RECORDS.read(flows_dir, &ScanWindow::default_window().cutoff_date).hash_into(h);
}

/// Not a TTL cache: each read stats every file, so a fresh record is in the next build. Why: #2891.
static RUNS_FLOW_RECORDS: FlowRecordStore = FlowRecordStore::new(feeds_runs_index);

enum LocalRecords<'a> {
    Walk { dir: &'a StdPath, cutoff: &'a str },
    Kept(WindowRecords),
}

impl<'a> LocalRecords<'a> {
    fn of(store: Option<&FlowRecordStore>, dir: &'a StdPath, window: &'a ScanWindow) -> Self {
        match store {
            Some(store) => LocalRecords::Kept(store.read(dir, &window.cutoff_date)),
            None => LocalRecords::Walk { dir, cutoff: &window.cutoff_date },
        }
    }

    fn for_each(&self, mut visit: impl FnMut(&serde_json::Value)) {
        match self {
            LocalRecords::Walk { dir, cutoff } => for_each_flow_record_from(dir, cutoff, |v| {
                visit(v);
                std::ops::ControlFlow::Continue(())
            }),
            LocalRecords::Kept(records) => records.for_each(visit),
        }
    }
}

/// Bounded for `/runs` only: the replay routes keep reading a run's complete history. Why: #1523.
fn for_each_flow_record_from(
    flows_dir: &StdPath,
    cutoff: &str,
    mut visit: impl FnMut(&serde_json::Value) -> std::ops::ControlFlow<()>,
) {
    let Ok(entries) = std::fs::read_dir(flows_dir) else {
        return;
    };
    let mut day_files: Vec<std::path::PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else { continue };
        let Some(date) = name.strip_suffix(".jsonl") else {
            continue;
        };
        if date.len() != 10 || date < cutoff {
            continue;
        }
        day_files.push(entry.path());
    }
    day_files.sort();
    for path in day_files {
        if matches!(darkmux_flow::reader::for_each_record(&path, |v| visit(v)), Ok(std::ops::ControlFlow::Break(()))) {
            return;
        }
    }
}

fn cutoff_date_string(window_days: i64) -> String {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let cutoff_days = now_secs.div_euclid(86_400) - window_days;
    let (y, m, d) = civil_from_days(cutoff_days);
    format!("{y:04}-{m:02}-{d:02}")
}


/// `ms * 1024 + seq`, the same number `parseHubId` in the viewer makes. Why: #3017.
fn hub_key(id: &str) -> Option<u64> {
    let (ms, seq) = id.split_once('-')?;
    Some(ms.parse::<u64>().ok()?.checked_mul(1024)? + seq.parse::<u64>().ok()?.min(1023))
}

/// A record the hub never saw was written by this machine. Why: #3017.
fn record_receive_key(v: &serde_json::Value) -> Option<u64> {
    if let Some(k) = v.get("hub_id").and_then(|h| h.as_str()).and_then(hub_key) {
        return Some(k);
    }
    v.get("ts").and_then(|t| t.as_str()).and_then(parse_flow_ts).map(local_receive_key)
}

fn local_receive_key(secs: u64) -> u64 {
    secs * 1000 * 1024
}

pub(crate) fn parse_flow_ts(ts: &str) -> Option<u64> {
    darkmux_flow::parse_ts_utc(ts).and_then(|secs| u64::try_from(secs).ok())
}

/// The inverse of `darkmux_flow::days_from_civil` (Howard Hinnant's algorithm, public domain).
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z / 146_097 } else { (z - 146_096) / 146_097 };
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

pub(crate) fn day_string_from_epoch_ms(ms: u64) -> String {
    let days = (ms / 1000 / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The machine-scoped sample carries no `session_id`, so a run joins it by time. Why: #2413.
pub(crate) fn is_host_sample_in_window(v: &serde_json::Value, machine_uid: &str, start_ms: u64, end_ms: u64) -> bool {
    if darkmux_flow::reader::action_of(v) != Some(FlowAction::MachineTelemetry) {
        return false;
    }
    if v.get("machine_uid").and_then(|m| m.as_str()) != Some(machine_uid) {
        return false;
    }
    let Some(ts_ms) = v
        .get("ts")
        .and_then(|t| t.as_str())
        .and_then(parse_flow_ts)
        .map(|secs| secs.saturating_mul(1000))
    else {
        return false;
    };
    ts_ms >= start_ms && ts_ms <= end_ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_crew::envelope::{MissionEnvelope, MissionOutcomeStatus};
    use darkmux_crew::types::{MissionSpec, NodeStatus, PhaseStatus};
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn run_status_as_str_is_the_serde_name() {
        for st in [
            RunStatus::Planned,
            RunStatus::Running,
            RunStatus::Complete,
            RunStatus::Degraded,
            RunStatus::Error,
            RunStatus::Escalated,
            RunStatus::Abandoned,
            RunStatus::Unparseable,
        ] {
            assert_eq!(serde_json::to_value(st).unwrap(), serde_json::json!(st.as_str()));
        }
    }


    #[test]
    fn parse_flow_ts_epoch_zero() {
        assert_eq!(parse_flow_ts("1970-01-01T00:00:00Z"), Some(0));
    }


    fn host_sample(machine_uid: &str, ts: &str) -> serde_json::Value {
        serde_json::json!({ "action": "machine.telemetry", "machine_uid": machine_uid, "ts": ts })
    }

    #[test]
    fn is_host_sample_in_window_true_when_machine_and_time_match() {
        let v = host_sample("m-1", "1970-01-01T00:00:05Z");
        assert!(is_host_sample_in_window(&v, "m-1", 0, 10_000));
    }

    #[test]
    fn is_host_sample_in_window_false_for_a_different_machine() {
        let v = host_sample("m-2", "1970-01-01T00:00:05Z");
        assert!(!is_host_sample_in_window(&v, "m-1", 0, 10_000));
    }

    #[test]
    fn is_host_sample_in_window_false_outside_the_time_bounds() {
        let before = host_sample("m-1", "1970-01-01T00:00:00Z");
        let after = host_sample("m-1", "1970-01-01T00:00:20Z");
        assert!(!is_host_sample_in_window(&before, "m-1", 5_000, 10_000));
        assert!(!is_host_sample_in_window(&after, "m-1", 5_000, 10_000));
    }

    #[test]
    fn is_host_sample_in_window_false_for_a_non_telemetry_action() {
        let v = serde_json::json!({ "action": "dispatch.start", "machine_uid": "m-1", "ts": "1970-01-01T00:00:05Z" });
        assert!(!is_host_sample_in_window(&v, "m-1", 0, 10_000));
    }

    #[test]
    fn parse_flow_ts_known_reference_point() {
        assert_eq!(parse_flow_ts("2000-01-01T00:00:00Z"), Some(946_684_800));
    }

    #[test]
    fn parse_flow_ts_round_trips_through_the_real_emitter() {
        let now = darkmux_flow::ts_utc_now();
        let parsed = parse_flow_ts(&now).expect("a freshly-emitted ts must parse");
        let actual = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Second precision and two calls apart: allow a little drift.
        assert!(actual.abs_diff(parsed) <= 3, "parsed={parsed} actual={actual}");
    }

    #[test]
    fn parse_flow_ts_rejects_malformed_input() {
        assert_eq!(parse_flow_ts(""), None);
        assert_eq!(parse_flow_ts("not-a-timestamp"), None);
        assert_eq!(parse_flow_ts("2026-07-24T12:34:56"), None); // missing Z
        assert_eq!(parse_flow_ts("2026-13-01T00:00:00Z"), None); // bad month
    }

    #[test]
    fn civil_from_days_is_the_exact_inverse_of_flows_days_from_civil() {
        let cases: &[(i64, i64, i64)] = &[
            (1970, 1, 1),
            (2000, 1, 1),
            (2000, 2, 29), // leap day
            (2024, 2, 29), // leap day
            (2023, 3, 1),  // day after a non-leap Feb
            (2026, 7, 24),
            (2026, 12, 31),
            (2027, 1, 1),
        ];
        for &(y, m, d) in cases {
            let days = darkmux_flow::days_from_civil(y, m, d);
            let (ry, rm, rd) = civil_from_days(days);
            assert_eq!((ry, rm as i64, rd as i64), (y, m, d), "round-trip failed for {y:04}-{m:02}-{d:02}");
        }
    }


    /// Pins every darkmux write destination: a test once wrote fake records into a real flow day file.
    /// Why: #2697.
    type CrewGuard = darkmux_types::test_isolation::IsolatedState;

    /// Why: #2698.
    type InactivityBudgetGuard = darkmux_types::test_isolation::InactivityBudget;

    fn now_unix() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Never a literal date: the scan window would age it out.
    fn today() -> String {
        darkmux_flow::day_utc_now()
    }

    fn write_day_file(dir: &StdPath, date: &str, lines: &[serde_json::Value]) {
        let mut f = std::fs::File::create(dir.join(format!("{date}.jsonl"))).unwrap();
        for line in lines {
            writeln!(f, "{}", serde_json::to_string(line).unwrap()).unwrap();
        }
    }


    #[test]
    fn any_dispatch_live_is_false_with_no_flows_dir_at_all() {
        let tmp = TempDir::new().unwrap();
        assert!(!any_dispatch_live_in(tmp.path(), &today(), 10_000, 60_000));
    }

    #[test]
    fn any_dispatch_live_is_true_for_an_open_bookend_within_the_window() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[serde_json::json!({"level": "info", "category": "work", "tier": "local", "stage": "dispatch", "handle": "h", "ts": "2026-01-01T00:00:00Z", "action": "dispatch.start", "session_id": "s1"})],
        );
        let start_ms = parse_flow_ts("2026-01-01T00:00:00Z").unwrap() * 1000;
        assert!(any_dispatch_live_in(tmp.path(), &today(), start_ms + 5_000, 60_000));
    }

    /// Why: #3988.
    #[test]
    fn a_live_dispatch_and_a_window_walk_read_past_an_undecodable_line() {
        let tmp = TempDir::new().unwrap();
        let start = br#"{"level":"info","category":"work","tier":"local","stage":"dispatch","handle":"h","ts":"2026-01-01T00:00:00Z","action":"dispatch.start","session_id":"s1"}"#;
        std::fs::write(tmp.path().join("2026-01-01.jsonl"), [b"\xff\xfe\n".as_slice(), start, b"\n", start, b"\n"].concat()).unwrap();
        let start_ms = parse_flow_ts("2026-01-01T00:00:00Z").unwrap() * 1000;
        assert!(any_dispatch_live_in(tmp.path(), "2026-01-01", start_ms + 5_000, 60_000));

        let walk = |stop: bool| {
            let mut seen = 0;
            for_each_flow_record_from(tmp.path(), "2026-01-01", |_| {
                seen += 1;
                if stop { std::ops::ControlFlow::Break(()) } else { std::ops::ControlFlow::Continue(()) }
            });
            seen
        };
        assert_eq!((walk(false), walk(true)), (2, 1));
    }

    #[test]
    fn any_dispatch_live_is_false_once_terminated() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({"level": "info", "category": "work", "tier": "local", "stage": "dispatch", "handle": "h", "ts": "2026-01-01T00:00:00Z", "action": "dispatch.start", "session_id": "s1"}),
                serde_json::json!({"level": "info", "category": "work", "tier": "local", "stage": "dispatch", "handle": "h", "ts": "2026-01-01T00:00:05Z", "action": "dispatch.complete", "session_id": "s1"}),
            ],
        );
        let start_ms = parse_flow_ts("2026-01-01T00:00:00Z").unwrap() * 1000;
        assert!(
            !any_dispatch_live_in(tmp.path(), &today(), start_ms + 5_000, 60_000),
            "a terminated dispatch is not live even within the age window"
        );
    }

    #[test]
    fn any_dispatch_live_is_false_once_last_activity_ages_out() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[serde_json::json!({"level": "info", "category": "work", "tier": "local", "stage": "dispatch", "handle": "h", "ts": "2026-01-01T00:00:00Z", "action": "dispatch.start", "session_id": "s1"})],
        );
        let start_ms = parse_flow_ts("2026-01-01T00:00:00Z").unwrap() * 1000;
        assert!(
            !any_dispatch_live_in(tmp.path(), &today(), start_ms + 61_000, 60_000),
            "an open bookend whose last activity is past max_age_ms no longer counts as live"
        );
    }

    #[test]
    fn any_dispatch_live_ignores_a_different_session_that_terminated() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({"level": "info", "category": "work", "tier": "local", "stage": "dispatch", "handle": "h", "ts": "2026-01-01T00:00:00Z", "action": "dispatch.start", "session_id": "s1"}),
                serde_json::json!({"level": "info", "category": "work", "tier": "local", "stage": "dispatch", "handle": "h", "ts": "2026-01-01T00:00:01Z", "action": "dispatch.complete", "session_id": "s1"}),
                serde_json::json!({"level": "info", "category": "work", "tier": "local", "stage": "dispatch", "handle": "h", "ts": "2026-01-01T00:00:02Z", "action": "dispatch.start", "session_id": "s2"}),
            ],
        );
        let start_ms = parse_flow_ts("2026-01-01T00:00:02Z").unwrap() * 1000;
        assert!(
            any_dispatch_live_in(tmp.path(), &today(), start_ms + 1_000, 60_000),
            "s2 is still open even though s1 (a different session) terminated"
        );
    }

    /// Why: #2413.
    #[test]
    fn any_dispatch_live_is_false_for_a_mission_session_with_no_dispatch_bookend_at_all() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({"level": "info", "category": "work", "tier": "operator", "stage": "scope", "handle": "h", "ts": "2026-01-01T00:00:00Z", "action": "mission.start", "session_id": "mission-m1"}),
                serde_json::json!({"level": "info", "category": "work", "tier": "operator", "stage": "scope", "handle": "h", "ts": "2026-01-01T00:00:01Z", "action": "mission.close", "session_id": "mission-m1"}),
            ],
        );
        let ts_ms = parse_flow_ts("2026-01-01T00:00:01Z").unwrap() * 1000;
        assert!(
            !any_dispatch_live_in(tmp.path(), &today(), ts_ms + 500, 60_000),
            "a mission session with no dispatch start/terminal bookend at all is never 'live' by this signal"
        );
    }

    fn minimal_mission(id: &str, phase_ids: Vec<String>, spec: Option<MissionSpec>) -> Mission {
        Mission {
            id: id.to_string(),
            description: format!("test mission {id}"),
            status: MissionStatus::Active,
            phase_ids,
            created_ts: now_unix(),
            started_ts: Some(now_unix()),
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec,
            // None by default: tests pinning the durable machine set it. Why: #1810.
            machine: None,
        }
    }

    fn minimal_phase(id: &str, mission_id: &str, task_ids: Vec<String>) -> Phase {
        Phase {
            id: id.to_string(),
            mission_id: mission_id.to_string(),
            description: format!("phase {id}"),
            display_name: None,
            status: PhaseStatus::Running,
            created_ts: now_unix(),
            started_ts: Some(now_unix()),
            completed_ts: None,
            abandoned_ts: None,
            task_ids,
        }
    }

    fn minimal_task(id: &str, phase_id: &str, step_ids: Vec<String>, role_id: Option<&str>) -> Task {
        Task {
            repo_root: None,
            branch: None,
            run_on: darkmux_crew::types::default_run_on(),
            id: id.to_string(),
            phase_id: phase_id.to_string(),
            description: format!("task {id}"),
            display_name: None,
            step_ids,
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: role_id.map(String::from),
            profile_name: None,
            workdir: None,
            image: None,
        }
    }

    fn minimal_step(id: &str, task_id: &str, session_id: Option<&str>) -> Step {
        Step {
            id: id.to_string(),
            task_id: task_id.to_string(),
            gate: None,
            kind: "dispatch.internal".to_string(),
            status: NodeStatus::Complete,
            config: match session_id {
                Some(sid) => serde_json::json!({ "session_id": sid }),
                None => serde_json::Value::Null,
            },
            started_ts: Some(now_unix()),
            completed_ts: Some(now_unix()),
            output: None,
            stop_reason: None,
        }
    }


    #[test]
    #[serial_test::serial]
    fn classify_mission_marker_dispatch_wins_even_with_multi_phase_shape() {
        let _g = CrewGuard::new();
        // The spec's marker wins although the mission has two phases.
        let mission = minimal_mission(
            "m1",
            vec!["p1".to_string(), "p2".to_string()],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "x".to_string(), origin: None }),
        );
        let phases_by_id = HashMap::new();
        let (kind, shape) = classify_mission(&mission, &phases_by_id);
        assert_eq!(kind, RunKind::Dispatch);
        assert!(shape.is_none(), "no crew-of-one shape available, so no (task, step) pair");
    }

    #[test]
    #[serial_test::serial]
    fn classify_mission_marker_names_a_real_config_is_mission_kind() {
        let _g = CrewGuard::new();
        let mission = minimal_mission(
            "m2",
            vec!["p1".to_string()],
            Some(MissionSpec { config_id: "coder-phase".to_string(), inputs_fingerprint: "x".to_string(), origin: None }),
        );
        let phases_by_id = HashMap::new();
        let (kind, _) = classify_mission(&mission, &phases_by_id);
        assert_eq!(kind, RunKind::Mission);
    }

    #[test]
    #[serial_test::serial]
    fn classify_mission_no_spec_falls_back_to_crew_of_one_counts() {
        let _g = CrewGuard::new();
        let mission = minimal_mission("m3", vec!["p1".to_string()], None);
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p1", "m3", vec!["t1".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t1", "p1", vec!["s1".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("m3", &task).unwrap();
        let step = minimal_step("s1", "t1", Some("crew-dispatch-coder-abc"));
        darkmux_crew::lifecycle::save_step("m3", "p1", &step).unwrap();

        let mut phases_by_id = HashMap::new();
        phases_by_id.insert("p1".to_string(), phase);
        let (kind, shape) = classify_mission(&mission, &phases_by_id);
        assert_eq!(kind, RunKind::Dispatch);
        let (got_task, got_step) = shape.expect("crew-of-one shape found");
        assert_eq!(got_task.role_id.as_deref(), Some("coder"));
        assert_eq!(got_step.config["session_id"], "crew-dispatch-coder-abc");
    }

    #[test]
    #[serial_test::serial]
    fn classify_mission_no_spec_multi_phase_is_mission_kind() {
        let _g = CrewGuard::new();
        let mission = minimal_mission("m4", vec!["p1".to_string(), "p2".to_string()], None);
        let phases_by_id = HashMap::new();
        let (kind, shape) = classify_mission(&mission, &phases_by_id);
        assert_eq!(kind, RunKind::Mission);
        assert!(shape.is_none());
    }


    #[test]
    fn mission_run_status_active_is_running() {
        // Judged at `minimal_mission`'s own now, so the staleness gate stays out.
        let now_ms = now_unix() * 1_000;
        let m = minimal_mission("m5", vec![], None);
        assert_eq!(mission_run_status(&m, &[], now_ms), RunStatus::Running);
    }

    /// Why: #3035.
    #[test]
    fn mission_run_status_unknown_is_unparseable_not_a_verdict() {
        let mut m = minimal_mission("m-unk", vec![], None);
        m.status = MissionStatus::Unknown;
        assert_eq!(mission_run_status(&m, &[], now_unix() * 1_000), RunStatus::Unparseable);
    }

    #[test]
    fn mission_run_status_active_with_no_started_ts_is_planned() {
        // Why: #1523.
        let mut m = minimal_mission("m5b", vec![], None);
        m.started_ts = None;
        assert_eq!(mission_run_status(&m, &[], now_unix() * 1_000), RunStatus::Planned);
    }

    #[test]
    fn mission_run_status_active_with_every_session_terminal_reports_the_terminal_not_running() {
        // Why: #1523.
        let m = minimal_mission("m5c", vec![], None);
        let now_ms = now_unix() * 1_000;
        let abandoned = SessionAgg { terminal_status: Some(RunStatus::Abandoned), ..Default::default() };
        assert_eq!(mission_run_status(&m, &[&abandoned], now_ms), RunStatus::Abandoned);

        let errored = SessionAgg { terminal_status: Some(RunStatus::Error), ..Default::default() };
        assert_eq!(mission_run_status(&m, &[&errored], now_ms), RunStatus::Error);
    }

    #[test]
    fn mission_run_status_a_later_success_supersedes_an_earlier_abandonment() {
        // Why: #2748.
        let m = minimal_mission("m5h", vec![], None);
        let now_ms = now_unix() * 1_000;
        let abandoned_early = SessionAgg {
            terminal_status: Some(RunStatus::Abandoned),
            terminal_ts: Some("2026-01-01T09:00:00Z".to_string()),
            ..Default::default()
        };
        let succeeded_later = SessionAgg {
            terminal_status: Some(RunStatus::Complete),
            terminal_ts: Some("2026-01-01T10:00:00Z".to_string()),
            ..Default::default()
        };
        assert_eq!(
            mission_run_status(&m, &[&abandoned_early, &succeeded_later], now_ms),
            RunStatus::Running,
            "a session that finished AFTER the abandoned one must supersede it"
        );
    }

    #[test]
    fn mission_run_status_a_later_abandonment_after_an_earlier_success_still_abandons() {
        // Why: #2748.
        let m = minimal_mission("m5i", vec![], None);
        let now_ms = now_unix() * 1_000;
        let succeeded_early = SessionAgg {
            terminal_status: Some(RunStatus::Complete),
            terminal_ts: Some("2026-01-01T09:00:00Z".to_string()),
            ..Default::default()
        };
        let abandoned_later = SessionAgg {
            terminal_status: Some(RunStatus::Abandoned),
            terminal_ts: Some("2026-01-01T10:00:00Z".to_string()),
            ..Default::default()
        };
        assert_eq!(
            mission_run_status(&m, &[&succeeded_early, &abandoned_later], now_ms),
            RunStatus::Abandoned,
            "a session that abandoned AFTER an earlier success is genuine new evidence, \
             not something the earlier success gets to erase"
        );
    }

    #[test]
    fn mission_run_status_active_with_a_still_running_session_stays_running() {
        // Why: #1642.
        let m = minimal_mission("m5d", vec![], None);
        let done = SessionAgg { terminal_status: Some(RunStatus::Complete), ..Default::default() };
        let still_running = SessionAgg {
            terminal_status: None,
            has_start: true,
            last_activity_ts: Some("2000-01-01T00:00:00Z".to_string()),
            ..Default::default()
        };
        assert_eq!(
            mission_run_status(&m, &[&done, &still_running], 946_684_800_000),
            RunStatus::Running
        );
    }

    #[test]
    fn mission_run_status_active_all_complete_stays_running_not_a_fabricated_complete() {
        let m = minimal_mission("m5e", vec![], None);
        let done = SessionAgg { terminal_status: Some(RunStatus::Complete), ..Default::default() };
        // Why: #1642.
        let far_future_ms = (now_unix() + 999_999_999) * 1_000;
        assert_eq!(mission_run_status(&m, &[&done], far_future_ms), RunStatus::Running);
    }

    #[test]
    #[serial_test::serial]
    fn mission_run_status_finalized_reads_the_envelope() {
        let _g = CrewGuard::new();
        darkmux_crew::lifecycle::save_mission(&minimal_mission("m6", vec![], None)).unwrap();

        let mut m = minimal_mission("m6", vec![], None);
        m.status = MissionStatus::Finalized;
        let now_ms = now_unix() * 1_000;

        assert_eq!(mission_run_status(&m, &[], now_ms), RunStatus::Complete);

        let clean_env = MissionEnvelope::new("m6", MissionOutcomeStatus::Clean, &[]);
        darkmux_crew::envelope::finalize_mission(&clean_env);
        assert_eq!(mission_run_status(&m, &[], now_ms), RunStatus::Complete);
    }

    /// Why: #1564.
    #[test]
    #[serial_test::serial]
    fn mission_run_status_finalized_no_envelope_all_phases_abandoned_reads_abandoned() {
        let _g = CrewGuard::new();
        darkmux_crew::lifecycle::save_mission(&minimal_mission("m10", vec!["m10-p1".to_string()], None))
            .unwrap();
        let mut phase = minimal_phase("m10-p1", "m10", vec![]);
        phase.status = PhaseStatus::Abandoned;
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();

        let mut m = minimal_mission("m10", vec!["m10-p1".to_string()], None);
        m.status = MissionStatus::Finalized;
        assert_eq!(
            mission_run_status(&m, &[], now_unix() * 1_000),
            RunStatus::Abandoned,
            "a Finalized mission with no envelope and every phase Abandoned must read Abandoned, \
             never the same Complete a genuinely successful envelope-less finalize gets"
        );
    }

    /// Why: #1564.
    #[test]
    #[serial_test::serial]
    fn mission_run_status_finalized_no_envelope_a_completed_phase_still_reads_complete() {
        let _g = CrewGuard::new();
        darkmux_crew::lifecycle::save_mission(&minimal_mission(
            "m11",
            vec!["m11-p1".to_string(), "m11-p2".to_string()],
            None,
        ))
        .unwrap();
        let mut done = minimal_phase("m11-p1", "m11", vec![]);
        done.status = PhaseStatus::Complete;
        darkmux_crew::lifecycle::save_phase(&done).unwrap();
        let mut abandoned = minimal_phase("m11-p2", "m11", vec![]);
        abandoned.status = PhaseStatus::Abandoned;
        darkmux_crew::lifecycle::save_phase(&abandoned).unwrap();

        let mut m = minimal_mission(
            "m11",
            vec!["m11-p1".to_string(), "m11-p2".to_string()],
            None,
        );
        m.status = MissionStatus::Finalized;
        assert_eq!(
            mission_run_status(&m, &[], now_unix() * 1_000),
            RunStatus::Complete,
            "at least one genuinely completed phase must still read Complete, even with no envelope"
        );
    }

    #[test]
    #[serial_test::serial]
    fn mission_run_status_finalized_error_envelope_is_error() {
        let _g = CrewGuard::new();
        darkmux_crew::lifecycle::save_mission(&minimal_mission("m7", vec![], None)).unwrap();
        let mut m = minimal_mission("m7", vec![], None);
        m.status = MissionStatus::Finalized;

        let err_env = MissionEnvelope::new("m7", MissionOutcomeStatus::Error, &[]);
        darkmux_crew::envelope::finalize_mission(&err_env);
        assert_eq!(mission_run_status(&m, &[], now_unix() * 1_000), RunStatus::Error);
    }

    /// Why: #1877.
        #[test]
    #[serial_test::serial]
    fn mission_run_status_finalized_degraded_envelope_reads_degraded_never_complete() {
        let _g = CrewGuard::new();
        darkmux_crew::lifecycle::save_mission(&minimal_mission("m8", vec![], None)).unwrap();
        let mut m = minimal_mission("m8", vec![], None);
        m.status = MissionStatus::Finalized;

        let partial_env = MissionEnvelope::from_outcome(
            "m8",
            darkmux_crew::run_outcome::RunOutcome::Partial {
                reasons: vec!["11 of 134 flags went unjudged".to_string()],
            },
            &[],
        );
        assert_eq!(partial_env.status, MissionOutcomeStatus::Degraded);
        darkmux_crew::envelope::finalize_mission(&partial_env);
        assert_eq!(mission_run_status(&m, &[], now_unix() * 1_000), RunStatus::Degraded);
    }

    /// No wildcard: a new variant fails to compile here until someone classifies it. Why: #1892.
    fn is_abandon_shaped_terminal(status: MissionStatus) -> bool {
        match status {
            MissionStatus::Aborted => true,
            MissionStatus::Finalized => false,
            MissionStatus::Active | MissionStatus::Unknown => {
                panic!("not a terminal status; see mission_run_status_active_is_running")
            }
        }
    }

    /// Why: #1892.
    #[test]
    #[serial_test::serial]
    fn mission_run_status_pins_every_terminal_mission_status_variant() {
        let _g = CrewGuard::new();
        let now_ms = now_unix() * 1_000;

        assert!(is_abandon_shaped_terminal(MissionStatus::Aborted));
        assert!(!is_abandon_shaped_terminal(MissionStatus::Finalized));

        let mut aborted = minimal_mission("m1892-aborted", vec![], None);
        aborted.status = MissionStatus::Aborted;
        assert_eq!(
            mission_run_status(&aborted, &[], now_ms),
            RunStatus::Abandoned,
            "an aborted LOCAL mission must read Abandoned, never Complete (#1627, re-pinned by #1892)"
        );

        darkmux_crew::lifecycle::save_mission(&minimal_mission("m1892-finalized", vec![], None)).unwrap();
        let mut finalized = minimal_mission("m1892-finalized", vec![], None);
        finalized.status = MissionStatus::Finalized;
        assert_eq!(mission_run_status(&finalized, &[], now_ms), RunStatus::Complete);
    }

    /// Why: #1881.
    #[test]
    #[serial_test::serial]
    fn mission_run_status_finalized_envelope_that_fails_to_parse_is_not_complete() {
        let _g = CrewGuard::new();
        darkmux_crew::lifecycle::save_mission(&minimal_mission("m9", vec![], None)).unwrap();
        let mut m = minimal_mission("m9", vec![], None);
        m.status = MissionStatus::Finalized;

        let path = darkmux_crew::lifecycle::envelope_path("m9");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not valid json at all").unwrap();

        let status = mission_run_status(&m, &[], now_unix() * 1_000);
        assert_ne!(status, RunStatus::Complete, "a genuinely unparseable envelope must never read as a completed, green run");
        assert_eq!(status, RunStatus::Unparseable);
    }

    /// Pins that the fixture parses with `status: Unknown`, not `Err`. Why: #1881.
    #[test]
    #[serial_test::serial]
    fn mission_run_status_finalized_unknown_status_variant_is_not_complete() {
        let _g = CrewGuard::new();
        darkmux_crew::lifecycle::save_mission(&minimal_mission("m10", vec![], None)).unwrap();
        let mut m = minimal_mission("m10", vec![], None);
        m.status = MissionStatus::Finalized;

        let path = darkmux_crew::lifecycle::envelope_path("m10");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"mission_id":"m10","schema_version":"1.1","status":"throttled","phases":[]}"#,
        )
        .unwrap();

        let loaded = darkmux_crew::lifecycle::load_envelope("m10");
        match &loaded {
            Ok(Some(envelope)) => {
                assert_eq!(envelope.status, MissionOutcomeStatus::Unknown, "fixture must parse leniently to Unknown status, not some other value")
            }
            other => panic!("fixture must exercise the #[serde(other)] leniency path (Ok(Some(_)) with status Unknown), got {other:?}"),
        }

        let status = mission_run_status(&m, &[], now_unix() * 1_000);
        assert_ne!(status, RunStatus::Complete, "an unrecognized status value must never read as a completed, green run");
        assert_eq!(status, RunStatus::Unparseable);
    }

    /// `outcome` is never read; `status` alone decides. Why: #1881.
    #[test]
    #[serial_test::serial]
    fn mission_run_status_finalized_unknown_outcome_variant_with_known_status_still_reads_that_status() {
        let _g = CrewGuard::new();
        darkmux_crew::lifecycle::save_mission(&minimal_mission("m11", vec![], None)).unwrap();
        let mut m = minimal_mission("m11", vec![], None);
        m.status = MissionStatus::Finalized;

        let path = darkmux_crew::lifecycle::envelope_path("m11");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"mission_id":"m11","schema_version":"1.2","status":"degraded","outcome":{"state":"throttled"},"phases":[]}"#,
        )
        .unwrap();

        let status = mission_run_status(&m, &[], now_unix() * 1_000);
        assert_eq!(
            status,
            RunStatus::Degraded,
            "outcome is supplementary and never read for RunStatus — a known status must still be trusted even when outcome's own detail is unrecognized"
        );
    }


    #[test]
    fn mission_run_status_active_no_sessions_fresh_started_ts_is_running() {
        // Why: #1642.
        let m = minimal_mission("m5f", vec![], None); // started_ts = now_unix()
        let now_ms = now_unix() * 1_000;
        assert_eq!(mission_run_status(&m, &[], now_ms), RunStatus::Running);
    }

    #[test]
    fn mission_run_status_active_no_sessions_stale_started_ts_is_abandoned() {
        let mut m = minimal_mission("m5g", vec![], None);
        m.started_ts = Some(946_684_800); // 2000-01-01T00:00:00Z
        let stale_now_ms = 946_684_800_000 + stale_after_ms() + 1_000;
        assert_eq!(mission_run_status(&m, &[], stale_now_ms), RunStatus::Abandoned);
    }

    #[test]
    fn mission_run_status_active_all_sessions_stale_is_abandoned() {
        // Why: #1642.
        let mut m = minimal_mission("m5h", vec![], None);
        m.started_ts = Some(946_684_800);
        let stale_a = SessionAgg {
            has_start: true,
            terminal_status: None,
            last_activity_ts: Some("2000-01-01T00:00:00Z".to_string()),
            ..Default::default()
        };
        let stale_b = SessionAgg {
            has_start: true,
            terminal_status: None,
            last_activity_ts: Some("2000-01-01T00:00:01Z".to_string()),
            ..Default::default()
        };
        let now_ms = 946_684_800_000 + stale_after_ms() + 5_000;
        assert_eq!(mission_run_status(&m, &[&stale_a, &stale_b], now_ms), RunStatus::Abandoned);
    }


    #[test]
    fn mission_run_status_and_evidence_no_sessions_stale_age_is_no_attributable_session() {
        let mut m = minimal_mission("m-evidence-age", vec![], None);
        m.started_ts = Some(946_684_800);
        let stale_now_ms = 946_684_800_000 + stale_after_ms() + 1_000;
        assert_eq!(
            mission_run_status_and_evidence(&m, &[], stale_now_ms),
            (RunStatus::Abandoned, Some(DispatchSessionEvidence::NoAttributableSession)),
            "an Abandoned verdict with NO sessions at all must name the mission's own age, not \
             invent an observed dispatch"
        );
    }

    #[test]
    fn mission_run_status_and_evidence_session_end_terminal_is_recorded_end() {
        let mut m = minimal_mission("m-evidence-end", vec![], None);
        m.started_ts = Some(946_684_800);
        let ended = SessionAgg { terminal_status: Some(RunStatus::Abandoned), ..Default::default() };
        assert_eq!(
            mission_run_status_and_evidence(&m, &[&ended], 946_684_800_000),
            (RunStatus::Abandoned, Some(DispatchSessionEvidence::RecordedEnd)),
            "a session whose OWN terminal read Abandoned (a real `session.end` record) is a \
             POSITIVE observation, not the same fact as silence"
        );
    }

    #[test]
    fn mission_run_status_and_evidence_stale_no_terminal_session_is_stale_no_terminal() {
        let mut m = minimal_mission("m-evidence-stale", vec![], None);
        m.started_ts = Some(946_684_800);
        let stale = SessionAgg {
            has_start: true,
            terminal_status: None,
            last_activity_ts: Some("2000-01-01T00:00:00Z".to_string()),
            ..Default::default()
        };
        let now_ms = 946_684_800_000 + stale_after_ms() + 5_000;
        assert_eq!(
            mission_run_status_and_evidence(&m, &[&stale], now_ms),
            (RunStatus::Abandoned, Some(DispatchSessionEvidence::StaleNoTerminal)),
            "a real session that went quiet without any terminal record is the genuinely \
             'no evidence of life' case"
        );
    }

    #[test]
    fn mission_run_status_and_evidence_never_names_a_reason_for_a_live_mission() {
        let mut m = minimal_mission("m-evidence-live", vec![], None);
        m.started_ts = Some(946_684_800);
        assert_eq!(
            mission_run_status_and_evidence(&m, &[], 946_684_800_000),
            (RunStatus::Running, None),
            "no evidence should ever be attached to a non-Abandoned verdict"
        );
    }


    /// `m_ago` and `other_ago`: how long ago each mission's `step start` landed. Why: #1918.
    fn shared_session_verdicts(m_ago: u64, other_ago: u64) -> (RunStatus, Option<DispatchSessionEvidence>, RunStatus) {
        let flows = TempDir::new().unwrap();
        let mut m = minimal_mission("m-ambiguous-e2e", vec![], None);
        m.started_ts = Some(now_unix().saturating_sub(90 * 60));
        darkmux_crew::lifecycle::save_mission(&m).unwrap();
        let at = |ago: u64| darkmux_flow::ts_utc_at(now_unix().saturating_sub(ago) as i64);
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({ "ts": at(m_ago), "action": "step.start", "session_id": "task-shared", "mission_id": "m-ambiguous-e2e", "source": "scheduler" }),
                serde_json::json!({ "ts": at(other_ago), "action": "step.start", "session_id": "task-shared", "mission_id": "some-other-mission", "source": "scheduler" }),
            ],
        );
        let status = local_dispatch_status(std::slice::from_ref(&m), flows.path(), &[]);
        let (verdict, evidence) = status.get(&m.id).copied().unwrap_or_else(|| panic!("no entry for {}", m.id));
        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == m.id).unwrap_or_else(|| panic!("no row for {}: {runs:?}", m.id));
        (verdict, evidence, row.status)
    }

    #[test]
    #[serial_test::serial]
    fn local_dispatch_status_reads_a_shared_session_by_the_missions_own_attempts() {
        let _g = CrewGuard::new();
        // A 60s knob is a 120s staleness budget, whatever the environment
        // exports.
        let _budget = InactivityBudgetGuard::seconds(60);
        let (verdict, evidence, row) = shared_session_verdicts(0, 90 * 60);
        assert_eq!(verdict, RunStatus::Running, "m's own step started this second on the shared session");
        assert_eq!(evidence, None, "a live mission names no abandonment evidence");
        assert_eq!(row, verdict, "/runs disagreed with local_dispatch_status");
    }

    #[test]
    #[serial_test::serial]
    fn a_shared_session_never_lends_another_missions_activity() {
        let _g = CrewGuard::new();
        let _budget = InactivityBudgetGuard::seconds(60);
        let (verdict, evidence, row) = shared_session_verdicts(90 * 60, 0);
        assert_eq!(verdict, RunStatus::Abandoned, "m went quiet; the other mission's fresh step is not its activity");
        assert_eq!(evidence, Some(DispatchSessionEvidence::StaleNoTerminal));
        assert_eq!(row, RunStatus::Abandoned, "/runs must not borrow the other mission's activity either");
    }

    #[test]
    #[serial_test::serial]
    fn a_flow_mission_row_whose_session_recorded_its_end_reads_ended() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = now_unix();
        let at = |secs_ago: u64| darkmux_flow::ts_utc_at(now.saturating_sub(secs_ago) as i64);
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({ "ts": at(300), "action": "dispatch.start", "session_id": "fleet-ended", "mission_id": "fleet-only", "handle": "coder" }),
                serde_json::json!({ "ts": at(60), "action": "session.end", "session_id": "fleet-ended", "mission_id": "fleet-only" }),
            ],
        );
        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "fleet-only").unwrap_or_else(|| panic!("no row: {runs:?}"));
        assert_eq!(row.status, RunStatus::Abandoned, "its session recorded its end a minute ago: {row:?}");
    }

    /// Why: #1918.
    #[test]
    #[serial_test::serial]
    fn a_flow_mission_row_reads_its_own_attempt_on_a_shared_session() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = now_unix();
        let at = |secs_ago: u64| darkmux_flow::ts_utc_at(now.saturating_sub(secs_ago) as i64);
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({ "ts": at(3600), "action": "dispatch.start", "session_id": "task-shared-ghost", "mission_id": "ghost-a", "handle": "coder" }),
                serde_json::json!({ "ts": at(20), "action": "dispatch.start", "session_id": "task-shared-ghost", "mission_id": "ghost-b", "handle": "coder" }),
                serde_json::json!({ "ts": at(5), "action": "dispatch turn", "session_id": "task-shared-ghost", "mission_id": "ghost-b" }),
            ],
        );
        let runs = build_runs(flows.path(), None, &[]);
        let row = |id: &str| runs.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("no row for {id}: {runs:?}")).clone();
        assert_eq!(row("ghost-b").status, RunStatus::Running, "ghost-b is mid-turn on the shared session");
        assert_eq!(
            row("ghost-a").status,
            RunStatus::Abandoned,
            "ghost-a went silent an hour ago: ghost-b's turn on the shared session is not its activity"
        );
    }

    #[test]
    #[serial_test::serial]
    fn local_dispatch_status_agrees_with_build_runs_for_a_crashed_mission() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mission = minimal_mission(
            "dispatch-crashed-local-status",
            vec!["p-crash".to_string()],
            Some(MissionSpec {
                config_id: "dispatch".to_string(),
                inputs_fingerprint: "fp-local-status".to_string(),
                origin: None,
            }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-crash", "dispatch-crashed-local-status", vec!["t-crash".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task =
            minimal_task("t-crash", "p-crash", vec!["s-crash".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("dispatch-crashed-local-status", &task).unwrap();
        let step = minimal_step("s-crash", "t-crash", Some("crew-dispatch-coder-local-status"));
        darkmux_crew::lifecycle::save_step("dispatch-crashed-local-status", "p-crash", &step).unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[serde_json::json!({
                "ts": "2026-01-01T09:00:00Z",
                "action": "dispatch.start",
                "session_id": "crew-dispatch-coder-local-status", "mission_id": "dispatch-crashed-local-status",
                "handle": "coder",
            })],
        );

        let runs = build_runs(flows.path(), None, &[]);
        let run = runs
            .iter()
            .find(|r| r.id == "dispatch-crashed-local-status")
            .unwrap_or_else(|| panic!("no Run for the crashed mission: {runs:?}"));
        assert_eq!(run.status, RunStatus::Abandoned, "fixture sanity: {run:?}");

        let status = local_dispatch_status(std::slice::from_ref(&mission), flows.path(), &[]);
        let (verdict, evidence) = status
            .get(&mission.id)
            .copied()
            .unwrap_or_else(|| panic!("no local_dispatch_status entry for {}", mission.id));
        assert_eq!(verdict, run.status, "local_dispatch_status disagreed with build_runs");
        assert_eq!(evidence, Some(DispatchSessionEvidence::StaleNoTerminal));
    }

    /// Why: #2917.
    #[test]
    #[serial_test::serial]
    fn build_runs_within_reads_only_its_own_window() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let record = |sid: &str| {
            serde_json::json!({"ts": "2026-01-01T09:00:00Z", "action": "dispatch.start", "session_id": sid, "handle": "coder"})
        };
        write_day_file(flows.path(), &today(), &[record("s-today")]);
        write_day_file(flows.path(), &cutoff_date_string(5), &[record("s-five-days-ago")]);
        let ids = |runs: Vec<Run>| -> Vec<String> {
            runs.into_iter().filter_map(|r| r.dispatch_id.or(Some(r.id))).collect()
        };
        let board = ids(build_runs(flows.path(), None, &[]));
        assert!(board.iter().any(|i| i.contains("s-today")), "{board:?}");
        assert!(board.iter().any(|i| i.contains("s-five-days-ago")), "the board keeps its 14 days: {board:?}");
        let narrow = ids(build_runs_within(flows.path(), None, &[], 1));
        assert!(narrow.iter().any(|i| i.contains("s-today")), "{narrow:?}");
        assert!(!narrow.iter().any(|i| i.contains("s-five-days-ago")), "outside the window is not read: {narrow:?}");
    }

    /// Why: #2917.
    #[test]
    #[serial_test::serial]
    fn build_runs_within_a_day_does_not_see_the_model_of_a_mission_started_three_days_ago() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let mission = minimal_mission(
            "long-mission",
            vec!["long-mission-phase".to_string()],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "fp".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        darkmux_crew::lifecycle::save_phase(&minimal_phase(
            "long-mission-phase",
            "long-mission",
            vec!["long-mission-task".to_string()],
        ))
        .unwrap();
        darkmux_crew::lifecycle::save_task(
            "long-mission",
            &minimal_task("long-mission-task", "long-mission-phase", vec!["long-mission-step".to_string()], Some("coder")),
        )
        .unwrap();
        darkmux_crew::lifecycle::save_step(
            "long-mission",
            "long-mission-phase",
            &minimal_step("long-mission-step", "long-mission-task", Some("crew-dispatch-coder-long")),
        )
        .unwrap();
        let iso = |unix: u64| {
            let (y, m, d) = civil_from_days((unix / 86_400) as i64);
            let s = unix % 86_400;
            format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, (s / 60) % 60, s % 60)
        };
        let now = now_unix();
        write_day_file(
            flows.path(),
            &cutoff_date_string(3),
            &[serde_json::json!({
                "ts": iso(now - 3 * 86_400),
                "action": "dispatch.start",
                "session_id": "crew-dispatch-coder-long", "mission_id": "long-mission",
                "handle": "coder",
                "model": "qwen3.6-35b-a3b",
            })],
        );
        write_day_file(
            flows.path(),
            &today(),
            &[serde_json::json!({
                "ts": iso(now),
                "action": "dispatch.turn.heartbeat",
                "session_id": "crew-dispatch-coder-long", "mission_id": "long-mission",
            })],
        );
        let find = |runs: Vec<Run>| runs.into_iter().find(|r| r.id == "long-mission").expect("the mission is listed");
        let board = find(build_runs(flows.path(), None, &[]));
        assert_eq!(board.model.as_deref(), Some("qwen3.6-35b-a3b"), "the 14-day board names the model: {board:?}");
        let narrow = find(build_runs_within(flows.path(), None, &[], 1));
        assert_eq!(narrow.status, RunStatus::Running, "{narrow:?}");
        assert_eq!(narrow.model, None, "the one-day read cannot see the record that names the model: {narrow:?}");
    }


    fn minimal_lab_summary(dir: &str, finished: bool, degenerate: bool) -> LabRunSummary {
        lab_summary_with_lifecycle(dir, finished, degenerate, None)
    }

    /// `lifecycle_error: None` is what the drop backstop writes, not a caught signal.
    fn lab_summary_with_lifecycle(
        dir: &str,
        finished: bool,
        degenerate: bool,
        lifecycle_status: Option<darkmux_lab::lab::lifecycle::LifecycleStatus>,
    ) -> LabRunSummary {
        lab_summary_with_lifecycle_error(dir, finished, degenerate, lifecycle_status, None)
    }

    /// Why: #2462.
    fn lab_summary_with_lifecycle_error(
        dir: &str,
        finished: bool,
        degenerate: bool,
        lifecycle_status: Option<darkmux_lab::lab::lifecycle::LifecycleStatus>,
        lifecycle_error: Option<&str>,
    ) -> LabRunSummary {
        LabRunSummary {
            lifecycle_status,
            lifecycle_error: lifecycle_error.map(str::to_string),
            lifecycle_started_at_ms: None,
            dir: dir.to_string(),
            mtime_ms: 1_700_000_000_000,
            case_ids: vec![],
            crew: None,
            exec_mode: None,
            profile: None,
            staffing: None,
            bundles: 0,
            raw_flags: 0,
            deduped_flags: 0,
            confirmed: 0,
            needs_check: 0,
            archived: 0,
            degenerate,
            finished,
            has_reviews: true,
            has_events: true,
            session_id: None,
            run_ok: None,
            escalation: None,
            workload: None,
            verify_passed: None,
        }
    }

    /// Why: #2860.
    #[test]
    fn a_completed_lab_run_whose_dispatch_failed_is_an_error() {
        use darkmux_lab::lab::lifecycle::LifecycleStatus as Lc;
        let now = 1_700_000_000_000u64;
        let with_ok = |ok: Option<bool>| LabRunSummary {
            run_ok: ok,
            ..lab_summary_with_lifecycle("d", false, false, Some(Lc::Complete))
        };
        assert_eq!(lab_run_status(&with_ok(Some(false)), now, None), RunStatus::Error);
        assert_eq!(lab_run_status(&with_ok(Some(true)), now, None), RunStatus::Complete);
        // No manifest (a provider that writes none) is not evidence of failure.
        assert_eq!(lab_run_status(&with_ok(None), now, None), RunStatus::Complete);
    }

    /// Why: #2860.
    #[test]
    fn a_lab_run_that_escalated_reads_escalated_never_error() {
        use darkmux_lab::lab::lifecycle::LifecycleStatus as Lc;
        let now = 1_700_000_000_000u64;
        let escalated = |lc: Option<Lc>| LabRunSummary {
            run_ok: Some(false),
            escalation: Some("escalation_compaction_reread_loop".into()),
            ..lab_summary_with_lifecycle("d", false, false, lc)
        };
        assert_eq!(lab_run_status(&escalated(Some(Lc::Complete)), now, None), RunStatus::Escalated);
        // A run from before the lifecycle record existed still reads from its manifest.
        assert_eq!(lab_run_status(&escalated(None), now, None), RunStatus::Escalated);
        // A harness error is still an error: only a COMPLETED harness can escalate.
        assert_eq!(lab_run_status(&escalated(Some(Lc::Error)), now, None), RunStatus::Error);
    }

    /// Only this reads what the providers actually write. Why: #2860.
    #[test]
    fn a_provider_written_manifest_of_an_escalated_dispatch_reads_escalated_on_the_runs_board() {
        use darkmux_lab::lab::dispatch_end::DispatchEnd;
        use darkmux_lab::providers::{coding_task, prompt};
        use darkmux_lab::workloads::types::VerifyReport;
        let escalated = DispatchEnd::from_dispatch(
            1,
            r#"{"result":"escalation_compaction_reread_loop","final_assistant":"x"}"#,
        );
        let verify = VerifyReport { passed: false, details: "dispatch escalated".into() };
        let session = darkmux_types::session_id::SessionId::adhoc(
            darkmux_types::session_id::RunId::lab("w-p-1-1").unwrap(),
            "coder",
            "w",
        );
        let now = 1_700_000_000_000u64;
        for provider in ["prompt", "coding-task"] {
            for (end, want) in [(&escalated, RunStatus::Escalated), (&DispatchEnd::Failed, RunStatus::Error)] {
                let tmp = TempDir::new().unwrap();
                let run_dir = tmp.path().join("run1");
                std::fs::create_dir_all(&run_dir).unwrap();
                std::fs::write(
                    run_dir.join(darkmux_lab::lab::lifecycle::LIFECYCLE_FILE),
                    serde_json::json!({
                        "schema_version": "1.1", "run_id": "run1", "kind": "lab", "workload": "w",
                        "profile": "p", "started_at_ms": 1_700_000_000_000u64, "status": "complete",
                    })
                    .to_string(),
                )
                .unwrap();
                if provider == "prompt" {
                    prompt::write_manifest(
                        &run_dir,
                        &prompt::ManifestInputs {
                            workload_id: "w",
                            profile_name: "p",
                            profile_description: "",
                            duration_ms: 1,
                            session_id: &session,
                            verify: Some(&verify),
                            end,
                            refused: &[],
                        },
                    )
                } else {
                    coding_task::write_manifest(
                        &run_dir,
                        &coding_task::ManifestInputs {
                            workload_id: "w",
                            profile_name: "p",
                            profile_description: "",
                            duration_ms: 1,
                            session_id: &session,
                            verify: Some(&verify),
                            sandbox_dir: tmp.path(),
                            final_hash: None,
                            refused_artifacts: &[],
                            end,
                            isolation: None,
                        },
                    )
                }
                .unwrap();
                let runs = crate::scan_lab_runs(tmp.path());
                assert_eq!(runs.len(), 1, "{provider}: {runs:?}");
                assert_eq!(
                    lab_run_status(&runs[0], now, None),
                    want,
                    "{provider} with {end:?}: a provider's own manifest must read as the dispatch ended"
                );
            }
        }
    }

    /// Why: #2494.
    #[test]
    fn a_lab_row_carries_workload_and_verify_without_moving_status() {
        use darkmux_lab::lab::lifecycle::LifecycleStatus as Lc;
        let summary = LabRunSummary {
            run_ok: Some(true),
            workload: Some("quick-coding".into()),
            verify_passed: Some(false),
            ..lab_summary_with_lifecycle("d", true, false, Some(Lc::Complete))
        };
        let row = lab_summary_to_run(&summary, None, 1_700_000_000_000, None);
        assert_eq!(row.verify_passed, Some(false));
        assert_eq!(row.workload.as_deref(), Some("quick-coding"));
        assert_eq!(row.status, RunStatus::Complete, "verify is not folded into status");
    }

    /// Why: #2860.
    #[test]
    fn a_manifest_is_a_terminal_record_when_there_is_no_lifecycle() {
        let now = 1_700_000_000_000u64 + 30 * 24 * 3600 * 1000; // long stale
        let old = |ok: Option<bool>| LabRunSummary { run_ok: ok, ..minimal_lab_summary("d", false, false) };
        assert_eq!(lab_run_status(&old(Some(true)), now, Some(LabSession::Silent)), RunStatus::Complete);
        assert_eq!(lab_run_status(&old(Some(false)), now, Some(LabSession::Silent)), RunStatus::Error);
        // A degenerate run is an error even when its manifest says ok:
        // tool-bench always writes `ok: true`.
        let degenerate = LabRunSummary { degenerate: true, ..old(Some(true)) };
        assert_eq!(lab_run_status(&degenerate, now, Some(LabSession::Silent)), RunStatus::Error);
        // CONTROL: no manifest outcome keeps the old inference.
        assert_eq!(lab_run_status(&old(None), now, Some(LabSession::Silent)), RunStatus::Abandoned);
    }

    /// Why: #1930.
    #[test]
    fn a_lifecycle_record_outranks_the_artifact_and_staleness_inference() {
        use darkmux_lab::lab::lifecycle::LifecycleStatus as Lc;
        let now = 1_700_000_000_000u64;

        let errored = lab_summary_with_lifecycle("d", false, false, Some(Lc::Error));
        assert_eq!(
            lab_run_status(&errored, now, None),
            RunStatus::Error,
            "an errored run must not read as live just because it died recently"
        );

        let interrupted = lab_summary_with_lifecycle("d", false, false, Some(Lc::Interrupted));
        assert_eq!(lab_run_status(&interrupted, now, None), RunStatus::Abandoned);

        let done = lab_summary_with_lifecycle("d", false, false, Some(Lc::Complete));
        assert_eq!(lab_run_status(&done, now, None), RunStatus::Complete);

        let degen = lab_summary_with_lifecycle("d", false, true, Some(Lc::Complete));
        assert_eq!(lab_run_status(&degen, now, None), RunStatus::Error);

        // Control: the same summary with no record keeps the old behavior.
        let no_record = lab_summary_with_lifecycle("d", false, false, None);
        assert_eq!(
            lab_run_status(&no_record, now, None),
            RunStatus::Running,
            "a pre-lifecycle run keeps the artifact-and-staleness inference"
        );
    }

    /// Why: #1930.
    #[test]
    fn running_and_unknown_fall_through_to_the_staleness_check() {
        use darkmux_lab::lab::lifecycle::LifecycleStatus as Lc;
        let now = 1_700_000_000_000u64;
        let stale = now + stale_after_ms() + 1;

        for st in [Lc::Running, Lc::Unknown] {
            let fresh = lab_summary_with_lifecycle("d", false, false, Some(st));
            assert_eq!(lab_run_status(&fresh, now, None), RunStatus::Running, "{st:?} fresh");

            let old = lab_summary_with_lifecycle("d", false, false, Some(st));
            assert_eq!(
                lab_run_status(&old, stale, None),
                RunStatus::Abandoned,
                "{st:?} whose trail stopped is abandoned, not eternally live"
            );
        }
    }

    #[test]
    fn lab_run_status_maps_finished_and_degenerate() {
        let now = FIXTURE_NOW_MS;
        assert_eq!(lab_run_status(&minimal_lab_summary("d1", false, false), now, None), RunStatus::Running);
        assert_eq!(lab_run_status(&minimal_lab_summary("d2", true, false), now, None), RunStatus::Complete);
        assert_eq!(lab_run_status(&minimal_lab_summary("d3", true, true), now, None), RunStatus::Error);
    }

    #[test]
    fn lab_summary_to_run_uses_dir_as_id_and_kind_lab() {
        let summary = minimal_lab_summary("live/case-1", true, false);
        let run = lab_summary_to_run(&summary, Some("studio".to_string()), FIXTURE_NOW_MS, None);
        assert_eq!(run.id, "live/case-1");
        assert_eq!(run.kind, RunKind::Lab);
        assert_eq!(run.status, RunStatus::Complete);
        assert!(run.tracked);
        assert_eq!(run.completed_ts, Some(1_700_000_000));
        assert_eq!(run.machine.as_deref(), Some("studio"));
        // (#1907) A Complete row must never carry a leftover reason.
        assert_eq!(run.abandoned_reason, None);
    }

    /// Why: #2511.
    #[test]
    fn lab_summary_to_run_carries_the_summarys_session_id_through() {
        let mut summary = minimal_lab_summary("live/case-2", false, false);
        summary.session_id = Some("sess-live-2".to_string());
        let run = lab_summary_to_run(&summary, None, FIXTURE_NOW_MS, None);
        assert_eq!(run.dispatch_id.as_deref(), Some("sess-live-2"));
    }

    /// Why: #2860.
    #[test]
    fn a_finished_bench_run_publishes_no_representative_session() {
        let mut bench = minimal_lab_summary("tool-bench-deep-1", true, false);
        bench.session_id = Some("darkmux-toolbench-1783249302971".to_string());
        let run = lab_summary_to_run(&bench, None, FIXTURE_NOW_MS, None);
        assert_eq!(run.dispatch_id, None);

        // CONTROL: the same run without a bench record keeps its session.
        let mut coding = minimal_lab_summary("refresh-rotation-1", false, false);
        coding.session_id = Some("darkmux-coding-refresh-rotation-1".to_string());
        let run = lab_summary_to_run(&coding, None, FIXTURE_NOW_MS, None);
        assert_eq!(run.dispatch_id.as_deref(), Some("darkmux-coding-refresh-rotation-1"));
    }

    #[test]
    fn lab_summary_to_run_carries_no_session_id_when_the_summary_has_none() {
        let summary = minimal_lab_summary("live/case-3", false, false);
        assert_eq!(summary.session_id, None, "this test's own premise");
        let run = lab_summary_to_run(&summary, None, FIXTURE_NOW_MS, None);
        assert_eq!(run.dispatch_id, None);
    }

    /// Why: #1907.
    #[test]
    fn lab_summary_to_run_abandoned_carries_no_terminal_reason() {
        let summary = minimal_lab_summary("dead/case-1", false, false);
        let far_future_ms = summary.mtime_ms + stale_after_ms() + 5_000;
        let run = lab_summary_to_run(&summary, None, far_future_ms, None);
        assert_eq!(run.status, RunStatus::Abandoned);
        assert_eq!(run.abandoned_reason, Some(AbandonReason::NoTerminal));
    }

    /// Why: #2462, #1946.
    #[test]
    fn lab_summary_to_run_signal_interrupted_carries_aborted_not_no_terminal() {
        use darkmux_lab::lab::lifecycle::LifecycleStatus as Lc;
        // Fresh `mtime_ms`, so the reason comes from the record, not staleness.
        let summary = lab_summary_with_lifecycle_error(
            "dead/case-2",
            false,
            false,
            Some(Lc::Interrupted),
            Some("hosted dispatch interrupted by an operator signal (SIGINT/SIGTERM/SIGHUP)"),
        );
        let run = lab_summary_to_run(&summary, None, summary.mtime_ms, None);
        assert_eq!(run.status, RunStatus::Abandoned);
        assert_eq!(
            run.abandoned_reason,
            Some(AbandonReason::Aborted),
            "a signal-interrupted lifecycle record reached a terminal write and names its cause \
             — it must not render as \"no ending recorded\""
        );
    }

    /// Why: #2462.
    #[test]
    fn lab_summary_to_run_drop_written_interrupted_stays_no_terminal() {
        use darkmux_lab::lab::lifecycle::LifecycleStatus as Lc;
        let summary =
            lab_summary_with_lifecycle_error("dead/case-3", false, false, Some(Lc::Interrupted), None);
        let run = lab_summary_to_run(&summary, None, summary.mtime_ms, None);
        assert_eq!(run.status, RunStatus::Abandoned);
        assert_eq!(
            run.abandoned_reason,
            Some(AbandonReason::NoTerminal),
            "a Drop-written Interrupted record carries no cause at all — calling it a deliberate \
             human teardown invents intent the record never claimed"
        );
    }

    /// Why: #1584.
    #[test]
    fn lab_summary_to_run_always_carries_an_activity_ts() {
        let unfinished =
            lab_summary_to_run(&minimal_lab_summary("live/wip", false, false), None, FIXTURE_NOW_MS, None);
        assert_eq!(unfinished.status, RunStatus::Running);
        assert_eq!(unfinished.started_ts, None);
        assert_eq!(unfinished.completed_ts, None, "an unfinished run never completed");
        assert_eq!(
            unfinished.updated_ts,
            Some(1_700_000_000),
            "an unfinished lab run must still be orderable by its newest-artifact time"
        );

        let finished =
            lab_summary_to_run(&minimal_lab_summary("live/done", true, false), None, FIXTURE_NOW_MS, None);
        assert_eq!(finished.updated_ts, Some(1_700_000_000));
        assert_eq!(finished.completed_ts, Some(1_700_000_000));
    }

    /// The fixture's newest-artifact time is 1_700_000_000_000 ms, so "now" for
    /// a run that is still live is that instant — an idle age of zero.
    const FIXTURE_NOW_MS: u64 = 1_700_000_000_000;

    /// Pinned to the built-in budget: the environment owns `stale_after_ms()`. Why: #1621, #2682.
    #[test]
    #[serial_test::serial]
    fn an_unfinished_lab_run_stops_reading_as_live_once_it_goes_quiet() {
        let _budget = InactivityBudgetGuard::seconds(600);
        let summary = minimal_lab_summary("live/killed", false, false);

        assert_eq!(
            lab_run_status(&summary, FIXTURE_NOW_MS, None),
            RunStatus::Running,
            "a run whose artifact was just written IS live"
        );

        let inside = FIXTURE_NOW_MS + stale_after_ms() - 1_000;
        assert_eq!(lab_run_status(&summary, inside, None), RunStatus::Running);

        let outside = FIXTURE_NOW_MS + stale_after_ms() + 1_000;
        assert_eq!(
            lab_run_status(&summary, outside, None),
            RunStatus::Abandoned,
            "a run untouched for longer than the watchdog budget cannot be live"
        );

        // The freshest of the operator's 49 stuck runs was 2.6h old. Why: #1621.
        let two_point_six_hours = FIXTURE_NOW_MS + (2.6 * 3_600_000.0) as u64;
        assert_eq!(lab_run_status(&summary, two_point_six_hours, None), RunStatus::Abandoned);
    }

    #[test]
    fn a_finished_lab_run_keeps_its_verdict_no_matter_how_old() {
        let ancient = FIXTURE_NOW_MS + 400 * 24 * 3_600_000;
        assert_eq!(
            lab_run_status(&minimal_lab_summary("old/done", true, false), ancient, None),
            RunStatus::Complete
        );
        assert_eq!(
            lab_run_status(&minimal_lab_summary("old/degen", true, true), ancient, None),
            RunStatus::Error
        );
    }

    /// The derivation is swept over pinned budgets; the default is read with the knob cleared.
    /// Why: #2682.
    #[test]
    #[serial_test::serial]
    fn the_staleness_window_tracks_the_runtime_inactivity_budget() {
        for secs in [1u64, 5, 30, 300, 600, 3600, 7200, 86_400, 172_800] {
            let _budget = InactivityBudgetGuard::seconds(secs);
            assert_eq!(
                darkmux_types::config_access::inactivity_timeout_seconds(),
                secs,
                "the knob is the top tier and is read live"
            );
            assert_eq!(
                stale_after_ms(),
                secs * 2_000,
                "twice the watchdog budget, in ms — at {secs}s"
            );
        }

        let _default = InactivityBudgetGuard::unset();
        assert_eq!(
            darkmux_types::config_access::inactivity_timeout_seconds(),
            600,
            "the shipped default inactivity budget"
        );
        assert_eq!(stale_after_ms(), 600 * 2_000, "a 20-minute staleness window by default");
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn an_unbounded_inactivity_budget_never_reads_a_live_run_abandoned() {
        let _budget = InactivityBudgetGuard::seconds(0);
        assert_eq!(stale_after_ms(), UNBOUNDED_STALE_AFTER_MS, "0 is the unbounded reading, not a 0ms window");
        assert_eq!(runs_policy().stale_after_ms, UNBOUNDED_STALE_AFTER_MS);
        let summary = minimal_lab_summary("live/unbounded", false, false);
        assert_eq!(
            lab_run_status(&summary, FIXTURE_NOW_MS + 1_000, None),
            RunStatus::Running,
            "a live run under an unbounded inactivity budget must read running"
        );
        assert_eq!(
            lab_run_status(&summary, FIXTURE_NOW_MS + 30 * 86_400_000, None),
            RunStatus::Running,
            "nothing bounds the quiet period, so age alone never abandons it"
        );
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn the_unbounded_window_on_the_wire_is_the_viewers_largest_safe_integer() {
        let _budget = InactivityBudgetGuard::seconds(0);
        let wire = serde_json::to_value(runs_policy()).unwrap();
        const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
        assert_eq!(wire["stale_after_ms"].as_u64(), Some(MAX_SAFE_INTEGER), "{wire}");
    }


    /// No `waiting` phase here: a held call is `Running`.
    fn daemon_judgement(agg: &SessionAgg, opened: bool, now_ms: u64) -> (&'static str, RunStatus, Option<AbandonReason>) {
        let ended = agg.terminal_status.map(|status| {
            let reason = (status == RunStatus::Abandoned)
                .then_some(if agg.stopped_by_operator { AbandonReason::Aborted } else { AbandonReason::NoTerminal });
            (status, reason)
        });
        // Nothing opened: not a run, though its session may have recorded
        // its end (`RunFold::recorded_end`).
        if !opened {
            let (status, reason) = ended.unwrap_or((RunStatus::Planned, None));
            return ("not_started", status, reason);
        }
        if let Some((status, reason)) = ended {
            return ("closed", status, reason);
        }
        if session_is_live(agg, now_ms) {
            return ("running", RunStatus::Running, None);
        }
        ("stale", RunStatus::Abandoned, Some(AbandonReason::NoTerminal))
    }

    /// `tests/lifecycle/cases.json`, the same file the viewer's `lifecycle.corpus.test.ts` asserts.
    /// A case the daemon cannot judge names why (`server_skip_reason`).
    #[test]
    #[serial_test::serial]
    fn lifecycle_corpus() {
        let _default = InactivityBudgetGuard::unset();
        let doc: serde_json::Value = serde_json::from_str(include_str!("../../../tests/lifecycle/cases.json")).expect("the corpus parses");
        let policy = runs_policy();
        assert_eq!(doc["policy"]["stale_after_ms"].as_u64(), Some(policy.stale_after_ms), "the corpus is judged at the published policy");
        assert_eq!(doc["policy"]["budget_wait_grace_ms"].as_u64(), Some(policy.budget_wait_grace_ms));
        let mut judged = 0;
        for case in doc["cases"].as_array().expect("cases") {
            let name = case["name"].as_str().unwrap_or("?");
            if case.get("server").and_then(|v| v.as_bool()) == Some(false) {
                assert!(case["server_skip_reason"].as_str().is_some_and(|r| !r.is_empty()), "{name}: a skipped case says why");
                continue;
            }
            let now_s = parse_flow_ts(case["as_of"].as_str().expect("as_of")).expect("as_of parses");
            let mut idx: HashMap<String, SessionAgg> = HashMap::new();
            for r in case["records"].as_array().expect("records") {
                let ts = r["ts"].as_str().and_then(parse_flow_ts);
                if ts.is_none_or(|t| t <= now_s) {
                    fold_session_record(&mut idx, r);
                }
            }
            settle_session_index(&mut idx);
            let sid = case["run"]["session_id"].as_str().or(case["records"][0]["session_id"].as_str()).expect("session_id");
            let Some(agg) = idx.get(sid) else {
                assert_eq!(case["phase"], "not_started", "{name}: no record of the session is in yet");
                judged += 1;
                continue;
            };
            let scoped = case["run"]["mission_id"].as_str().map(|m| agg.for_mission(m));
            let (phase, status, reason) = match &scoped {
                Some(None) => ("not_started", RunStatus::Planned, None),
                Some(Some(mine)) => daemon_judgement(mine, mine.lifecycle.latest_of(case["run"]["mission_id"].as_str().unwrap_or_default()).is_some(), now_s * 1_000),
                None => daemon_judgement(agg, agg.lifecycle.latest().is_some(), now_s * 1_000),
            };
            let want_phase = match case["phase"].as_str().expect("phase") {
                "open" | "waiting" => "running",
                other => other,
            };
            assert_eq!(phase, want_phase, "{name}: phase");
            assert_eq!(serde_json::to_value(status).unwrap(), case["status"], "{name}: status");
            assert_eq!(reason.map(|r| serde_json::to_value(r).unwrap()), case.get("abandoned_reason").cloned(), "{name}: abandoned_reason");
            judged += 1;
        }
        assert!(judged >= 30, "the daemon judges the corpus, not a token few ({judged})");
    }

    #[test]
    #[serial_test::serial]
    fn the_published_policy_follows_the_inactivity_budget() {
        let _budget = InactivityBudgetGuard::seconds(60);
        assert_eq!(runs_policy(), RunsPolicy { stale_after_ms: 120_000, budget_wait_grace_ms: 60_000 });
    }


    /// Why: #1915.
    #[test]
    fn earliest_by_start_returns_the_id_paired_with_the_winning_agg() {
        let later = SessionAgg { start_ts: Some("2026-01-01T09:00:00Z".to_string()), ..Default::default() };
        let earlier = SessionAgg { start_ts: Some("2026-01-01T08:00:00Z".to_string()), ..Default::default() };
        // Later session first, so taking the first pair cannot pass by luck.
        let pairs = [("later-sess", &later), ("earlier-sess", &earlier)];
        let (id, agg) = earliest_by_start(&pairs).expect("a session with a start_ts must win");
        assert_eq!(id, "earlier-sess");
        assert_eq!(agg.start_ts.as_deref(), Some("2026-01-01T08:00:00Z"));
    }

    #[test]
    fn earliest_by_start_excludes_a_session_with_no_start_ts_even_when_listed_first() {
        let no_start = SessionAgg::default();
        let has_start = SessionAgg { start_ts: Some("2026-01-01T08:00:00Z".to_string()), ..Default::default() };
        let pairs = [("no-start-sess", &no_start), ("has-start-sess", &has_start)];
        let (id, _) = earliest_by_start(&pairs).unwrap();
        assert_eq!(id, "has-start-sess");
    }

    #[test]
    fn earliest_by_start_falls_back_to_the_first_pair_when_nothing_has_a_start_ts() {
        let a = SessionAgg { role: Some("coder".to_string()), ..Default::default() };
        let b = SessionAgg { role: Some("reviewer".to_string()), ..Default::default() };
        let pairs = [("sess-a", &a), ("sess-b", &b)];
        let (id, agg) = earliest_by_start(&pairs).unwrap();
        assert_eq!(id, "sess-a");
        assert_eq!(agg.role.as_deref(), Some("coder"));
    }

    // Two mission ids under one session mark it ambiguous; one mission's many records do not.
    // Why: #1918.

    #[test]
    fn build_flow_session_index_two_records_same_session_different_mission_is_ambiguous() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-08-07T07:57:43Z",
                    "action": "step.start",
                    "session_id": "task-__panel_args__",
                    "mission_id": "acp-ephemeral-pr-view-1786089463406811000-1",
                    "source": "scheduler",
                }),
                serde_json::json!({
                    "ts": "2026-08-07T07:58:00Z",
                    "action": "step.start",
                    "session_id": "task-__panel_args__",
                    "mission_id": "acp-ephemeral-pr-list-1786091297730112000-2",
                    "source": "scheduler",
                }),
            ],
        );
        let idx = build_flow_session_index(tmp.path(), &[], RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        let agg = idx.get("task-__panel_args__").expect("session indexed");
        assert!(
            agg.is_ambiguous(),
            "two DIFFERENT mission_id values under one session_id must mark it ambiguous: {agg:?}"
        );
    }

    #[test]
    fn build_flow_session_index_two_records_same_session_same_mission_is_not_ambiguous() {
        // The inverted case: one mission's own several step records.
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-08-07T07:57:43Z",
                    "action": "step.start",
                    "session_id": "crew-dispatch-coder-1",
                    "mission_id": "mission-a",
                    "source": "scheduler",
                }),
                serde_json::json!({
                    "ts": "2026-08-07T07:58:00Z",
                    "action": "step.complete",
                    "session_id": "crew-dispatch-coder-1",
                    "mission_id": "mission-a",
                    "source": "scheduler",
                }),
            ],
        );
        let idx = build_flow_session_index(tmp.path(), &[], RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        let agg = idx.get("crew-dispatch-coder-1").expect("session indexed");
        assert!(
            !agg.is_ambiguous(),
            "repeated records naming the SAME mission_id must not be flagged ambiguous: {agg:?}"
        );
    }


    #[test]
    fn build_flow_session_index_resolves_endpoint_from_complete_only() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T10:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "sess-1",
                    "handle": "reviewer",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T10:05:00Z",
                    "action": "dispatch.complete",
                    "session_id": "sess-1",
                    "handle": "reviewer",
                    "model": "gpt-4o",
                    "payload": { "endpoint": "azure:host/gpt-4o" },
                }),
            ],
        );
        let idx = build_flow_session_index(tmp.path(), &[], RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        let agg = idx.get("sess-1").expect("session indexed");
        assert_eq!(agg.endpoint.as_deref(), Some("azure:host/gpt-4o"));
        assert_eq!(agg.terminal_status, Some(RunStatus::Complete));
        assert_eq!(agg.model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn build_flow_session_index_session_end_only_is_abandoned() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T10:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "sess-2",
                    "handle": "coder",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T10:20:00Z",
                    "action": "session.end",
                    "session_id": "sess-2",
                }),
            ],
        );
        let idx = build_flow_session_index(tmp.path(), &[], RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        assert_eq!(idx["sess-2"].terminal_status, Some(RunStatus::Abandoned));
    }

    /// A redundant later `session.end` never flips a dispatch terminal. Why: #2344.
    #[test]
    fn build_flow_session_index_dispatch_error_wins_over_a_later_redundant_session_end() {
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T10:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "sess-3",
                    "handle": "coder",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T10:00:05Z",
                    "action": "dispatch.error",
                    "session_id": "sess-3",
                    "handle": "coder",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T10:00:20Z",
                    "action": "session.end",
                    "session_id": "sess-3",
                }),
            ],
        );
        let idx = build_flow_session_index(tmp.path(), &[], RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        assert_eq!(idx["sess-3"].terminal_status, Some(RunStatus::Error));
    }

    #[test]
    fn build_flow_session_index_never_indexes_a_session_from_beyond_the_scan_window() {
        // 2000-01-01 is always outside the scan window.
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            "2000-01-01",
            &[serde_json::json!({
                "ts": "2000-01-01T09:00:00Z",
                "action": "dispatch.start",
                "session_id": "ancient-orphan-sess",
                "handle": "coder",
            })],
        );
        let idx = build_flow_session_index(tmp.path(), &[], RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        assert!(
            !idx.contains_key("ancient-orphan-sess"),
            "a session older than the scan window must never be indexed at all"
        );
    }

    #[test]
    fn build_flow_session_index_tracks_last_activity_from_a_non_lifecycle_record() {
        // Why: #1642.
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T10:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "ticking-sess",
                    "handle": "coder",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T10:15:00Z",
                    "action": "tool.completed",
                    "session_id": "ticking-sess",
                }),
            ],
        );
        let idx = build_flow_session_index(tmp.path(), &[], RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        let agg = idx.get("ticking-sess").expect("session indexed");
        assert_eq!(
            agg.last_activity_ts.as_deref(),
            Some("2026-07-24T10:15:00Z"),
            "a non-lifecycle record must still advance the liveness clock"
        );
    }

    #[test]
    fn build_flow_session_index_keeps_the_newest_activity_not_the_last_seen() {
        // Records out of order, so only the newest-wins compare can pass. Why: #1642.
        let tmp = TempDir::new().unwrap();
        write_day_file(
            tmp.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T10:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "outoforder-sess",
                    "handle": "coder",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T10:30:00Z",
                    "action": "dispatch.turn.heartbeat",
                    "session_id": "outoforder-sess",
                }),
                // Older than the one above, and written after it.
                serde_json::json!({
                    "ts": "2026-07-24T10:05:00Z",
                    "action": "tool.completed",
                    "session_id": "outoforder-sess",
                }),
            ],
        );
        let idx = build_flow_session_index(tmp.path(), &[], RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        let agg = idx.get("outoforder-sess").expect("session indexed");
        assert_eq!(
            agg.last_activity_ts.as_deref(),
            Some("2026-07-24T10:30:00Z"),
            "an older record arriving late must not rewind the liveness clock: \
             rewinding it would age a live session into Abandoned"
        );
    }


    #[test]
    fn ghost_runs_skips_a_session_already_covered_by_mission_id() {
        let mut idx = HashMap::new();
        idx.insert(
            "sess-3".to_string(),
            SessionAgg {
                mission_id: Some("real-mission-1".to_string()),
                has_start: true,
                start_ts: Some("2026-07-24T10:00:00Z".to_string()),
                ..Default::default()
            },
        );
        let mut known_missions = HashSet::new();
        known_missions.insert("real-mission-1".to_string());
        let ghosts = ghost_runs(&idx, &known_missions, &HashSet::new(), &HashSet::new(), now_unix() * 1_000);
        assert!(ghosts.is_empty(), "a session covered by a loaded mission must not double-list");
    }

    #[test]
    fn ghost_runs_skips_a_session_already_covered_by_session_id() {
        // A session claimed by id (a lab run's own dispatch session): its
        // records carry no mission, so dedup keys on the session id.
        let mut idx = HashMap::new();
        idx.insert(
            "crew-dispatch-coder-abc".to_string(),
            SessionAgg { mission_id: None, has_start: true, ..Default::default() },
        );
        let mut known_sessions = HashSet::new();
        known_sessions.insert("crew-dispatch-coder-abc".to_string());
        let ghosts = ghost_runs(&idx, &HashSet::new(), &known_sessions, &HashSet::new(), now_unix() * 1_000);
        assert!(ghosts.is_empty());
    }

    #[test]
    fn ghost_runs_synthesizes_an_untracked_dispatch_run() {
        let mut idx = HashMap::new();
        idx.insert(
            "orphan-sess".to_string(),
            SessionAgg {
                mission_id: None,
                has_start: true,
                role: Some("coder".to_string()),
                model: Some("qwen3.6".to_string()),
                start_ts: Some("2026-07-24T10:00:00Z".to_string()),
                last_activity_ts: Some("2026-07-24T10:00:00Z".to_string()),
                ..Default::default()
            },
        );
        let now_ms = parse_flow_ts("2026-07-24T10:00:00Z").unwrap() * 1_000;
        let ghosts = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), now_ms);
        assert_eq!(ghosts.len(), 1);
        let g = &ghosts[0];
        assert_eq!(g.id, "orphan-sess");
        assert_eq!(g.kind, RunKind::Dispatch);
        assert_eq!(g.status, RunStatus::Running);
        assert!(!g.tracked);
        assert_eq!(g.role.as_deref(), Some("coder"));
        // Why: #1915.
        assert_eq!(g.dispatch_id.as_deref(), Some("orphan-sess"));
    }

    fn live_ghost_agg(machine: &str) -> SessionAgg {
        SessionAgg {
            has_start: true,
            machine: Some(machine.to_string()),
            role: Some("radio-host".to_string()),
            start_ts: Some("2026-07-24T10:00:00Z".to_string()),
            last_activity_ts: Some("2026-07-24T10:00:00Z".to_string()),
            ..Default::default()
        }
    }

    fn sender_session(run: &str) -> darkmux_types::session_id::SessionId {
        use darkmux_types::session_id::{RunId, SessionId};
        SessionId::adhoc(RunId::standalone(run).unwrap(), "radio-host", "n1")
    }

    /// Why: #3016.
    #[test]
    fn a_relayed_run_is_one_executor_row_naming_where_it_was_asked() {
        let sender = sender_session("radio");
        let relayed = darkmux_types::session_id::SessionId::relay(sender.clone(), "MacBook-Pro").wire();
        let mut idx = HashMap::new();
        idx.insert(sender.wire(), SessionAgg { machine: Some("MacBook-Pro".into()), ..Default::default() });
        idx.insert(relayed.clone(), live_ghost_agg("darkbook"));
        let now_ms = parse_flow_ts("2026-07-24T10:00:00Z").unwrap() * 1_000;
        let ghosts = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), now_ms);
        assert_eq!(ghosts.len(), 1, "one relayed run is one row: {ghosts:?}");
        assert_eq!(ghosts[0].id, relayed);
        assert_eq!(ghosts[0].machine.as_deref(), Some("darkbook"), "the executor owns the row");
        assert_eq!(
            ghosts[0].relay,
            Some(RunRelay { asked_on_machine: "MacBook-Pro".into(), sender_run: None }),
            "a radio asker has no run row to point at, so none is named"
        );
    }

    /// (#3016) A mission asker's run id is a real row, so it is carried.
    #[test]
    fn a_mission_asker_names_its_run() {
        use darkmux_types::session_id::{RunId, SessionId};
        let sender = SessionId::step(RunId::mission("review-17").unwrap(), "probe");
        let relay = run_relay(&SessionId::relay(sender, "MacBook-Pro").wire()).expect("a relay");
        assert_eq!(relay.sender_run.as_deref(), Some("review-17"));
        assert_eq!(run_relay(&sender_session("radio").wire()), None, "a non-relay id has no origin");
    }

    /// (#3016) Two sessions that merely look alike stay two rows.
    #[test]
    fn ghost_runs_keep_an_unrelated_pair_as_two_rows() {
        let relayed = darkmux_types::session_id::SessionId::relay(sender_session("radio-1"), "MacBook-Pro").wire();
        let mut idx = HashMap::new();
        idx.insert(sender_session("radio-2").wire(), live_ghost_agg("MacBook-Pro"));
        idx.insert(relayed, live_ghost_agg("darkbook"));
        let now_ms = parse_flow_ts("2026-07-24T10:00:00Z").unwrap() * 1_000;
        let ghosts = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), now_ms);
        assert_eq!(ghosts.len(), 2, "{ghosts:?}");
        assert_eq!(ghosts.iter().filter(|g| g.relay.is_some()).count(), 1);
    }

    /// The guard applies to ghosts too, though one should never be ambiguous. Why: #1918.
    #[test]
    fn ghost_runs_suppresses_session_id_when_the_session_is_ambiguous() {
        let mut idx = HashMap::new();
        let mut collided = SessionAgg {
            mission_id: None,
            has_start: true,
            role: Some("coder".to_string()),
            start_ts: Some("2026-07-24T10:00:00Z".to_string()),
            last_activity_ts: Some("2026-07-24T10:00:00Z".to_string()),
            ..Default::default()
        };
        collided.mission_ids_seen.insert("mission-a".to_string());
        collided.mission_ids_seen.insert("mission-b".to_string());
        idx.insert("colliding-sess".to_string(), collided);
        let now_ms = parse_flow_ts("2026-07-24T10:00:00Z").unwrap() * 1_000;
        let ghosts = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), now_ms);
        assert_eq!(ghosts.len(), 1, "the row itself is still real and still emitted: {ghosts:?}");
        let g = &ghosts[0];
        assert_eq!(g.id, "colliding-sess");
        assert_eq!(
            g.dispatch_id, None,
            "an ambiguous session must never be handed out as a drill target, ghost or not: {g:?}"
        );
    }

    #[test]
    fn ghost_runs_never_synthesizes_a_session_with_no_start() {
        let mut idx = HashMap::new();
        idx.insert(
            "no-start-sess".to_string(),
            SessionAgg { has_start: false, ..Default::default() },
        );
        let ghosts = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), now_unix() * 1_000);
        assert!(ghosts.is_empty());
    }

    /// Why: #2902.
    #[test]
    fn ghost_runs_a_budget_held_call_is_a_run_before_its_start() {
        let base_ts = "2000-01-01T00:00:00Z";
        let base_ms = parse_flow_ts(base_ts).unwrap() * 1_000;
        let wait = serde_json::json!({ "ts": base_ts, "action": "budget.wait", "session_id": "held", "payload": { "scope": "endpoint", "message": "waiting", "wait_ms": 86_000_000 } });
        let mut idx = HashMap::new();
        fold_session_record(&mut idx, &wait);
        settle_session_index(&mut idx);
        let held = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), base_ms + 3 * 3_600_000);
        assert_eq!(held.len(), 1, "a waiting session with no start yet is a run");
        assert_eq!(held[0].status, RunStatus::Running, "running while it waits, hours past the staleness window");

        let stop = serde_json::json!({ "ts": "2000-01-01T04:00:00Z", "action": "budget.stop", "session_id": "held", "payload": { "scope": "endpoint", "message": "stopped", "reason": "mission `m` is aborted" } });
        fold_session_record(&mut idx, &stop);
        settle_session_index(&mut idx);
        let stopped = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), base_ms + 5 * 3_600_000);
        assert_eq!(stopped[0].status, RunStatus::Abandoned);
        assert_eq!(stopped[0].abandoned_reason, Some(AbandonReason::Aborted));
    }


    #[test]
    fn ghost_runs_judge_a_peer_session_by_its_own_clock() {
        // The peer's clock runs 30 minutes slow. Why: #3017.
        let base_ts = "2000-01-01T00:00:00Z";
        let base_ms = parse_flow_ts(base_ts).unwrap() * 1_000;
        let daemon_now = base_ms + 30 * 60 * 1_000;
        let session = |clock_now_ms: Option<u64>| {
            let mut idx = HashMap::new();
            idx.insert(
                "peer-sess".to_string(),
                SessionAgg { has_start: true, last_activity_ts: Some(base_ts.to_string()), clock_now_ms, ..Default::default() },
            );
            ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), daemon_now)
        };
        assert_eq!(session(None)[0].status, RunStatus::Abandoned, "judged by this daemon's clock it is 30 minutes quiet");
        assert_eq!(session(Some(base_ms + 1_000))[0].status, RunStatus::Running, "its own clock says it just wrote");
        // And the other way: the peer's own clock moved on past the budget, so
        // a session that has been quiet that long on ITS clock has stopped.
        let quiet = session(Some(base_ms + stale_after_ms() + 1_000));
        assert_eq!(quiet[0].status, RunStatus::Abandoned);
    }

    /// Why: #3017.
    #[test]
    fn peer_clocks_are_read_once_per_ttl() {
        let cache = std::sync::Mutex::new(None);
        let t0 = std::time::Instant::now();
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            PeerClocks { now_ms: HashMap::from([("u".to_string(), 7)]), ..Default::default() }
        };
        assert_eq!(PeerClocks::cached_in(&cache, t0, read).now_ms["u"], 7);
        assert_eq!(PeerClocks::cached_in(&cache, t0 + PEER_CLOCKS_CACHE_TTL / 2, read).now_ms["u"], 7);
        assert_eq!(reads.get(), 1, "a second build inside the TTL reuses the read");
        PeerClocks::cached_in(&cache, t0 + PEER_CLOCKS_CACHE_TTL * 2, read);
        assert_eq!(reads.get(), 2, "past the TTL it reads again");
    }

    #[test]
    fn a_reporting_peers_sessions_get_its_beat_clock() {
        let sess = |uid: &str| SessionAgg { machine_uid: Some(uid.to_string()), ..Default::default() };
        let mut idx = HashMap::new();
        idx.insert("slow".to_string(), sess("PEER-UID-0001"));
        idx.insert("silent".to_string(), sess("GONE-UID-0002"));
        idx.insert("mine".to_string(), sess(darkmux_hardware::machine_uid().unwrap_or("local")));
        idx.insert("anon".to_string(), SessionAgg::default());
        let beat = |uid: &str, ts: u64| darkmux_flow::presence::PresenceBeat {
            machine_uid: uid.to_string(),
            display_name: "darkbook".into(),
            schema_version: "2.0.0".into(),
            beat_ts_ms: ts,
            specs: None,
            darkmux_version: None,
            fleet_mode: None,
        };
        let mut beats = vec![beat("peer-uid-0001", 1_000_000)];
        if let Some(me) = darkmux_hardware::machine_uid() {
            beats.push(beat(me, 5_000_000));
        }
        PeerClocks::from_beats(&beats).apply(&mut idx);
        assert_eq!(idx["slow"].clock_now_ms, Some(1_000_000), "uids compare case-insensitively");
        assert_eq!(idx["silent"].clock_now_ms, None, "no live beat: not reporting, judged by this daemon's clock");
        assert_eq!(idx["mine"].clock_now_ms, None, "this machine's own sessions keep this machine's clock");
        assert_eq!(idx["anon"].clock_now_ms, None);
    }

    /// Every clock here is a fixed instant. Why: #3125.
    #[test]
    fn a_dispatch_whose_beat_is_gone_on_a_reporting_machine_is_not_running() {
        let start_ts = "2000-01-01T00:00:00Z";
        let start_ms = parse_flow_ts(start_ts).unwrap() * 1_000;
        let after = start_ms + 60_000;
        assert!(stale_after_ms() > 60_000, "the case is a run quiet for less than the staleness budget");
        let peer = "STUDIO-UID-3125";
        let build = |action: &str, uid: &str, clocks: PeerClocks, now: u64| {
            let mut idx = HashMap::new();
            fold_session_record(
                &mut idx,
                &serde_json::json!({ "ts": start_ts, "action": action, "session_id": "killed", "machine_id": "studio", "machine_uid": uid, "payload": { "beats": true } }),
            );
            settle_session_index(&mut idx);
            clocks.apply(&mut idx);
            ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), now)
        };
        let reporting = |now: u64, live: Option<HashSet<String>>| PeerClocks {
            now_ms: HashMap::from([(peer.to_ascii_lowercase(), now)]),
            live_sessions: live,
        };

        let killed = build("dispatch.start", peer, reporting(after, Some(HashSet::new())), after);
        assert_eq!(killed[0].status, RunStatus::Abandoned, "machine up, beat gone, no terminal: nothing runs it");
        assert_eq!(killed[0].abandoned_reason, Some(AbandonReason::NoTerminal));

        // The inverted cases, each of which must still read running.
        let beating = build("dispatch.start", peer, reporting(after, Some(HashSet::from(["killed".to_string()]))), after);
        assert_eq!(beating[0].status, RunStatus::Running, "a live beat is a live run");
        let unknown = build("dispatch.start", peer, reporting(after, None), after);
        assert_eq!(unknown[0].status, RunStatus::Running, "presence off or unread: no beat is known to be missing");
        let down = PeerClocks { live_sessions: Some(HashSet::new()), ..Default::default() };
        let partitioned = build("dispatch.start", peer, down, after);
        assert_eq!(partitioned[0].status, RunStatus::Running, "its machine is not reporting: that is `not reporting`, not an ending");
        let just_started = start_ms + BEAT_GONE_GRACE_MS - 1_000;
        let starting = build("dispatch.start", peer, reporting(just_started, Some(HashSet::new())), just_started);
        assert_eq!(starting[0].status, RunStatus::Running, "inside the grace its first beat may not be read yet");
        // A call its budget holds before any bookend: its wait's lapse judges
        // it, never its beat, whatever a record says.
        let mut held = HashMap::new();
        fold_session_record(
            &mut held,
            &serde_json::json!({ "ts": start_ts, "action": "budget.wait", "session_id": "held", "machine_id": "studio", "machine_uid": peer,
                "payload": { "scope": "endpoint", "message": "waiting", "wait_ms": 3_600_000 } }),
        );
        settle_session_index(&mut held);
        held.get_mut("held").unwrap().beats_promised = true;
        reporting(after, Some(HashSet::new())).apply(&mut held);
        assert!(held["held"].beat_lost, "the case under test: no beat on a reporting machine");
        assert!(session_is_live(&held["held"], after), "only a session a bookend opened is judged by its beat");

        // This machine's own run, while this machine's own beat is live.
        if let Some(mine) = darkmux_hardware::machine_uid() {
            let own_clocks = PeerClocks { now_ms: HashMap::from([(mine.to_ascii_lowercase(), after)]), live_sessions: Some(HashSet::new()) };
            let own = build("dispatch.start", mine, own_clocks, after);
            assert_eq!(own[0].status, RunStatus::Abandoned, "on its own machine too");
        }
    }

    /// Why: #3125.
    #[test]
    fn a_mission_whose_beats_are_gone_on_a_reporting_machine_is_not_running() {
        let start_ts = "2000-01-01T00:00:00Z";
        let after = parse_flow_ts(start_ts).unwrap() * 1_000 + 60_000;
        assert!(stale_after_ms() > 60_000);
        let peer = "STUDIO-UID-3125";
        let run_session = darkmux_types::session_id::SessionId::run(darkmux_types::session_id::RunId::mission("m-killed").unwrap()).wire();
        let task_session = darkmux_types::session_id::SessionId::task(darkmux_types::session_id::RunId::mission("m-killed").unwrap(), "coder").wire();
        let rec = |action: &str, session: &str| serde_json::json!({
            "ts": start_ts, "action": action, "handle": "coder", "mission_id": "m-killed",
            "session_id": session, "machine_id": "studio", "machine_uid": peer, "payload": { "beats": true },
        });
        let records = [rec("run.start", &run_session), rec("dispatch.start", &task_session)];
        let row = |live: HashSet<String>| {
            let mut idx = HashMap::new();
            let mut missions: HashMap<String, FlowMissionAgg> = HashMap::new();
            for r in &records {
                fold_session_record(&mut idx, r);
                missions.entry("m-killed".to_string()).or_default().fold_record(r);
            }
            settle_session_index(&mut idx);
            PeerClocks { now_ms: HashMap::from([(peer.to_ascii_lowercase(), after)]), live_sessions: Some(live) }.apply(&mut idx);
            peer_runs_from_index(&missions, &HashSet::new(), &idx, after).0.remove(0)
        };
        let killed = row(HashSet::new());
        assert_eq!(killed.status, RunStatus::Abandoned, "every beat gone on a reporting machine: nothing runs it");
        assert_eq!(killed.abandoned_reason, Some(AbandonReason::NoTerminal));
        // Between dispatches only the launcher beats, and that is enough.
        assert_eq!(row(HashSet::from([run_session.clone()])).status, RunStatus::Running);
    }

    /// Why: #3125.
    #[test]
    fn a_session_with_no_beat_promised_or_on_a_silent_machine_is_not_abandoned() {
        let Some(mine) = darkmux_hardware::machine_uid() else { return };
        let start_ts = "2000-01-01T00:00:00Z";
        let after = parse_flow_ts(start_ts).unwrap() * 1_000 + 60_000;
        let run_session = darkmux_types::session_id::SessionId::run(darkmux_types::session_id::RunId::mission("panel-1").unwrap()).wire();
        let row = |payload: serde_json::Value, clocks: PeerClocks| {
            let r = serde_json::json!({
                "ts": start_ts, "action": "run.start", "handle": "pr-merge", "mission_id": "panel-1",
                "session_id": run_session, "machine_id": "a-peer-name-no-host-has", "machine_uid": mine, "payload": payload,
            });
            let mut idx = HashMap::new();
            let mut missions: HashMap<String, FlowMissionAgg> = HashMap::new();
            fold_session_record(&mut idx, &r);
            missions.entry("panel-1".to_string()).or_default().fold_record(&r);
            settle_session_index(&mut idx);
            clocks.apply(&mut idx);
            peer_runs_from_index(&missions, &HashSet::new(), &idx, after).0.remove(0)
        };
        let my_beat = || PeerClocks { now_ms: HashMap::from([(mine.to_ascii_lowercase(), after)]), live_sessions: Some(HashSet::new()) };
        let panel = row(serde_json::json!({}), my_beat());
        assert_eq!(panel.status, RunStatus::Running, "a run that promised no beat lost nothing");
        let silent = row(serde_json::json!({ "beats": true }), PeerClocks { now_ms: HashMap::new(), live_sessions: Some(HashSet::new()) });
        assert_eq!(silent.status, RunStatus::Running, "this machine's own beat is absent: its beats prove nothing");
        let gone = row(serde_json::json!({ "beats": true }), my_beat());
        assert_eq!(gone.status, RunStatus::Abandoned, "promised a beat, beat gone, on a machine that beats: it ended");
    }

    /// Why: #2891.
    #[test]
    #[serial_test::serial]
    fn runs_built_incrementally_equal_runs_built_from_scratch() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let dir = flows.path();
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let (yesterday, today) = (day_string_from_epoch_ms(now_ms - 86_400_000), today());
        let at = |day: &str, s: u32| format!("{day}T00:00:{:02}Z", s % 60);
        let session = |day: &str, sid: &str, mid: Option<&str>, s: u32| {
            let mut recs = vec![
                serde_json::json!({ "ts": at(day, s), "action": "dispatch.start", "session_id": sid, "handle": "coder", "model": "m", "machine_id": "laptop", "payload": { "endpoint": "local" } }),
                serde_json::json!({ "ts": at(day, s + 1), "action": "telemetry.tokens", "category": "telemetry", "session_id": sid, "payload": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 } }),
                serde_json::json!({ "ts": at(day, s + 2), "action": "dispatch.complete", "session_id": sid }),
            ];
            if let Some(mid) = mid {
                for r in &mut recs {
                    r["mission_id"] = mid.into();
                }
                recs.push(serde_json::json!({ "ts": at(day, s + 3), "action": "mission.close", "session_id": sid, "mission_id": mid }));
                // A mission record naming no session: only the mission index folds it.
                recs.insert(0, serde_json::json!({ "ts": at(day, s), "action": "mission.start", "mission_id": mid, "machine_id": "studio" }));
            }
            recs
        };
        // A usage record naming no run, and a host sample naming nothing.
        let loose = |day: &str, s: u32| {
            vec![
                serde_json::json!({ "ts": at(day, s), "action": "telemetry.tokens", "category": "telemetry", "payload": { "prompt_tokens": 7, "completion_tokens": 1, "total_tokens": 8 } }),
                serde_json::json!({ "ts": at(day, s), "action": "machine.telemetry", "machine_id": "laptop" }),
            ]
        };
        let append = |day: &str, recs: &[serde_json::Value]| {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{day}.jsonl"))).unwrap();
            for r in recs {
                writeln!(f, "{}", serde_json::to_string(r).unwrap()).unwrap();
            }
        };
        let store = FlowRecordStore::new(feeds_runs_index);
        let body = |store: Option<&FlowRecordStore>| {
            let out = build_runs_judged_by(store, dir, None, &[], &ScanWindow::default_window(), &PeerClocks::default());
            let mut runs: Vec<String> = out.runs.iter().map(|r| serde_json::to_string(r).unwrap()).collect();
            runs.sort();
            (runs, serde_json::to_string(&out.usage).unwrap())
        };
        let agree = |step: &str| {
            // The one-shot walk folds every raw record, so a field the kept
            // form lost, or a record `feeds_runs_index` wrongly drops, shows here.
            let fresh = body(None);
            assert!(!fresh.0.is_empty(), "{step}: the fixture builds rows");
            assert_eq!(body(Some(&store)), fresh, "{step}: the incremental build differs from a scratch build");
        };
        append(&yesterday, &session(&yesterday, "s-a", None, 0));
        append(&yesterday, &loose(&yesterday, 5));
        append(&today, &session(&today, "s-b", Some("m-1"), 0));
        agree("first build");
        let parsed = store.lines_parsed();
        agree("repeat build");
        assert_eq!(store.lines_parsed(), parsed, "a repeat build with nothing appended parses no line");

        append(&today, &session(&today, "s-c", Some("m-1"), 10));
        append(&today, &loose(&today, 20));
        agree("appends");
        append(&yesterday, &session(&yesterday, "s-d", Some("m-2"), 30));
        agree("an append to an older day file");
        let day = dir.join(format!("{today}.jsonl"));
        std::fs::rename(&day, dir.join("rotated.old")).unwrap();
        append(&today, &session(&today, "s-e", None, 40));
        agree("rotation");
        std::fs::write(&day, "").unwrap();
        append(&today, &loose(&today, 50));
        agree("truncation");
    }

    /// Two independent builds stand in for the CLI and the daemon processes. Why: #3125.
    #[test]
    #[serial_test::serial]
    fn run_list_and_the_daemon_read_a_killed_session_alike() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let start_ts = "2000-01-01T00:00:00Z";
        let peer_now = parse_flow_ts(start_ts).unwrap() * 1_000 + 60_000;
        let peer = "STUDIO-UID-3125";
        write_day_file(
            flows.path(),
            &today(),
            &[serde_json::json!({
                "ts": start_ts, "action": "dispatch.start", "session_id": "killed-sess", "handle": "coder",
                "machine_id": "studio", "machine_uid": peer, "payload": { "beats": true },
            })],
        );
        let process = || {
            let clocks = PeerClocks { now_ms: HashMap::from([(peer.to_ascii_lowercase(), peer_now)]), live_sessions: Some(HashSet::new()) };
            let out = build_runs_judged_by(None, flows.path(), None, &[], &ScanWindow::default_window(), &clocks);
            let row = out.runs.iter().find(|r| r.id == "killed-sess").expect("the killed session's row").clone();
            (row.status, row.abandoned_reason)
        };
        let daemon = process();
        let run_list = process();
        assert_eq!(run_list, daemon, "a fresh process and a long-running one must agree");
        assert_eq!(run_list, (RunStatus::Abandoned, Some(AbandonReason::NoTerminal)));
    }

    /// Why: #3467.
    #[test]
    #[serial_test::serial]
    fn a_dispatch_starting_its_model_reads_starting_model_until_ready() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = now_unix() as i64;
        let ts = |back: i64| darkmux_flow::ts_utc_at(now - back);
        let rec = |action: &str, back: i64, payload: serde_json::Value| {
            serde_json::json!({
                "ts": ts(back), "action": action, "session_id": "tf-sess", "execution_id": "exec-tf",
                "handle": "coder", "model": "TF/m", "payload": payload,
            })
        };
        let model = |elapsed: Option<u64>| {
            let mut p = serde_json::json!({"engine": "tensorfold", "endpoint": "tf", "model": "TF/m"});
            if let Some(ms) = elapsed {
                p["elapsed_ms"] = ms.into();
            }
            p
        };
        // The same dispatch as a tracked crew-of-one mission, and a start left open three hours ago.
        darkmux_crew::lifecycle::save_mission(&minimal_mission(
            "disp-1",
            vec![],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "x".to_string(), origin: None }),
        ))
        .unwrap();
        let in_mission = |action: &str, back: i64, payload: serde_json::Value| {
            let mut r = rec(action, back, payload);
            r["session_id"] = "disp-1-sess".into();
            r["execution_id"] = "exec-disp".into();
            r["mission_id"] = "disp-1".into();
            r
        };
        let stale = |action: &str, payload: serde_json::Value| {
            let mut r = rec(action, 3 * 3_600, payload);
            r["session_id"] = "stale-sess".into();
            r["execution_id"] = "exec-stale".into();
            r
        };
        let mut lines = vec![
            rec("dispatch.start", 40, serde_json::json!({})),
            rec("dispatch.model.start", 39, model(None)),
            rec("dispatch.model.loading", 29, model(Some(10_000))),
            rec("dispatch.model.loading", 19, model(Some(20_000))),
            in_mission("dispatch.start", 40, serde_json::json!({})),
            in_mission("dispatch.model.start", 39, model(None)),
            in_mission("dispatch.model.loading", 29, model(Some(10_000))),
            stale("dispatch.start", serde_json::json!({})),
            stale("dispatch.model.start", model(None)),
        ];
        let rows = |lines: &[serde_json::Value]| {
            write_day_file(flows.path(), &today(), lines);
            build_runs_judged_by(None, flows.path(), None, &[], &ScanWindow::default_window(), &PeerClocks::default()).runs
        };
        let pick = |rows: &[Run], id: &str| rows.iter().find(|r| r.id == id).cloned().unwrap_or_else(|| panic!("no row {id}: {rows:?}"));
        let row = |lines: &[serde_json::Value]| pick(&rows(lines), "tf-sess");
        let first = rows(&lines);
        let mission = pick(&first, "disp-1");
        assert_eq!((mission.kind, mission.status), (RunKind::Dispatch, RunStatus::Running));
        assert_eq!((mission.activity, mission.activity_elapsed_ms), (Some(RunActivity::StartingModel), Some(10_000)), "a tracked dispatch reads it too");
        let gone = pick(&first, "stale-sess");
        assert_eq!(gone.status, RunStatus::Abandoned);
        assert_eq!((gone.activity, gone.activity_elapsed_ms), (None, None), "only a running run is doing anything");
        let starting = row(&lines);
        assert_eq!(starting.status, RunStatus::Running);
        assert_eq!((starting.activity, starting.activity_elapsed_ms), (Some(RunActivity::StartingModel), Some(20_000)));
        let wire = serde_json::to_value(&starting).unwrap();
        assert_eq!((wire["activity"].as_str(), wire["activity_elapsed_ms"].as_u64()), (Some("starting_model"), Some(20_000)));

        lines.push(rec("dispatch.model.ready", 15, model(Some(24_000))));
        let ready = row(&lines);
        assert_eq!(ready.status, RunStatus::Running);
        assert_eq!((ready.activity, ready.activity_elapsed_ms), (None, None));
        let wire = serde_json::to_value(&ready).unwrap();
        assert!(wire.get("activity").is_none() && wire.get("activity_elapsed_ms").is_none(), "absent, not null: {wire}");
    }

    /// Why: #3504.
    #[test]
    #[serial_test::serial]
    fn a_queued_dispatch_reads_queued_until_it_resumes() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = now_unix() as i64;
        let rec = |action: &str, back: i64, elapsed: Option<u64>| {
            let mut payload = serde_json::json!({"engine": "tensorfold", "endpoint": "tf", "model": "TF/m"});
            if let Some(ms) = elapsed {
                payload["elapsed_ms"] = ms.into();
            }
            serde_json::json!({
                "ts": darkmux_flow::ts_utc_at(now - back), "action": action, "session_id": "q-sess",
                "execution_id": "exec-q", "handle": "coder", "model": "TF/m", "payload": payload,
            })
        };
        let row = |lines: &[serde_json::Value]| {
            write_day_file(flows.path(), &today(), lines);
            let runs = build_runs_judged_by(None, flows.path(), None, &[], &ScanWindow::default_window(), &PeerClocks::default()).runs;
            runs.into_iter().find(|r| r.id == "q-sess").expect("the run")
        };
        let mut lines = vec![
            rec("dispatch.start", 50, None),
            rec("dispatch.queue.wait", 49, Some(0)),
            rec("dispatch.queue.wait", 29, Some(20_000)),
        ];
        let queued = row(&lines);
        assert_eq!(queued.status, RunStatus::Running);
        assert_eq!((queued.activity, queued.activity_elapsed_ms), (Some(RunActivity::Queued), Some(20_000)));
        assert_eq!(serde_json::to_value(&queued).unwrap()["activity"], "queued");
        lines.push(rec("dispatch.queue.resume", 20, Some(29_000)));
        let resumed = row(&lines);
        assert_eq!((resumed.activity, resumed.activity_elapsed_ms), (None, None), "resumed: no longer queued");
        lines.push(rec("dispatch.model.start", 19, None));
        assert_eq!(row(&lines).activity, Some(RunActivity::StartingModel));
        lines.truncate(3);
        lines.push(rec("dispatch.error", 10, None));
        let ended = row(&lines);
        assert_eq!((ended.activity, ended.activity_elapsed_ms), (None, None), "a wait its dispatch.error closed");
    }

    #[test]
    fn ghost_runs_fresh_session_is_running_stale_session_is_abandoned() {
        let base_ts = "2000-01-01T00:00:00Z";
        let base_ms = parse_flow_ts(base_ts).unwrap() * 1_000;
        let mut idx = HashMap::new();
        idx.insert(
            "fresh-or-stale".to_string(),
            SessionAgg {
                has_start: true,
                terminal_status: None,
                last_activity_ts: Some(base_ts.to_string()),
                ..Default::default()
            },
        );

        let inside_ms = base_ms + stale_after_ms() - 1_000;
        let fresh = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), inside_ms);
        assert_eq!(fresh[0].status, RunStatus::Running, "no terminal + recent activity must read live");

        // Why: #1642.
        let outside_ms = base_ms + stale_after_ms() + 1_000;
        let stale = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), outside_ms);
        assert_eq!(
            stale[0].status,
            RunStatus::Abandoned,
            "a ghost whose session died with no terminal must not read as live forever"
        );
        // Why: #1907.
        assert_eq!(stale[0].abandoned_reason, Some(AbandonReason::NoTerminal));
    }

    #[test]
    fn ghost_runs_terminal_status_always_wins_over_the_staleness_gate() {
        let mut idx = HashMap::new();
        idx.insert(
            "long-done".to_string(),
            SessionAgg {
                has_start: true,
                terminal_status: Some(RunStatus::Complete),
                last_activity_ts: Some("2000-01-01T00:00:00Z".to_string()),
                ..Default::default()
            },
        );
        let far_future_ms = (now_unix() + 999_999_999) * 1_000;
        let ghosts = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), far_future_ms);
        assert_eq!(ghosts[0].status, RunStatus::Complete, "a terminal verdict must never decay into Abandoned");
        // Why: #1907.
        assert_eq!(ghosts[0].abandoned_reason, None);
    }

    #[test]
    fn lab_mission_and_ghost_agree_on_liveness_at_the_same_idle_age() {
        // All three sources judged at the same idle age; a fourth kind must be added here by hand.
        // Why: #1642.
        const REF_TS: &str = "2000-01-01T00:00:00Z"; // the known reference point
        let ref_secs = parse_flow_ts(REF_TS).unwrap();
        let ref_ms = ref_secs * 1_000;

        let mut mission = minimal_mission("agree-1", vec![], None);
        mission.started_ts = Some(ref_secs);
        let session = SessionAgg {
            has_start: true,
            terminal_status: None,
            last_activity_ts: Some(REF_TS.to_string()),
            ..Default::default()
        };
        let mut lab_summary = minimal_lab_summary("agree-1-lab", false, false);
        lab_summary.mtime_ms = ref_ms;
        let mut ghost_idx = HashMap::new();
        ghost_idx.insert("agree-1-ghost".to_string(), session.clone());

        for (label, now_ms, want) in [
            ("just inside the budget", ref_ms + stale_after_ms() - 1_000, RunStatus::Running),
            ("just outside the budget", ref_ms + stale_after_ms() + 1_000, RunStatus::Abandoned),
            // Exactly at the budget: the only boundary where `<` and `<=` disagree. Why: #1642.
            ("exactly at the budget", ref_ms + stale_after_ms(), RunStatus::Running),
        ] {
            assert_eq!(lab_run_status(&lab_summary, now_ms, None), want, "lab disagreed {label}");
            assert_eq!(mission_run_status(&mission, &[&session], now_ms), want, "mission disagreed {label}");
            let ghosts = ghost_runs(&ghost_idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), now_ms);
            assert_eq!(ghosts[0].status, want, "ghost disagreed {label}");
        }
    }

    // build_runs end to end: one test per launch path. Why: #1523.

    #[test]
    #[serial_test::serial]
    fn build_runs_dispatch_mission_is_not_also_listed_as_a_ghost() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        // A crew-of-one mission as `build_graph` mints it. Why: #1509.
        let mission = minimal_mission(
            "dispatch-coder-1",
            vec!["dispatch-coder-1-phase".to_string()],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "fp".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase(
            "dispatch-coder-1-phase",
            "dispatch-coder-1",
            vec!["dispatch-coder-1-task".to_string()],
        );
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task(
            "dispatch-coder-1-task",
            "dispatch-coder-1-phase",
            vec!["dispatch-coder-1-step".to_string()],
            Some("coder"),
        );
        darkmux_crew::lifecycle::save_task("dispatch-coder-1", &task).unwrap();
        let step = minimal_step(
            "dispatch-coder-1-step",
            "dispatch-coder-1-task",
            Some("crew-dispatch-coder-xyz"),
        );
        darkmux_crew::lifecycle::save_step("dispatch-coder-1", "dispatch-coder-1-phase", &step).unwrap();

        // The dispatch's own flow records, carrying its mission.
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-coder-xyz", "mission_id": "dispatch-coder-1",
                    "handle": "coder",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T09:10:00Z",
                    "action": "dispatch.complete",
                    "session_id": "crew-dispatch-coder-xyz", "mission_id": "dispatch-coder-1",
                    "handle": "coder",
                    "model": "qwen3.6-35b-a3b",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 1, "exactly one Run — the tracked mission, no ghost duplicate: {runs:?}");
        assert_eq!(runs[0].id, "dispatch-coder-1");
        assert_eq!(runs[0].kind, RunKind::Dispatch);
        assert!(runs[0].tracked);
        assert_eq!(runs[0].role.as_deref(), Some("coder"));
        assert_eq!(runs[0].model.as_deref(), Some("qwen3.6-35b-a3b"));
    }

    /// Why: #1810.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_mission_older_than_the_flow_window_still_reports_its_durable_machine() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mut mission = minimal_mission(
            "ancient-mission-1",
            vec!["ancient-mission-1-phase".to_string()],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "fp".to_string(), origin: None }),
        );
        mission.machine = Some("durable-studio".to_string());
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase(
            "ancient-mission-1-phase",
            "ancient-mission-1",
            vec!["ancient-mission-1-task".to_string()],
        );
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task(
            "ancient-mission-1-task",
            "ancient-mission-1-phase",
            vec!["ancient-mission-1-step".to_string()],
            Some("coder"),
        );
        darkmux_crew::lifecycle::save_task("ancient-mission-1", &task).unwrap();
        let step = minimal_step(
            "ancient-mission-1-step",
            "ancient-mission-1-task",
            Some("crew-dispatch-ancient-xyz"),
        );
        darkmux_crew::lifecycle::save_step("ancient-mission-1", "ancient-mission-1-phase", &step).unwrap();

        write_day_file(
            flows.path(),
            "2020-01-01",
            &[
                serde_json::json!({
                    "ts": "2020-01-01T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-ancient-xyz",
                    "handle": "coder",
                    "machine_id": "flow-derived-machine-should-not-win",
                }),
                serde_json::json!({
                    "ts": "2020-01-01T09:10:00Z",
                    "action": "dispatch.complete",
                    "session_id": "crew-dispatch-ancient-xyz",
                    "handle": "coder",
                    "model": "qwen3.6-35b-a3b",
                    "machine_id": "flow-derived-machine-should-not-win",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 1, "exactly one Run — the tracked mission, no ghost duplicate: {runs:?}");
        assert_eq!(runs[0].id, "ancient-mission-1");
        assert!(runs[0].tracked);
        assert_eq!(
            runs[0].machine.as_deref(),
            Some("durable-studio"),
            "machine must come from the mission's OWN durable field, surviving the flow retention \
             window entirely — not from the (unreachable, out-of-window) flow session: {runs:?}"
        );
    }

    /// The mint-time host wins unconditionally; an executing host would need its own field.
    /// Why: #1810.
    #[test]
    #[serial_test::serial]
    fn build_runs_durable_machine_wins_over_a_disagreeing_live_flow_session() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mut mission = minimal_mission(
            "disagree-mission-1",
            vec!["disagree-mission-1-phase".to_string()],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "fp".to_string(), origin: None }),
        );
        mission.machine = Some("orchestrator-mint-host".to_string());
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase(
            "disagree-mission-1-phase",
            "disagree-mission-1",
            vec!["disagree-mission-1-task".to_string()],
        );
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task(
            "disagree-mission-1-task",
            "disagree-mission-1-phase",
            vec!["disagree-mission-1-step".to_string()],
            Some("coder"),
        );
        darkmux_crew::lifecycle::save_task("disagree-mission-1", &task).unwrap();
        let step = minimal_step(
            "disagree-mission-1-step",
            "disagree-mission-1-task",
            Some("crew-dispatch-disagree-xyz"),
        );
        darkmux_crew::lifecycle::save_step("disagree-mission-1", "disagree-mission-1-phase", &step).unwrap();

        let day = today();
        write_day_file(
            flows.path(),
            &day,
            &[
                serde_json::json!({
                    "ts": format!("{day}T09:00:00Z"),
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-disagree-xyz", "mission_id": "disagree-mission-1",
                    "handle": "coder",
                    "machine_id": "peer-runner-that-actually-ran-it",
                }),
                serde_json::json!({
                    "ts": format!("{day}T09:10:00Z"),
                    "action": "dispatch.complete",
                    "session_id": "crew-dispatch-disagree-xyz", "mission_id": "disagree-mission-1",
                    "handle": "coder",
                    "model": "qwen3.6-35b-a3b",
                    "machine_id": "peer-runner-that-actually-ran-it",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 1, "exactly one Run: {runs:?}");
        assert_eq!(runs[0].id, "disagree-mission-1");
        assert_eq!(
            runs[0].machine.as_deref(),
            Some("orchestrator-mint-host"),
            "durable Mission.machine must win over a live, in-window, DISAGREEING flow session \
             — pinning the precedence chosen at mission_to_run's `let machine = ...` line: {runs:?}"
        );
    }

    /// Why: #1982.
    fn write_lab_run_with_dispatch_session(lab_dir: &StdPath, dir: &str, session_id: &str) {
        let run_dir = lab_dir.join(dir);
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("lifecycle.json"),
            serde_json::to_string(&serde_json::json!({
                "schema_version": "1.0",
                "run_id": dir,
                "kind": "lab",
                "workload": "crawl-error-discard",
                "profile": "default",
                "started_at_ms": 1_700_000_000_000u64,
                "status": "complete",
                "ended_at_ms": 1_700_000_010_000u64,
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            run_dir.join("manifest.json"),
            serde_json::to_string(&serde_json::json!({
                "schema_version": 3,
                "run_id": dir,
                "workload": "crawl-error-discard",
                "provider": "coding-task",
                "profile": "default",
                "duration_ms": 10_000,
                "ok": true,
                "session_id": session_id,
                "sandbox": "/tmp/sandbox",
            }))
            .unwrap(),
        )
        .unwrap();
    }

    /// Why: #2511.
    #[test]
    #[serial_test::serial]
    fn build_runs_live_lab_run_with_lifecycle_session_id_is_not_also_listed_as_a_ghost() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();

        let run_dir = lab.path().join("crawl-error-discard-live-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join(darkmux_lab::lab::lifecycle::LIFECYCLE_FILE),
            serde_json::to_string(&serde_json::json!({
                "schema_version": "1.0",
                "run_id": "crawl-error-discard-live-1",
                "kind": "lab",
                "workload": "crawl-error-discard",
                "profile": "default",
                "started_at_ms": 1_700_000_000_000u64,
                "status": "running",
                "session_id": "darkmux-coding-crawl-error-discard-live-1787676109556",
            }))
            .unwrap(),
        )
        .unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "darkmux-coding-crawl-error-discard-live-1787676109556",
                    "handle": "crawler",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T09:05:00Z",
                    "action": "tool.completed",
                    "session_id": "darkmux-coding-crawl-error-discard-live-1787676109556",
                    "handle": "crawler",
                }),
            ],
        );

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        assert_eq!(
            runs.len(),
            1,
            "exactly one Run for the run's LIVE window — the lab row, no untracked dispatch \
             ghost of its own still-in-flight inner dispatch: {runs:?}"
        );
        assert_eq!(runs[0].id, "crawl-error-discard-live-1");
        assert_eq!(runs[0].kind, RunKind::Lab);
        // `Abandoned` by reason: the fixture's session is long past the budget. Why: #2812.
        assert_eq!(
            runs[0].status,
            RunStatus::Abandoned,
            "this fixture's session stopped emitting in July — observed-dead, not live: {runs:?}"
        );
        assert!(runs[0].tracked);
        assert_eq!(
            runs[0].dispatch_id.as_deref(),
            Some("darkmux-coding-crawl-error-discard-live-1787676109556"),
            "the live session must also ride out on `Run.session_id` itself — the client-side \
             half (`runDestination`, `ui/src/lenses/runs/format.ts`) depends on it to drill a \
             still-running lab row into its live session rather than a funnels-only detail view \
             with nothing to show yet: {runs:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn build_runs_lab_run_dispatch_session_is_not_also_listed_as_a_ghost() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();

        write_lab_run_with_dispatch_session(
            lab.path(),
            "crawl-error-discard-deep-1",
            "darkmux-coding-crawl-error-discard-1787676109556",
        );

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "darkmux-coding-crawl-error-discard-1787676109556",
                    "handle": "crawler",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T09:10:00Z",
                    "action": "dispatch.complete",
                    "session_id": "darkmux-coding-crawl-error-discard-1787676109556",
                    "handle": "crawler",
                    "model": "qwen3.6-35b-a3b",
                }),
            ],
        );

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        assert_eq!(
            runs.len(),
            1,
            "exactly one Run — the lab run, no untracked dispatch ghost of its own inner dispatch: {runs:?}"
        );
        assert_eq!(runs[0].id, "crawl-error-discard-deep-1");
        assert_eq!(runs[0].kind, RunKind::Lab);
        assert!(runs[0].tracked);
    }

    /// Why: #1982.
    #[test]
    #[serial_test::serial]
    fn build_runs_lab_claim_does_not_swallow_an_unrelated_dispatch_session() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();

        write_lab_run_with_dispatch_session(
            lab.path(),
            "crawl-error-discard-deep-1",
            "darkmux-coding-crawl-error-discard-1787676109556",
        );

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "darkmux-coding-crawl-error-discard-1787676109556",
                    "handle": "crawler",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T09:10:00Z",
                    "action": "dispatch.complete",
                    "session_id": "darkmux-coding-crawl-error-discard-1787676109556",
                    "handle": "crawler",
                    "model": "qwen3.6-35b-a3b",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T09:05:00Z",
                    "action": "dispatch.start",
                    "session_id": "an-entirely-unrelated-standalone-session",
                    "handle": "coder",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T09:06:00Z",
                    "action": "dispatch.complete",
                    "session_id": "an-entirely-unrelated-standalone-session",
                    "handle": "coder",
                    "model": "qwen3.6-35b-a3b",
                }),
            ],
        );

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        assert_eq!(
            runs.len(),
            2,
            "the lab run's own claimed session must not swallow a distinct, unrelated dispatch: {runs:?}"
        );
        let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"crawl-error-discard-deep-1"));
        assert!(ids.contains(&"an-entirely-unrelated-standalone-session"));
        let ghost = runs
            .iter()
            .find(|r| r.id == "an-entirely-unrelated-standalone-session")
            .unwrap();
        assert_eq!(ghost.kind, RunKind::Dispatch);
        assert!(!ghost.tracked);
    }

    /// No claim is ever invented from the run id or another guessable string. Why: #1982.
    #[test]
    #[serial_test::serial]
    fn build_runs_lab_run_with_no_recorded_session_claims_nothing_and_the_ghost_persists() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();

        // Same fixture as the two tests above, minus `manifest.json` — the
        // shape of a run that has started and not yet finished.
        let run_dir = lab.path().join("crawl-error-discard-deep-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("lifecycle.json"),
            serde_json::to_string(&serde_json::json!({
                "schema_version": "1.0",
                "run_id": "crawl-error-discard-deep-1",
                "kind": "lab",
                "workload": "crawl-error-discard",
                "profile": "default",
                "started_at_ms": 1_700_000_000_000u64,
                "status": "running",
            }))
            .unwrap(),
        )
        .unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-07-24T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "darkmux-coding-crawl-error-discard-1787676109556",
                    "handle": "crawler",
                }),
                serde_json::json!({
                    "ts": "2026-07-24T09:10:00Z",
                    "action": "dispatch.complete",
                    "session_id": "darkmux-coding-crawl-error-discard-1787676109556",
                    "handle": "crawler",
                    "model": "qwen3.6-35b-a3b",
                }),
            ],
        );

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        let ids: Vec<&str> = runs.iter().map(|r| r.id.as_str()).collect();
        assert!(
            ids.contains(&"crawl-error-discard-deep-1"),
            "the lab row itself is unaffected by having no session to claim: {runs:?}"
        );
        assert!(
            ids.contains(&"darkmux-coding-crawl-error-discard-1787676109556"),
            "with nothing claimed, the dispatch ghost MUST persist — a silent claim \
             synthesized from the run id would be worse than the duplicate: {runs:?}"
        );
        assert_eq!(runs.len(), 2, "{runs:?}");
    }

    /// Launch path 2/4: a generic config mission whose step carries no explicit `session_id`.
    #[test]
    #[serial_test::serial]
    fn build_runs_generic_config_mission_dispatch_step_is_not_also_listed_as_a_ghost() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mission = minimal_mission(
            "generic-config-1",
            vec!["p-generic".to_string()],
            Some(MissionSpec { config_id: "some-custom-config".to_string(), inputs_fingerprint: "fpg".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-generic", "generic-config-1", vec!["t-generic".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t-generic", "p-generic", vec!["s-generic".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("generic-config-1", &task).unwrap();
        // NO explicit session_id — the real `interpret::push_step` gap.
        let step = minimal_step("s-generic", "t-generic", None);
        darkmux_crew::lifecycle::save_step("generic-config-1", "p-generic", &step).unwrap();

        let default_session = darkmux_types::session_id::SessionId::step(
            darkmux_types::session_id::RunId::mission("generic-config-1").unwrap(),
            "s-generic",
        )
        .wire();
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-01-01T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": default_session,
                    "handle": "coder",
                    "mission_id": "generic-config-1",
                }),
                serde_json::json!({
                    "ts": "2026-01-01T09:05:00Z",
                    "action": "dispatch.complete",
                    "session_id": default_session,
                    "handle": "coder",
                    "mission_id": "generic-config-1",
                    "model": "qwen3.6-35b-a3b",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 1, "exactly one Run for the generic-config mission, no per-step ghost: {runs:?}");
        assert_eq!(runs[0].id, "generic-config-1");
        assert_eq!(runs[0].kind, RunKind::Mission);
        assert!(runs[0].tracked);
        assert_eq!(runs[0].model.as_deref(), Some("qwen3.6-35b-a3b"));
    }

    /// Why: #1918.
    #[test]
    #[serial_test::serial]
    fn build_runs_two_missions_from_the_same_config_never_cross_attribute_role_or_model() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let step_in = |m: &str| {
            darkmux_types::session_id::SessionId::step(darkmux_types::session_id::RunId::mission(m).unwrap(), "s-shared")
                .wire()
        };
        let (session_x, session_y) = (step_in("mission-x"), step_in("mission-y"));
        assert_ne!(session_x, session_y, "the two missions' scoped session ids must differ");

        // `write_day_file` truncates on every call, so both missions' records are written once.
        let mut all_records: Vec<serde_json::Value> = Vec::new();
        for (mission_id, phase_id, task_id, role, model, session_id) in [
            ("mission-x", "px", "tx", "coder", "model-x", &session_x),
            ("mission-y", "py", "ty", "reviewer", "model-y", &session_y),
        ] {
            let mission = minimal_mission(
                mission_id,
                vec![phase_id.to_string()],
                Some(MissionSpec {
                    config_id: "shared-config".to_string(),
                    inputs_fingerprint: format!("fp-{mission_id}"),
                    origin: None,
                }),
            );
            darkmux_crew::lifecycle::save_mission(&mission).unwrap();
            let phase = minimal_phase(phase_id, mission_id, vec![task_id.to_string()]);
            darkmux_crew::lifecycle::save_phase(&phase).unwrap();
            let task = minimal_task(task_id, phase_id, vec!["s-shared".to_string()], Some(role));
            darkmux_crew::lifecycle::save_task(mission_id, &task).unwrap();
            let step = minimal_step("s-shared", task_id, None);
            darkmux_crew::lifecycle::save_step(mission_id, phase_id, &step).unwrap();

            all_records.push(serde_json::json!({
                "ts": "2026-07-24T09:00:00Z",
                "action": "dispatch.start",
                "session_id": session_id,
                "handle": role,
                "mission_id": mission_id,
            }));
            all_records.push(serde_json::json!({
                "ts": "2026-07-24T09:10:00Z",
                "action": "dispatch.complete",
                "session_id": session_id,
                "handle": role,
                "mission_id": mission_id,
                "model": model,
            }));
        }
        write_day_file(flows.path(), &today(), &all_records);

        let runs = build_runs(flows.path(), None, &[]);
        let run_x = runs.iter().find(|r| r.id == "mission-x").expect("mission-x must produce a Run");
        let run_y = runs.iter().find(|r| r.id == "mission-y").expect("mission-y must produce a Run");

        assert_eq!(run_x.model.as_deref(), Some("model-x"), "mission-x must never read mission-y's model");
        assert_eq!(run_y.model.as_deref(), Some("model-y"), "mission-y must never read mission-x's model");
        assert_ne!(
            run_x.model, run_y.model,
            "two missions running the SAME shared task/step id must attribute DISTINCT models — \
             the #1918 cross-mission contamination this fix closes"
        );
    }

    /// Why: #1918.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_mixed_day_never_attributes_the_legacy_shared_bucket_to_a_new_mission() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let raw = "step-s-shared";
        let scoped_new = darkmux_types::session_id::SessionId::step(
            darkmux_types::session_id::RunId::mission("mission-new").unwrap(),
            "s-shared",
        )
        .wire();

        let mission = minimal_mission(
            "mission-new",
            vec!["pn".to_string()],
            Some(MissionSpec {
                config_id: "shared-config".to_string(),
                inputs_fingerprint: "fp-new".to_string(),
                origin: None,
            }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        darkmux_crew::lifecycle::save_phase(&minimal_phase("pn", "mission-new", vec!["tn".to_string()])).unwrap();
        darkmux_crew::lifecycle::save_task(
            "mission-new",
            &minimal_task("tn", "pn", vec!["s-shared".to_string()], Some("coder")),
        )
        .unwrap();
        darkmux_crew::lifecycle::save_step("mission-new", "pn", &minimal_step("s-shared", "tn", None)).unwrap();

        let mut recs: Vec<serde_json::Value> = Vec::new();
        for (mid, model) in [("mission-old-a", "legacy-model-a"), ("mission-old-b", "legacy-model-b")] {
            recs.push(serde_json::json!({
                "ts": "2026-07-20T09:00:00Z", "action": "dispatch.start",
                "session_id": raw, "handle": "legacy-role", "mission_id": mid,
            }));
            recs.push(serde_json::json!({
                "ts": "2026-07-20T09:10:00Z", "action": "dispatch.complete",
                "session_id": raw, "handle": "legacy-role", "mission_id": mid, "model": model,
            }));
        }
        // Later, so only the ambiguity filter can save them.
        recs.push(serde_json::json!({
            "ts": "2026-07-24T09:00:00Z", "action": "dispatch.start",
            "session_id": scoped_new, "handle": "coder", "mission_id": "mission-new",
        }));
        recs.push(serde_json::json!({
            "ts": "2026-07-24T09:10:00Z", "action": "dispatch.complete",
            "session_id": scoped_new, "handle": "coder", "mission_id": "mission-new",
            "model": "correct-model",
        }));
        write_day_file(flows.path(), &today(), &recs);

        let runs = build_runs(flows.path(), None, &[]);
        let run = runs.iter().find(|r| r.id == "mission-new").expect("mission-new must produce a Run");
        assert_eq!(
            run.model.as_deref(),
            Some("correct-model"),
            "a new mission must never read a legacy shared bucket's model"
        );
        assert_eq!(
            run.role.as_deref(),
            Some("coder"),
            "a new mission must never read a legacy shared bucket's role"
        );
    }

    /// A 3-item map step is one run row and three executions; the run's tokens are their sum.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_three_item_map_is_one_row_and_three_executions() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let session = darkmux_types::session_id::SessionId::task(darkmux_types::session_id::RunId::mission("m3").unwrap(), "probe").wire();
        let now = darkmux_flow::ts_utc_now();
        let mut records = vec![serde_json::json!({
            "ts": now, "action": "run.start", "handle": "review", "mission_id": "m3",
            "session_id": darkmux_types::session_id::SessionId::run(darkmux_types::session_id::RunId::mission("m3").unwrap()).wire(),
        })];
        for i in 1..=3u64 {
            let (exec, endpoint) = (format!("exec-{i}"), format!("azure:seat-{i}.example.com/gpt-4o"));
            let common = |action: &str| serde_json::json!({
                "ts": now, "action": action, "handle": "probe-1", "mission_id": "m3",
                "session_id": session, "execution_id": exec,
            });
            let mut start = common("dispatch.start");
            start["payload"] = serde_json::json!({ "endpoint": endpoint, "item_index": i - 1 });
            let mut usage = common("telemetry.tokens");
            usage["category"] = serde_json::json!("telemetry");
            usage["source"] = serde_json::json!("tokens");
            usage["payload"] = serde_json::json!({
                "call_kind": "map_item", "purpose": "work", "endpoint": endpoint,
                "requested_model": "gpt-4o", "token_source": "provider", "total_tokens": 10 * i,
            });
            let mut done = common("dispatch.complete");
            done["payload"] = serde_json::json!({ "endpoint": endpoint, "result_class": "ok" });
            records.extend([start, usage, done]);
        }
        write_day_file(flows.path(), &today(), &records);

        let out = build_runs_with_usage(flows.path(), None, &[], None);
        assert_eq!(out.runs.len(), 1, "one row for the whole map, not one per execution: {:?}", out.runs);
        assert_eq!(out.runs[0].id, "m3");
        assert_eq!(out.runs[0].tokens, Some(60), "the run is the sum of its three executions");
        let mut seats: Vec<(String, u64)> = out
            .usage
            .groups
            .iter()
            .map(|g| (g.endpoint.clone().expect("each execution's endpoint"), g.total()))
            .collect();
        seats.sort();
        assert_eq!(
            seats,
            [
                ("azure:seat-1.example.com/gpt-4o".to_string(), 10),
                ("azure:seat-2.example.com/gpt-4o".to_string(), 20),
                ("azure:seat-3.example.com/gpt-4o".to_string(), 30),
            ],
            "three executions, each with its own endpoint and tokens"
        );
    }

    /// Why: #1877.
    #[test]
    #[serial_test::serial]
    fn build_runs_1877_bookend_does_not_blank_a_previously_shown_role_or_model() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mut mission = minimal_mission(
            "bookend-mission-1",
            vec!["p-bookend".to_string()],
            Some(MissionSpec {
                config_id: "coder-phase".to_string(),
                inputs_fingerprint: "fpb".to_string(),
                origin: None,
            }),
        );
        // Unset, so the session-derived start is exercised; `status` reads Planned and is not asserted.
        mission.started_ts = None;
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-bookend", "bookend-mission-1", vec!["t-bookend".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t-bookend", "p-bookend", vec!["s-bookend".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("bookend-mission-1", &task).unwrap();
        let step = minimal_step("s-bookend", "t-bookend", Some("crew-dispatch-coder-bookend"));
        darkmux_crew::lifecycle::save_step("bookend-mission-1", "p-bookend", &step).unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-01-01T08:00:00Z",
                    "action": "run.start",
                    "session_id": "bookend-mission-1",
                    "handle": "coder-phase",
                    "mission_id": "bookend-mission-1",
                    "source": "mission",
                    "machine_id": "studio",
                }),
                // A different `machine_id`, to pin that `machine` reads only the representative session.
                serde_json::json!({
                    "ts": "2026-01-01T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-coder-bookend", "mission_id": "bookend-mission-1",
                    "handle": "coder",
                    "machine_id": "different-peer",
                }),
                serde_json::json!({
                    "ts": "2026-01-01T09:10:00Z",
                    "action": "dispatch.complete",
                    "session_id": "crew-dispatch-coder-bookend", "mission_id": "bookend-mission-1",
                    "handle": "coder",
                    "model": "qwen3.6-35b-a3b",
                    "machine_id": "different-peer",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 1, "exactly one Run — the bookend session joins, it doesn't ghost: {runs:?}");
        assert_eq!(runs[0].id, "bookend-mission-1");
        assert_eq!(runs[0].kind, RunKind::Mission);
        assert!(runs[0].tracked);

        assert_eq!(runs[0].role.as_deref(), Some("coder"), "role must recover the coder step's real role, not the bookend's config-id handle: {runs:?}");
        assert_eq!(runs[0].model.as_deref(), Some("qwen3.6-35b-a3b"), "model must recover from the coder step's session, not stay blanked by the bookend: {runs:?}");

        assert_eq!(runs[0].machine.as_deref(), Some("studio"), "machine must read the representative (earliest/bookend) session's value, not borrow the coder session's: {runs:?}");

        // Why: #1915.
        assert_eq!(runs[0].dispatch_id.as_deref(), Some("bookend-mission-1"), "session_id must be the representative (earliest) session's own id: {runs:?}");

        assert_eq!(
            runs[0].started_ts,
            parse_flow_ts("2026-01-01T08:00:00Z"),
            "start_ts must still come from the earliest session — only role/model attribution changed: {runs:?}"
        );
    }

    /// The run's own session represents the row even when an execution started earlier. Why: #1877.
    #[test]
    #[serial_test::serial]
    fn build_runs_the_representative_is_the_run_session_not_the_earliest() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let mut mission = minimal_mission(
            "rep-mission",
            vec!["p-rep".to_string()],
            Some(MissionSpec { config_id: "review".to_string(), inputs_fingerprint: "fpr".to_string(), origin: None }),
        );
        mission.started_ts = None;
        mission.machine = None;
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-01-01T07:00:00Z", "action": "dispatch.start", "session_id": "rep-mission.task.probe",
                    "mission_id": "rep-mission", "handle": "reviewer", "machine_id": "skewed-peer",
                }),
                serde_json::json!({
                    "ts": "2026-01-01T08:00:00Z", "action": "run.start", "session_id": "rep-mission.run",
                    "mission_id": "rep-mission", "handle": "review", "machine_id": "studio",
                }),
            ],
        );
        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "rep-mission").expect("the mission's row");
        assert_eq!(row.dispatch_id.as_deref(), Some("rep-mission.run"), "{row:?}");
        assert_eq!(row.machine.as_deref(), Some("studio"), "{row:?}");
        assert_eq!(row.started_ts, parse_flow_ts("2026-01-01T08:00:00Z"), "{row:?}");
        assert_eq!(row.role.as_deref(), Some("reviewer"), "the role is an execution's, never the run's config id: {row:?}");
        assert_eq!(runs.len(), 1, "one run row, the execution session is the mission's, not a ghost: {runs:?}");
    }

    /// Why: #1918.
    #[test]
    #[serial_test::serial]
    fn build_runs_1918_a_tracked_missions_ambiguous_representative_session_gets_no_drill_target() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mut mission = minimal_mission(
            "collision-mission-1",
            vec!["p-collision".to_string()],
            Some(MissionSpec {
                config_id: "coder-phase".to_string(),
                inputs_fingerprint: "fpc".to_string(),
                origin: None,
            }),
        );
        mission.started_ts = None;
        let created_ts = mission.created_ts;
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-collision", "collision-mission-1", vec!["t-collision".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t-collision", "p-collision", vec!["s-collision".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("collision-mission-1", &task).unwrap();
        let step = minimal_step("s-collision", "t-collision", Some("collision-mission-1"));
        darkmux_crew::lifecycle::save_step("collision-mission-1", "p-collision", &step).unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-01-01T08:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "collision-mission-1",
                    "handle": "coder-phase",
                    "mission_id": "collision-mission-1",
                    "source": "mission",
                    "machine_id": "studio",
                }),
                // Why: #1918.
                serde_json::json!({
                    "ts": "2026-01-01T08:30:00Z",
                    "action": "step.start",
                    "session_id": "collision-mission-1",
                    "mission_id": "some-other-mission",
                    "source": "scheduler",
                }),
                // The tainted terminal and endpoint, so a filtered field differs from a missing one.
                // Why: #2487, #2558.
                serde_json::json!({
                    "ts": "2026-01-01T09:00:00Z",
                    "action": "dispatch.complete",
                    "session_id": "collision-mission-1",
                    "handle": "coder-phase",
                    "mission_id": "collision-mission-1",
                    "machine_id": "studio",
                    "payload": { "endpoint": "tainted-endpoint" },
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "collision-mission-1").expect("row for collision-mission-1");
        assert!(row.tracked, "this test's own premise: a LOCAL durable mission, tracked: true");
        assert_eq!(
            row.dispatch_id, None,
            "a tracked mission's representative session must ALSO go None when it is ambiguous — the guard is uniform across every population site, not a fleet-only special case: {row:?}"
        );
        // `None`: a blank field beats a wrong one. Why: #2487.
        assert_eq!(
            row.machine, None,
            "an ambiguous representative session must not win `machine` either — same contamination role/model already refuse: {row:?}"
        );
        assert_eq!(
            row.started_ts, None,
            "an ambiguous representative session must not win `started_ts` either — this mission's own `started_ts` was explicitly unset, so the ONLY source was the tainted session: {row:?}"
        );
        // Why: #2487.
        assert_eq!(
            row.completed_ts, None,
            "an ambiguous session must not win `completed_ts` — it is the row's FIRST sort key via `updated_ts`, which is precisely the ordering this fix is about: {row:?}"
        );
        assert_eq!(
            row.updated_ts,
            Some(created_ts),
            "with every session-derived time refused, the row falls back to the mission's own mint time (#1584's last arm) rather than inheriting a tainted position: {row:?}"
        );
        // Why: #2558.
        assert_eq!(
            row.route, None,
            "an ambiguous session must not win `route` either — otherwise it is the only surviving field on a row whose every sibling went blank: {row:?}"
        );
    }

    /// Why: #2487.
    #[test]
    #[serial_test::serial]
    fn build_runs_2487_ambiguous_bookend_never_wins_machine_or_start_ts() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mut mission = minimal_mission(
            "ambig-bookend-mission",
            vec!["p-ambig".to_string()],
            Some(MissionSpec {
                config_id: "coder-phase".to_string(),
                inputs_fingerprint: "fpa".to_string(),
                origin: None,
            }),
        );
        // Unset, so the session-derived start is exercised.
        mission.started_ts = None;
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-ambig", "ambig-bookend-mission", vec!["t-ambig".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t-ambig", "p-ambig", vec!["s-ambig".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("ambig-bookend-mission", &task).unwrap();
        let step = minimal_step("s-ambig", "t-ambig", Some("crew-dispatch-coder-ambig"));
        darkmux_crew::lifecycle::save_step("ambig-bookend-mission", "p-ambig", &step).unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-01-01T08:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "ambig-bookend-mission",
                    "handle": "coder-phase",
                    "mission_id": "ambig-bookend-mission",
                    "machine_id": "stale-bookend-machine",
                    // Earlier than the coder's, so unfiltered it wins `route`. Why: #2558.
                    "payload": { "endpoint": "stale-bookend-endpoint" },
                }),
                serde_json::json!({
                    "ts": "2026-01-01T08:05:00Z",
                    "action": "step.start",
                    "session_id": "ambig-bookend-mission",
                    "mission_id": "some-other-mission",
                    "source": "scheduler",
                }),
                // Unambiguous, later and on another machine, so a recovery is visible.
                serde_json::json!({
                    "ts": "2026-01-01T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-coder-ambig",
                    "handle": "coder",
                    "mission_id": "ambig-bookend-mission",
                    "machine_id": "real-coder-machine",
                }),
                serde_json::json!({
                    "ts": "2026-01-01T09:10:00Z",
                    "action": "dispatch.complete",
                    "session_id": "crew-dispatch-coder-ambig",
                    "handle": "coder",
                    "mission_id": "ambig-bookend-mission",
                    "model": "qwen3.6-35b-a3b",
                    "machine_id": "real-coder-machine",
                    "payload": { "endpoint": "real-coder-endpoint" },
                }),
                // Later than the coder's, so unfiltered it wins `completed_ts`. Why: #2487.
                serde_json::json!({
                    "ts": "2026-01-01T09:30:00Z",
                    "action": "dispatch.complete",
                    "session_id": "ambig-bookend-mission",
                    "handle": "coder-phase",
                    "mission_id": "ambig-bookend-mission",
                    "source": "mission",
                    "machine_id": "stale-bookend-machine",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "ambig-bookend-mission").expect("row for ambig-bookend-mission");
        assert!(row.tracked);

        assert_eq!(row.role.as_deref(), Some("coder"));
        assert_eq!(row.model.as_deref(), Some("qwen3.6-35b-a3b"));

        assert_eq!(
            row.machine.as_deref(),
            Some("real-coder-machine"),
            "machine must recover from the unambiguous coder session, not the ambiguous bookend: {row:?}"
        );
        assert_eq!(
            row.started_ts,
            parse_flow_ts("2026-01-01T09:00:00Z"),
            "started_ts must recover from the unambiguous coder session's start, not the ambiguous bookend's earlier one: {row:?}"
        );

        // Why: #2487.
        assert_eq!(
            row.completed_ts,
            parse_flow_ts("2026-01-01T09:10:00Z"),
            "completed_ts must come from the unambiguous coder session's terminal, not the later ambiguous one: {row:?}"
        );
        assert_eq!(
            row.updated_ts,
            parse_flow_ts("2026-01-01T09:10:00Z"),
            "and therefore so must the row's first sort key: {row:?}"
        );

        // Why: #2558.
        assert_eq!(
            row.route.as_deref(),
            Some("real-coder-endpoint"),
            "route must recover from the unambiguous coder session, not the ambiguous bookend's earlier endpoint: {row:?}"
        );

        // (#1915) The drill target follows the same recovered session.
        assert_eq!(
            row.dispatch_id.as_deref(),
            Some("crew-dispatch-coder-ambig"),
            "session_id must also recover from the unambiguous coder session: {row:?}"
        );
    }

    /// Why: #1877.
    #[test]
    #[serial_test::serial]
    fn build_runs_1877_startless_session_never_wins_role_or_model() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mut mission = minimal_mission(
            "bookend-mission-2",
            vec!["p-bookend2".to_string()],
            Some(MissionSpec {
                config_id: "coder-phase".to_string(),
                inputs_fingerprint: "fpb2".to_string(),
                origin: None,
            }),
        );
        mission.started_ts = None;
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-bookend2", "bookend-mission-2", vec!["t-bookend2".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t-bookend2", "p-bookend2", vec!["s-bookend2".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("bookend-mission-2", &task).unwrap();
        let step = minimal_step("s-bookend2", "t-bookend2", Some("crew-dispatch-coder-bookend2"));
        darkmux_crew::lifecycle::save_step("bookend-mission-2", "p-bookend2", &step).unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                // The whole-run bookend, the row's `representative`.
                serde_json::json!({
                    "ts": "2026-01-01T08:00:00Z",
                    "action": "run.start",
                    "session_id": "bookend-mission-2",
                    "handle": "coder-phase",
                    "mission_id": "bookend-mission-2",
                    "source": "mission",
                    "machine_id": "studio",
                }),
                // The coder step's OWN dispatch — a real role and model.
                serde_json::json!({
                    "ts": "2026-01-01T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-coder-bookend2", "mission_id": "bookend-mission-2",
                    "handle": "coder",
                    "machine_id": "different-peer",
                }),
                serde_json::json!({
                    "ts": "2026-01-01T09:10:00Z",
                    "action": "dispatch.complete",
                    "session_id": "crew-dispatch-coder-bookend2", "mission_id": "bookend-mission-2",
                    "handle": "coder",
                    "model": "qwen3.6-35b-a3b",
                    "machine_id": "different-peer",
                }),
                // Terminal-only and latest, so a `None`-first sort still puts it first. Why: #1877.
                serde_json::json!({
                    "ts": "2026-01-01T09:20:00Z",
                    "action": "dispatch.complete",
                    "session_id": "startless-session",
                    "handle": "STALE-ROLE",
                    "model": "STALE-MODEL",
                    "mission_id": "bookend-mission-2",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 1, "exactly one Run: {runs:?}");
        assert_eq!(runs[0].id, "bookend-mission-2");
        assert_eq!(
            runs[0].role.as_deref(),
            Some("coder"),
            "a start-less terminal-only session must never win role: {runs:?}"
        );
        assert_eq!(
            runs[0].model.as_deref(),
            Some("qwen3.6-35b-a3b"),
            "a start-less terminal-only session must never win model: {runs:?}"
        );
        assert_eq!(runs[0].machine.as_deref(), Some("studio"), "{runs:?}");
    }

    /// The bookend's config id is the only role there is. Why: #1877.
    #[test]
    #[serial_test::serial]
    fn build_runs_bookend_only_mission_falls_back_to_the_bookends_own_config_id_role() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mission = minimal_mission(
            "bookend-only-1",
            vec![],
            Some(MissionSpec {
                config_id: "cmd-gate-approve".to_string(),
                inputs_fingerprint: "fpo".to_string(),
                origin: None,
            }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-01-01T08:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "bookend-only-1",
                    "handle": "cmd-gate-approve",
                    "mission_id": "bookend-only-1",
                    "source": "mission",
                }),
                serde_json::json!({
                    "ts": "2026-01-01T08:00:05Z",
                    "action": "dispatch.complete",
                    "session_id": "bookend-only-1",
                    "handle": "cmd-gate-approve",
                    "mission_id": "bookend-only-1",
                    "source": "mission",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 1, "exactly one Run for the bookend-only mission: {runs:?}");
        assert_eq!(runs[0].role.as_deref(), Some("cmd-gate-approve"), "with no other session, the bookend's own handle IS the best available role: {runs:?}");
        assert_eq!(runs[0].model.as_deref(), None, "a procedural-only mission genuinely has no model to show: {runs:?}");
    }

    /// Launch path 1/4: a review-shaped mission whose bookend session is keyed on the case string.
    #[test]
    #[serial_test::serial]
    fn build_runs_review_shaped_mission_case_bookend_session_is_not_also_listed_as_a_ghost() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mission = minimal_mission(
            "review-1700000000-abcdef",
            vec!["p-investigate".to_string()],
            Some(MissionSpec { config_id: "review".to_string(), inputs_fingerprint: "fpr".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-investigate", "review-1700000000-abcdef", vec![]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-01-01T08:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "owner/repo@deadbeef",
                    "handle": "review-probe-mid,review-judge",
                    "mission_id": "review-1700000000-abcdef",
                }),
                serde_json::json!({
                    "ts": "2026-01-01T08:20:00Z",
                    "action": "dispatch.complete",
                    "session_id": "owner/repo@deadbeef",
                    "handle": "review-probe-mid,review-judge",
                    "model": "gpt-4o",
                    "mission_id": "review-1700000000-abcdef",
                    "payload": { "endpoint": "azure:myorg.cognitiveservices.azure.com/gpt-4o" },
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(
            runs.len(),
            1,
            "exactly one Run for the review mission, no ghost from the case-bookend session: {runs:?}"
        );
        assert_eq!(runs[0].id, "review-1700000000-abcdef");
        assert_eq!(runs[0].kind, RunKind::Mission);
        assert!(runs[0].tracked);
        assert_eq!(runs[0].route.as_deref(), Some("azure:myorg.cognitiveservices.azure.com/gpt-4o"));
        assert_eq!(runs[0].model.as_deref(), Some("gpt-4o"));
    }

    /// Launch path 5: a crashed mission's `session.end` tells the story. Why: #1523.
    #[test]
    #[serial_test::serial]
    fn build_runs_crashed_active_mission_reports_abandoned_not_eternal_running() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mission = minimal_mission(
            "dispatch-crashed-1",
            vec!["p-crash".to_string()],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "fpc".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-crash", "dispatch-crashed-1", vec!["t-crash".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t-crash", "p-crash", vec!["s-crash".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("dispatch-crashed-1", &task).unwrap();
        let step = minimal_step("s-crash", "t-crash", Some("crew-dispatch-coder-crashed"));
        darkmux_crew::lifecycle::save_step("dispatch-crashed-1", "p-crash", &step).unwrap();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({
                    "ts": "2026-01-01T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-coder-crashed", "mission_id": "dispatch-crashed-1",
                    "handle": "coder",
                }),
                serde_json::json!({
                    "ts": "2026-01-01T09:05:00Z",
                    "action": "session.end",
                    "session_id": "crew-dispatch-coder-crashed", "mission_id": "dispatch-crashed-1",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0].status, RunStatus::Abandoned, "a crashed session must not read as eternal Running");
        // Why: #1907.
        assert_eq!(
            runs[0].abandoned_reason,
            Some(AbandonReason::NoTerminal),
            "a process crash is not a `mission abort` — must not read as a deliberate abort"
        );
    }

    /// `abandoned_reason` is decided at the call site, so only a full build catches it. Why: #1907.
    #[test]
    #[serial_test::serial]
    fn build_runs_local_aborted_mission_carries_aborted_reason() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mut mission = minimal_mission("m1907-aborted", vec![], None);
        mission.status = MissionStatus::Aborted;
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();

        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "m1907-aborted").unwrap();
        assert_eq!(row.status, RunStatus::Abandoned);
        assert_eq!(
            row.abandoned_reason,
            Some(AbandonReason::Aborted),
            "a deliberately torn-down LOCAL mission must carry Aborted, not the generic no-terminal reason"
        );
    }

    /// Why: #2123.
    #[test]
    #[serial_test::serial]
    fn build_runs_2123_active_review_mission_survives_reused_step_session_ids() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let older = minimal_mission(
            "review-1000000000-older",
            vec![],
            Some(MissionSpec { config_id: "review".to_string(), inputs_fingerprint: "fpo".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&older).unwrap();

        let active = minimal_mission(
            "review-2000000000-active",
            vec![],
            Some(MissionSpec { config_id: "review".to_string(), inputs_fingerprint: "fpn".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&active).unwrap();

        let now = darkmux_flow::ts_utc_now();

        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({"ts":"2026-01-01T08:00:00Z","action":"mission.start","session_id":"mission-review-1000000000-older","mission_id":"review-1000000000-older","source":"mission_lifecycle"}),
                serde_json::json!({"ts":"2026-01-01T08:00:01Z","action":"dispatch.start","session_id":"task-review-probe-mid-task","mission_id":"review-1000000000-older","role":"review-probe-mid"}),
                serde_json::json!({"ts":"2026-01-01T08:20:00Z","action":"dispatch.complete","session_id":"task-review-probe-mid-task","mission_id":"review-1000000000-older","model":"m-old"}),
                // The older mission's own bookend, never reused across missions. Why: #2487.
                serde_json::json!({"ts":"2026-01-01T08:00:00Z","action":"dispatch.start","session_id":"owner/repo@cafebabe","mission_id":"review-1000000000-older","role":"deep+diff-review+probe-mid","handle":"deep+diff-review+probe-mid"}),
                serde_json::json!({"ts":"2026-01-01T08:20:00Z","action":"dispatch.complete","session_id":"owner/repo@cafebabe","mission_id":"review-1000000000-older"}),
                serde_json::json!({"ts":"2026-01-01T08:20:01Z","action":"mission.close","session_id":"mission-review-1000000000-older","mission_id":"review-1000000000-older"}),
                // The active mission's probe step reuses the older mission's session id.
                serde_json::json!({"ts":"2026-01-01T09:39:00Z","action":"mission.start","session_id":"mission-review-2000000000-active","mission_id":"review-2000000000-active","source":"mission_lifecycle"}),
                serde_json::json!({"ts":"2026-01-01T09:39:01Z","action":"dispatch.start","session_id":"owner/repo@deadbeef","mission_id":"review-2000000000-active","role":"deep+diff-review+probe-mid","handle":"deep+diff-review+probe-mid"}),
                serde_json::json!({"ts": now, "action":"machine.telemetry","session_id":"owner/repo@deadbeef","mission_id":"review-2000000000-active"}),
                serde_json::json!({"ts":"2026-01-01T09:39:02Z","action":"step.start","session_id":"task-review-probe-mid-task","mission_id":"review-2000000000-active","role":"review-probe-mid"}),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 2, "{runs:?}");

        let active_run =
            runs.iter().find(|r| r.id == "review-2000000000-active").expect("active mission row present");
        assert_eq!(
            active_run.status,
            RunStatus::Running,
            "an active mission with a live dispatch-level session must read Running, not vanish or read Abandoned: {active_run:?}"
        );
        assert_eq!(active_run.kind, RunKind::Mission);
        assert!(active_run.tracked);

        // Why: #2123.
        let older_run = runs.iter().find(|r| r.id == "review-1000000000-older").unwrap();
        let active_key = active_run.updated_ts.or(active_run.completed_ts).or(active_run.started_ts).unwrap();
        let older_key = older_run.updated_ts.or(older_run.completed_ts).or(older_run.started_ts).unwrap();
        assert!(
            active_key > older_key,
            "the active mission must rank newer than the older, closed one: active={active_key} older={older_key}"
        );
    }

    /// Why: #3762.
    #[test]
    #[serial_test::serial]
    fn a_running_row_was_active_at_its_newest_record_and_has_not_completed() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let mut mission = minimal_mission("two-seats", vec![], None);
        mission.started_ts = Some(now_unix() - 7_300);
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let record = |ago: u64, action: &str, session: &str, mission: Option<&str>| {
            serde_json::json!({ "ts": crate::usage_sum::iso_from_epoch(now_unix() - ago), "action": action, "session_id": session, "mission_id": mission })
        };
        let two = Some("two-seats");
        let records = [
            record(7_300, "dispatch.start", "two-seats.p.first", two),
            record(7_200, "dispatch.complete", "two-seats.p.first", two),
            record(7_200, "dispatch.start", "two-seats.p.second", two),
            record(30, "dispatch.turn", "two-seats.p.second", two),
            record(7_200, "dispatch.start", "alone", None),
            record(30, "dispatch.turn", "alone", None),
        ];
        let runs = build_runs_in(flows.path(), None, &records, &ScanWindow::default_window()).runs;
        for id in ["two-seats", "alone"] {
            let row = runs.iter().find(|r| r.id == id).unwrap();
            assert_eq!((row.status, row.completed_ts), (RunStatus::Running, None), "{row:?}");
            assert!(row.updated_ts.unwrap() >= now_unix() - 60, "{row:?}");
        }
    }

    /// Why: #3087.
    #[test]
    #[serial_test::serial]
    fn build_runs_3087_freeform_launch_bookends_do_not_complete_the_active_mission() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let id = "freeform-1000000000-abc123";
        let active = minimal_mission(
            id,
            vec![],
            Some(MissionSpec { config_id: "freeform".to_string(), inputs_fingerprint: "fp".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&active).unwrap();
        let run_session = darkmux_types::session_id::SessionId::run(darkmux_types::session_id::RunId::mission(id).unwrap()).to_string();
        let now = darkmux_flow::ts_utc_now();
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({"ts": now, "action":"mission.start","session_id":format!("mission-{id}"),"mission_id":id,"source":"mission_lifecycle"}),
                serde_json::json!({"ts": now, "action":"run.start","session_id":run_session,"mission_id":id}),
                serde_json::json!({"ts": now, "action":"run.complete","session_id":run_session,"mission_id":id}),
            ],
        );
        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == id).expect("the freeform mission has a row");
        assert_eq!(row.status, RunStatus::Running, "launch bookends must not complete an Active mission: {row:?}");
    }

    /// Why: #2123.
    #[test]
    #[serial_test::serial]
    fn build_runs_2123_active_review_mission_reads_complete_after_mission_close() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mut mission = minimal_mission(
            "review-2000000000-active",
            vec![],
            Some(MissionSpec { config_id: "review".to_string(), inputs_fingerprint: "fpn".to_string(), origin: None }),
        );
        mission.status = MissionStatus::Finalized;
        mission.finalized_ts = Some(now_unix());
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let env = MissionEnvelope::new("review-2000000000-active", MissionOutcomeStatus::Clean, &[]);
        darkmux_crew::envelope::finalize_mission(&env);

        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "review-2000000000-active").expect("row present after close");
        assert_eq!(row.status, RunStatus::Complete, "{row:?}");
        assert_eq!(
            row.updated_ts, row.completed_ts,
            "a closed mission's sort key is its completion time, not its start — so it sorts by WHEN it finished"
        );
    }

    #[test]
    #[serial_test::serial]
    fn build_runs_includes_an_untracked_ghost_alongside_a_tracked_mission() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mission = minimal_mission(
            "dispatch-coder-2",
            vec!["p-2".to_string()],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "fp2".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-2", "dispatch-coder-2", vec!["t-2".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t-2", "p-2", vec!["s-2".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("dispatch-coder-2", &task).unwrap();
        let step = minimal_step("s-2", "t-2", Some("crew-dispatch-coder-known"));
        darkmux_crew::lifecycle::save_step("dispatch-coder-2", "p-2", &step).unwrap();

        // Genuinely recent: `build_runs` reads the real clock. Why: #1642.
        let orphan_ts = darkmux_flow::ts_utc_now();
        write_day_file(
            flows.path(),
            &today(),
            &[
                // The tracked mission's own session.
                serde_json::json!({
                    "ts": "2026-07-24T09:00:00Z",
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-coder-known", "mission_id": "dispatch-coder-2",
                }),
                // A genuinely orphaned session — no mission ever minted.
                serde_json::json!({
                    "ts": orphan_ts,
                    "action": "dispatch.start",
                    "session_id": "crew-dispatch-reviewer-orphan",
                    "handle": "reviewer",
                }),
            ],
        );

        let runs = build_runs(flows.path(), None, &[]);
        assert_eq!(runs.len(), 2, "{runs:?}");
        let tracked = runs.iter().find(|r| r.id == "dispatch-coder-2").expect("tracked run present");
        assert!(tracked.tracked);
        let ghost = runs
            .iter()
            .find(|r| r.id == "crew-dispatch-reviewer-orphan")
            .expect("ghost run present");
        assert!(!ghost.tracked);
        assert_eq!(ghost.status, RunStatus::Running);
    }


    fn usage_record(ts: &str, session_id: &str, mission_id: Option<&str>, payload: serde_json::Value) -> serde_json::Value {
        let mut r = serde_json::json!({
            "ts": ts,
            "action": "telemetry.tokens",
            "category": "telemetry",
            "source": "tokens",
            "session_id": session_id,
            "payload": payload,
        });
        if let Some(m) = mission_id {
            r["mission_id"] = serde_json::json!(m);
        }
        r
    }

    /// Why: #2902.
    #[test]
    #[serial_test::serial]
    fn build_runs_rows_carry_their_usage_record_token_sums() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();

        let mission = minimal_mission(
            "dispatch-coder-2",
            vec!["p-2".to_string()],
            Some(MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "fp2".to_string(), origin: None }),
        );
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        let phase = minimal_phase("p-2", "dispatch-coder-2", vec!["t-2".to_string()]);
        darkmux_crew::lifecycle::save_phase(&phase).unwrap();
        let task = minimal_task("t-2", "p-2", vec!["s-2".to_string()], Some("coder"));
        darkmux_crew::lifecycle::save_task("dispatch-coder-2", &task).unwrap();
        let step = minimal_step("s-2", "t-2", Some("crew-dispatch-coder-known"));
        darkmux_crew::lifecycle::save_step("dispatch-coder-2", "p-2", &step).unwrap();

        let now = darkmux_flow::ts_utc_now();
        let provider = |kind: &str, total: u64| {
            serde_json::json!({ "call_kind": kind, "token_source": "provider", "total_tokens": total, "prompt_tokens": total - 10, "completion_tokens": 10 })
        };
        write_day_file(
            flows.path(),
            &today(),
            &[
                // The tracked mission's step session, carrying its mission.
                serde_json::json!({ "ts": "2026-07-24T09:00:00Z", "action": "dispatch.start", "session_id": "crew-dispatch-coder-known", "mission_id": "dispatch-coder-2" }),
                usage_record("2026-07-24T09:01:00Z", "crew-dispatch-coder-known", Some("dispatch-coder-2"), provider("turn", 120)),
                usage_record("2026-07-24T09:02:00Z", "crew-dispatch-coder-known", Some("dispatch-coder-2"), provider("turn", 180)),
                // Its complete must NOT be read: the run has usage records.
                serde_json::json!({ "ts": "2026-07-24T09:03:00Z", "action": "dispatch.complete", "session_id": "crew-dispatch-coder-known", "mission_id": "dispatch-coder-2", "payload": { "total_tokens": 999 } }),
                // A ghost with a work turn and a compactor sub-execution.
                serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "crew-dispatch-reviewer-orphan", "handle": "reviewer" }),
                usage_record(&now, "crew-dispatch-reviewer-orphan", None, provider("turn", 60)),
                usage_record(&now, "crew-dispatch-reviewer-orphan", None, provider("compaction", 90)),
                // A ghost whose only record reported nothing.
                serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "crew-dispatch-silent", "handle": "reviewer" }),
                usage_record(&now, "crew-dispatch-silent", None, serde_json::json!({ "call_kind": "turn", "token_source": "absent" })),
                // A pre-5.0 ghost: no usage record at all, tokens only on its complete.
                serde_json::json!({ "ts": "2026-07-24T09:10:00Z", "action": "dispatch.start", "session_id": "crew-dispatch-legacy", "handle": "reviewer" }),
                serde_json::json!({ "ts": "2026-07-24T09:11:00Z", "action": "dispatch.complete", "session_id": "crew-dispatch-legacy", "payload": { "total_tokens": 700 } }),
            ],
        );
        // A peer mission, seen only in the fleet stream.
        let mut peer_usage = peer_record("telemetry.tokens", &now);
        peer_usage["category"] = serde_json::json!("telemetry");
        peer_usage["source"] = serde_json::json!("tokens");
        peer_usage["payload"] = provider("single_shot", 500);
        let fleet = vec![peer_record("mission.start", &now), peer_usage];

        let runs = build_runs(flows.path(), None, &fleet);
        let tokens = |id: &str| runs.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("{id} in {runs:?}")).tokens;
        assert_eq!(tokens("dispatch-coder-2"), Some(300), "tracked mission: its step session's records, not its complete");
        assert_eq!(tokens("crew-dispatch-reviewer-orphan"), Some(150), "ghost: work + utility, all tokens");
        assert_eq!(tokens("crew-dispatch-silent"), None, "nothing measured is absent, never 0");
        assert_eq!(tokens("crew-dispatch-legacy"), None, "a complete carries no tokens: no usage record, nothing measured");
        assert_eq!(tokens("review-on-the-hub"), Some(500), "peer mission: fleet records fold the same way");
        // The wire drops the field entirely when absent.
        let silent = serde_json::to_value(runs.iter().find(|r| r.id == "crew-dispatch-silent").unwrap()).unwrap();
        assert!(silent.get("tokens").is_none(), "{silent}");
    }

    /// Why: #2902.
    #[test]
    #[serial_test::serial]
    fn build_runs_lab_row_carries_its_dispatch_sessions_token_sum() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_lab_run_with_dispatch_session(lab.path(), "case-x/run1", "lab-sess-1");
        let now = darkmux_flow::ts_utc_now();
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "lab-sess-1", "handle": "coder" }),
                usage_record(&now, "lab-sess-1", None, serde_json::json!({ "call_kind": "turn", "token_source": "provider", "total_tokens": 4200 })),
                serde_json::json!({ "ts": now, "action": "dispatch.complete", "session_id": "lab-sess-1", "handle": "coder", "payload": { "total_tokens": 1 } }),
            ],
        );
        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        let lab_row = runs.iter().find(|r| r.kind == RunKind::Lab).unwrap_or_else(|| panic!("{runs:?}"));
        assert_eq!(lab_row.dispatch_id.as_deref(), Some("lab-sess-1"));
        assert_eq!(lab_row.tokens, Some(4200), "the lab row's own session, not its complete");
        assert!(runs.iter().all(|r| r.kind != RunKind::Dispatch), "the session is claimed, no ghost: {runs:?}");
    }

    /// Why: #2902.
    #[test]
    #[serial_test::serial]
    fn build_runs_with_usage_counts_a_record_in_both_sinks_once() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = darkmux_flow::ts_utc_now();
        let start = serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "both-sinks", "handle": "coder", "source": "crew_dispatch" });
        let mut usage = usage_record(&now, "both-sinks", None, serde_json::json!({ "call_kind": "turn", "token_source": "provider", "total_tokens": 333 }));
        usage["handle"] = serde_json::json!("coder");
        write_day_file(flows.path(), &today(), &[start.clone(), usage.clone()]);
        let fleet = vec![start, usage];
        let built = build_runs_with_usage(flows.path(), None, &fleet, None);
        assert_eq!(built.usage.overall.total, 333, "{:?}", built.usage);
        assert_eq!(built.usage.overall.usage_records, 1);
        let row = built.runs.iter().find(|r| r.id == "both-sinks").expect("one row");
        assert_eq!(row.tokens, Some(333));
    }

    /// The walk never opens the older file, and a complete is never read for tokens.
    #[test]
    #[serial_test::serial]
    fn build_runs_at_the_window_edge_never_reads_a_straddling_runs_complete() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let old_day = cutoff_date_string(RUNS_FLOW_SCAN_WINDOW_DAYS + 1);
        write_day_file(
            flows.path(),
            &old_day,
            &[
                serde_json::json!({ "ts": format!("{old_day}T12:00:00Z"), "action": "dispatch.start", "session_id": "straddle", "handle": "coder" }),
                usage_record(&format!("{old_day}T12:01:00Z"), "straddle", None, serde_json::json!({ "call_kind": "turn", "token_source": "provider", "total_tokens": 900 })),
            ],
        );
        let now = darkmux_flow::ts_utc_now();
        write_day_file(
            flows.path(),
            &today(),
            &[serde_json::json!({ "ts": now, "action": "dispatch.complete", "session_id": "straddle", "handle": "coder", "payload": { "total_tokens": 1000 } })],
        );
        let built = build_runs_with_usage(flows.path(), None, &[], None);
        assert_eq!(built.usage.overall.total, 0, "the bounded scan sees no usage record, and a complete is not tokens");
        let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let widened = build_runs_with_usage(flows.path(), None, &[], Some(now_secs - (RUNS_FLOW_SCAN_WINDOW_DAYS as u64 + 2) * 86_400));
        assert_eq!(widened.usage.overall.total, 900, "widened past the edge, the usage records are read");
    }

    /// Why: #3067.
    #[test]
    #[serial_test::serial]
    fn build_runs_attributes_a_resumed_session_to_itself_and_rows_plus_no_run_equal_the_total() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = darkmux_flow::ts_utc_now();
        let with_exec = |mut r: serde_json::Value| {
            r["execution_id"] = serde_json::json!("exec-resumed");
            r
        };
        let provider = |total: u64| serde_json::json!({ "call_kind": "turn", "token_source": "provider", "total_tokens": total });
        let routing = {
            let mut r = usage_record(&now, "x", None, serde_json::json!({ "call_kind": "single_shot", "purpose": "utility", "token_source": "provider", "total_tokens": 9 }));
            r.as_object_mut().unwrap().remove("session_id");
            r["handle"] = serde_json::json!("radio-router");
            r
        };
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "sess-first", "handle": "coder" }),
                with_exec(usage_record(&now, "sess-first", None, provider(100))),
                serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "sess-resumed", "handle": "coder" }),
                with_exec(usage_record(&now, "sess-resumed", None, provider(40))),
                routing,
            ],
        );
        let built = build_runs_with_usage(flows.path(), None, &[], None);
        let tokens = |id: &str| built.runs.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("{id} in {:?}", built.runs)).tokens;
        assert_eq!((tokens("sess-first"), tokens("sess-resumed")), (Some(100), Some(40)));
        let rows: u64 = built.runs.iter().filter_map(|r| r.tokens).sum();
        assert_eq!(built.usage.no_run.total, 9);
        assert_eq!(rows + built.usage.no_run.total, built.usage.overall.total, "rows plus no-run are the overall");
    }

    /// Why: #3067.
    #[test]
    #[serial_test::serial]
    fn a_usage_entry_two_rows_could_read_is_counted_on_one_row_only() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = darkmux_flow::ts_utc_now();
        let start = |mission: &str| serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "s-shared", "mission_id": mission, "handle": "coder" });
        write_day_file(
            flows.path(),
            &today(),
            &[start("m-a"), start("m-b"), usage_record(&now, "s-shared", None, serde_json::json!({ "call_kind": "turn", "token_source": "provider", "total_tokens": 100 }))],
        );
        for _ in 0..8 {
            let built = build_runs_with_usage(flows.path(), None, &[], None);
            let tokens = |id: &str| built.runs.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("{id}")).tokens;
            let rows: u64 = built.runs.iter().filter_map(|r| r.tokens).sum();
            let u = &built.usage;
            assert_eq!(rows + u.no_run.total + u.unlisted.total, u.overall.total, "{:?}", built.runs.iter().map(|r| (&r.id, r.tokens)).collect::<Vec<_>>());
            assert_eq!((tokens("m-a"), tokens("m-b")), (Some(100), None), "the lower id wins a tie, on every build");
        }
    }

    /// Why: #3067.
    #[test]
    #[serial_test::serial]
    fn the_same_records_attribute_the_same_whichever_mission_is_local() {
        let now = darkmux_flow::ts_utc_now();
        let start = |mission: &str| serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "s-shared", "mission_id": mission, "handle": "coder" });
        let records = [start("m-a"), start("m-b"), usage_record(&now, "s-shared", None, serde_json::json!({ "call_kind": "turn", "token_source": "provider", "total_tokens": 100 }))];
        let serve_with_local = |local: &str| {
            let _g = CrewGuard::new();
            darkmux_crew::lifecycle::save_mission(&minimal_mission(local, vec![], None)).unwrap();
            let flows = TempDir::new().unwrap();
            write_day_file(flows.path(), &today(), &records);
            let built = build_runs_with_usage(flows.path(), None, &[], None);
            let mut by_row: Vec<(String, Option<u64>)> = built.runs.iter().map(|r| (r.id.clone(), r.tokens)).collect();
            by_row.sort();
            let rows: u64 = built.runs.iter().filter_map(|r| r.tokens).sum();
            assert_eq!(rows + built.usage.no_run.total + built.usage.unlisted.total, built.usage.overall.total);
            by_row
        };
        let (a_local, b_local) = (serve_with_local("m-a"), serve_with_local("m-b"));
        assert_eq!(a_local, b_local, "the assignment is a property of the records, not of the serving machine");
    }

    /// Why: #3067.
    #[test]
    #[serial_test::serial]
    fn the_representative_session_of_a_tie_is_the_lower_id_on_every_build() {
        let now = darkmux_flow::ts_utc_now();
        let start = |sid: &str| serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": sid, "mission_id": "m-tie", "handle": "coder" });
        for order in [["s-b", "s-a", "s-c"], ["s-c", "s-a", "s-b"], ["s-a", "s-b", "s-c"]] {
            let _g = CrewGuard::new();
            darkmux_crew::lifecycle::save_mission(&minimal_mission("m-tie", vec![], None)).unwrap();
            let flows = TempDir::new().unwrap();
            let recs: Vec<_> = order.iter().map(|s| start(s)).collect();
            write_day_file(flows.path(), &today(), &recs);
            for _ in 0..6 {
                let built = build_runs_with_usage(flows.path(), None, &[], None);
                let row = built.runs.iter().find(|r| r.id == "m-tie").expect("the mission row");
                assert_eq!(row.dispatch_id.as_deref(), Some("s-a"), "input order {order:?}");
            }
        }
    }

    /// Why: #3067.
    #[test]
    #[serial_test::serial]
    fn rows_plus_no_run_plus_unlisted_equal_the_total_even_for_a_session_with_no_row() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = darkmux_flow::ts_utc_now();
        let provider = |total: u64| serde_json::json!({ "call_kind": "turn", "token_source": "provider", "total_tokens": total });
        let sessionless = {
            let mut r = usage_record(&now, "x", None, serde_json::json!({ "call_kind": "single_shot", "purpose": "utility", "token_source": "provider", "total_tokens": 9 }));
            r.as_object_mut().unwrap().remove("session_id");
            r
        };
        let mission_only = {
            let mut r = usage_record(&now, "x", Some("m-x"), provider(7));
            r.as_object_mut().unwrap().remove("session_id");
            r
        };
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "s-run", "handle": "coder" }),
                usage_record(&now, "s-run", None, provider(100)),
                // No start record: no row is built for this session.
                usage_record(&now, "s-orphan", None, provider(50)),
                mission_only,
                sessionless,
            ],
        );
        let built = build_runs_with_usage(flows.path(), None, &[], None);
        let rows: u64 = built.runs.iter().filter_map(|r| r.tokens).sum();
        let u = &built.usage;
        assert_eq!((u.no_run.total, u.no_run.calls), (9, 1));
        assert_eq!((u.unlisted.total, u.unlisted.calls), (50, 1), "{:?}", built.runs.iter().map(|r| (&r.id, r.tokens)).collect::<Vec<_>>());
        assert_eq!(rows + u.no_run.total + u.unlisted.total, u.overall.total);
    }

    /// Day-file names and the bound come from one clock read. Why: #2902.
    #[test]
    #[serial_test::serial]
    fn build_runs_with_usage_since_widens_the_scan_past_the_default_window() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let old_day = cutoff_date_string(RUNS_FLOW_SCAN_WINDOW_DAYS + 6);
        let provider = |total: u64| {
            serde_json::json!({ "call_kind": "turn", "purpose": "work", "token_source": "provider", "total_tokens": total, "prompt_tokens": total - 10, "completion_tokens": 10, "requested_model": "old-m", "endpoint": "http://h/v1" })
        };
        write_day_file(
            flows.path(),
            &old_day,
            &[
                serde_json::json!({ "ts": format!("{old_day}T12:00:00Z"), "action": "dispatch.start", "session_id": "old-session", "handle": "coder" }),
                usage_record(&format!("{old_day}T12:01:00Z"), "old-session", None, provider(1000)),
            ],
        );
        let now = darkmux_flow::ts_utc_now();
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "new-session", "handle": "coder" }),
                usage_record(&now, "new-session", None, provider(40)),
            ],
        );
        let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();

        // The default window: only today's session and its 40 tokens.
        let default = build_runs_with_usage(flows.path(), None, &[], None);
        assert_eq!(default.usage.overall.total, 40);
        assert!(default.runs.iter().all(|r| r.id != "old-session"), "{:?}", default.runs);
        assert_eq!(build_runs(flows.path(), None, &[]).len(), default.runs.len(), "build_runs is the same union");

        // A bound past the default window reaches the old day file: both
        // the breakdown and the row list now include the old session.
        let since = now_secs - (RUNS_FLOW_SCAN_WINDOW_DAYS as u64 + 7) * 86_400;
        let widened = build_runs_with_usage(flows.path(), None, &[], Some(since));
        assert_eq!(widened.usage.overall.total, 1040, "{:?}", widened.usage);
        assert_eq!(widened.usage.groups.len(), 1);
        assert_eq!(widened.usage.groups[0].requested_model.as_deref(), Some("old-m"));
        let old = widened.runs.iter().find(|r| r.id == "old-session").expect("the old session is a row now");
        assert_eq!(old.tokens, Some(1000));

        // A bound INSIDE the default window narrows the breakdown to the
        // records stamped at or after it (the old file is still not opened).
        let recent = build_runs_with_usage(flows.path(), None, &[], Some(now_secs - 60));
        assert_eq!(recent.usage.overall.total, 40);
        assert_eq!(recent.usage.overall.usage_records, 1);
    }


    /// A record shaped like one a PEER emitted: it exists only in the fleet
    /// stream, never in this machine's day-files.
    fn peer_record(action: &str, ts: &str) -> serde_json::Value {
        serde_json::json!({
            "ts": ts,
            "level": "info",
            "category": "work",
            "stage": "dispatch",
            "action": action,
            "handle": "azure-review",
            "session_id": "peer-session-1",
            "source": "review",
            "model": "gpt-4o",
            "mission_id": "review-on-the-hub",
            "machine_id": "m1-max-32gb-studio",
            "machine_uid": "PEER-UID-1",
        })
    }

    #[test]
    fn mark_not_reporting_is_decided_once_from_the_view_and_the_live_beats() {
        use crate::fleet_view::{gather_view, tests as fv, FLEET_VIEW_CACHE_TTL};
        let s = fv::scripted(fv::identity("laptop", None, Some("nLAPTOP")), vec![]);
        let mut view = gather_view(&s, FLEET_VIEW_CACHE_TTL);
        // Down, unknown, and a peer whose card was read (up).
        let peer = |name: &str, liveness: crate::fleet_view::Liveness, card: crate::fleet_view::CardOutcome| {
            let mut m = view.machines[0].clone();
            m.is_this_machine = false;
            m.entry = Some(crate::wire::RosterMachineEntry::from(&fv::entry(name)));
            m.liveness = liveness;
            m.card = card;
            m
        };
        let read_card = view.machines[0].card.clone();
        let extra = vec![
            peer("studio", crate::fleet_view::Liveness::NoBeat, crate::fleet_view::CardOutcome::Unknown),
            peer("mystery", crate::fleet_view::Liveness::Unknown, crate::fleet_view::CardOutcome::Unknown),
            peer("answered", crate::fleet_view::Liveness::NoBeat, read_card),
        ];
        view.machines.extend(extra);
        let row = |id: &str, machine: &str, status: RunStatus| Run {
            id: id.to_string(),
            kind: RunKind::Dispatch,
            status,
            machine: Some(machine.to_string()),
            machine_uid: None,
            route: None,
            role: None,
            model: None,
            started_ts: None,
            completed_ts: None,
            updated_ts: None,
            tracked: false,
            dispatch_id: Some(format!("d-{id}")),
            abandoned_reason: None,
            tokens: None,
            workload: None,
            verify_passed: None,
            relay: None,
            receive_key: 0,
            not_reporting: false,
            activity: None,
            activity_elapsed_ms: None,
        };
        let mut runs = vec![
            row("down", "studio", RunStatus::Running),
            row("beating", "studio", RunStatus::Running),
            row("done", "studio", RunStatus::Complete),
            row("here", "laptop", RunStatus::Running),
            row("unknown-machine", "elsewhere", RunStatus::Running),
            row("liveness-unknown", "mystery", RunStatus::Running),
            row("card-read", "answered", RunStatus::Running),
        ];
        let live: HashSet<String> = ["d-beating".to_string()].into();
        mark_not_reporting(&mut runs, &view, &live);
        let flags: Vec<(&str, bool)> = runs.iter().map(|r| (r.id.as_str(), r.not_reporting)).collect();
        assert_eq!(flags, [("down", true), ("beating", false), ("done", false), ("here", false), ("unknown-machine", false), ("liveness-unknown", false), ("card-read", false)]);
    }

    #[test]
    fn hub_key_reads_the_stream_id_as_ms_times_1024_plus_seq() {
        assert_eq!(hub_key("1700000000000-3"), Some(1_700_000_000_000 * 1024 + 3));
        assert_eq!(hub_key("1700000000000-5000"), Some(1_700_000_000_000 * 1024 + 1023));
        assert_eq!(hub_key("nope"), None);
    }

    /// Why: #3017.
    #[test]
    #[serial_test::serial]
    fn a_skewed_peer_clock_does_not_decide_a_rows_receive_key() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let rec = |mission: &str, session: &str, ts: &str, hub: &str| {
            let mut v = peer_record("dispatch.start", ts);
            v["mission_id"] = serde_json::json!(mission);
            v["session_id"] = serde_json::json!(session);
            v["hub_id"] = serde_json::json!(hub);
            v
        };
        let fleet = vec![
            rec("skewed-mission", "s-skewed", "2096-01-01T00:00:00Z", "1700000000000-0"),
            rec("honest-mission", "s-honest", &darkmux_flow::ts_utc_now(), "1700000100000-0"),
        ];
        let runs = build_runs(flows.path(), None, &fleet);
        let key = |id: &str| runs.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("{id}")).receive_key;
        assert_eq!(key("skewed-mission"), 1_700_000_000_000 * 1024);
        assert!(key("skewed-mission") < key("honest-mission"));
        let skewed = runs.iter().find(|r| r.id == "skewed-mission").unwrap();
        assert!(skewed.updated_ts > Some(3_900_000_000), "the executor's clock still says 2096; only the key ignores it");
    }

    /// Why: #3017.
    #[test]
    #[serial_test::serial]
    fn a_mission_gets_the_same_receive_key_built_locally_and_as_a_peer() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let mut start = peer_record("dispatch.start", "2096-01-01T00:00:00Z");
        start["hub_id"] = serde_json::json!("1700000000000-0");
        let mut done = peer_record("dispatch.complete", "2096-01-01T00:00:05Z");
        done["hub_id"] = serde_json::json!("1700000007000-2");
        let fleet = vec![start, done];
        let peer_key = build_runs(flows.path(), None, &fleet)
            .iter()
            .find(|r| r.id == "review-on-the-hub")
            .expect("peer row")
            .receive_key;
        assert_eq!(peer_key, 1_700_000_007_000 * 1024 + 2);

        // The owning machine: the same mission, durable on disk.
        darkmux_crew::lifecycle::save_mission(&minimal_mission("review-on-the-hub", vec![], None)).unwrap();
        let local = build_runs(flows.path(), None, &fleet);
        let row = local.iter().find(|r| r.id == "review-on-the-hub").unwrap();
        assert!(row.tracked, "built from the durable record");
        assert_eq!(row.receive_key, peer_key);
    }

    #[test]
    #[serial_test::serial]
    fn a_peers_mission_becomes_one_run_row_from_the_fleet_stream() {
        // `load_missions()` runs inside: guarded so it never reads the operator's real missions. Why: #2682.
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap(); // deliberately EMPTY: the peer's
        // records were never written to this machine's flows dir.
        let fleet = vec![
            peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
            peer_record("dispatch.complete", &darkmux_flow::ts_utc_now()),
        ];
        let runs = build_runs(flows.path(), None, &fleet);
        let row = runs
            .iter()
            .find(|r| r.id == "review-on-the-hub")
            .expect("a mission seen only in the fleet stream must still produce a run row");
        assert_eq!(row.kind, RunKind::Mission, "one row per mission, not one per session");
        assert!(!row.tracked, "this machine has no durable record of a peer's mission");
        assert_eq!(row.machine.as_deref(), Some("m1-max-32gb-studio"));
        assert_eq!(row.model.as_deref(), Some("gpt-4o"), "route/model borrowed from its sessions");
        // and NOT also a loose per-session ghost for the same work
        assert!(
            !runs.iter().any(|r| r.id == "peer-session-1"),
            "the peer's session is represented by its mission row, not duplicated as a ghost"
        );
    }

    /// The asker writes only its routing decision; the executor's records name the relay session and no mission.
    /// Why: #4049.
    #[test]
    #[serial_test::serial]
    fn a_dispatch_routed_to_a_peer_is_listed_once_with_the_executors_outcome() {
        use darkmux_types::session_id::{RunId, SessionId};
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let asker = SessionId::adhoc(RunId::mission("dispatch-coder-1").unwrap(), "coder", "n1");
        let relay = SessionId::relay(asker.clone(), "laptop").wire();
        let route = serde_json::json!({
            "ts": darkmux_flow::ts_utc_now(), "level": "info", "category": "work", "stage": "dispatch", "action": "dispatch.route",
            "handle": "coder", "session_id": asker.wire(), "mission_id": "dispatch-coder-1", "machine_id": "laptop",
            "machine_uid": "LAPTOP-UID", "payload": {"target_machine": "studio", "decision": "pinned"},
        });
        let ran = |action: &str| {
            let mut r = peer_record(action, &darkmux_flow::ts_utc_now());
            r["session_id"] = serde_json::json!(relay);
            r.as_object_mut().unwrap().remove("mission_id");
            r
        };
        let listed = |fleet: Vec<serde_json::Value>| -> Vec<(String, RunStatus)> {
            build_runs(flows.path(), None, &fleet).into_iter().map(|r| (r.id, r.status)).collect()
        };
        assert_eq!(listed(vec![route.clone()]), [], "a route is a decision, not a run");
        assert!(mission_owner_machine(flows.path(), vec![route.clone()], "dispatch-coder-1").is_none());
        let done = vec![route.clone(), ran("dispatch.start"), ran("dispatch.complete")];
        assert_eq!(listed(done), [(relay.clone(), RunStatus::Complete)]);
        for own in [[route.clone(), peer_record("dispatch.start", &darkmux_flow::ts_utc_now())], [peer_record("dispatch.start", &darkmux_flow::ts_utc_now()), route.clone()]] {
            let mut own = own.to_vec();
            own.iter_mut().for_each(|r| r["mission_id"] = serde_json::json!("dispatch-coder-1"));
            assert_eq!(listed(own), [("dispatch-coder-1".to_string(), RunStatus::Running)], "work of its own makes it one");
        }
    }

    /// Written by the real lifecycle writer under a throwaway peer state. Why: #3124.
    fn peer_run_records(mission_id: &str, config_id: &str) -> Vec<serde_json::Value> {
        let peer = CrewGuard::new();
        let mut mission = minimal_mission(
            mission_id,
            vec![],
            Some(MissionSpec { config_id: config_id.to_string(), inputs_fingerprint: "fp".to_string(), origin: None }),
        );
        mission.started_ts = None;
        darkmux_crew::lifecycle::save_mission(&mission).unwrap();
        darkmux_crew::lifecycle::mission_start_with_reasoning(mission_id, Some("darkmux dispatch coder")).unwrap();
        darkmux_crew::lifecycle::mission_close_with_reasoning(mission_id, None).unwrap();
        let mut records: Vec<serde_json::Value> = std::fs::read_dir(peer.join("flows"))
            .unwrap()
            .flat_map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap().lines().map(String::from).collect::<Vec<_>>())
            .filter_map(|l| serde_json::from_str(&l).ok())
            .collect();
        assert!(
            records.iter().any(|r| r["action"] == "mission.start"),
            "the peer must have written its mission.start: {records:?}"
        );
        // Written on this host, so they name it; a peer's records name the peer.
        for r in &mut records {
            r["machine_id"] = serde_json::json!("studio");
            r["machine_uid"] = serde_json::json!("PEER-UID-1");
        }
        let session = darkmux_types::session_id::SessionId::adhoc(
            darkmux_types::session_id::RunId::mission(mission_id).unwrap(),
            "coder",
            "n1",
        )
        .wire();
        for action in ["dispatch.start", "dispatch.complete"] {
            records.push(serde_json::json!({
                "ts": darkmux_flow::ts_utc_now(), "level": "info", "category": "work", "stage": "dispatch",
                "action": action, "handle": "coder", "session_id": session, "mission_id": mission_id,
                "machine_id": "studio", "machine_uid": "PEER-UID-1",
            }));
        }
        records
    }

    /// Why: #3124.
    #[test]
    #[serial_test::serial]
    fn a_peers_bare_dispatch_reads_dispatch_from_the_fleet_stream() {
        let fleet = peer_run_records("dispatch-coder-1791436244-b9a0-0", "dispatch");
        let _here = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let runs = build_runs(flows.path(), None, &fleet);
        let row = runs.iter().find(|r| r.id == "dispatch-coder-1791436244-b9a0-0").unwrap_or_else(|| panic!("{runs:?}"));
        assert!(!row.tracked, "premise: this machine holds no record of the peer's run");
        assert_eq!(row.kind, RunKind::Dispatch, "{row:?}");
    }

    /// Why: #3124.
    #[test]
    #[serial_test::serial]
    fn a_peers_mission_and_a_run_naming_no_config_read_mission_from_the_fleet_stream() {
        let mut fleet = peer_run_records("review-1791436244-a1b2c3", "review");
        let mut legacy = peer_run_records("dispatch-coder-1791436599-c81c-0", "dispatch");
        for r in &mut legacy {
            if let Some(p) = r.get_mut("payload").and_then(|p| p.as_object_mut()) {
                p.remove("config_id");
            }
        }
        fleet.extend(legacy);
        let _here = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let runs = build_runs(flows.path(), None, &fleet);
        for id in ["review-1791436244-a1b2c3", "dispatch-coder-1791436599-c81c-0"] {
            let row = runs.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("{id}: {runs:?}"));
            assert!(!row.tracked, "{id}: premise");
            assert_eq!(row.kind, RunKind::Mission, "{id}: {row:?}");
        }
    }

    /// Two machines that share a display name are still two machines.
    #[test]
    #[serial_test::serial]
    fn a_peers_mission_row_carries_the_uid_of_the_machine_that_ran_it() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let fleet = vec![
            peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
            peer_record("dispatch.complete", &darkmux_flow::ts_utc_now()),
        ];
        let runs = build_runs(flows.path(), None, &fleet);
        let row = runs.iter().find(|r| r.id == "review-on-the-hub").expect("the peer's mission row");
        assert_eq!(row.machine_uid.as_deref(), Some("PEER-UID-1"));
    }

    #[test]
    fn ghost_runs_carry_the_sessions_machine_uid_or_none() {
        let mut idx = HashMap::new();
        let base = SessionAgg {
            has_start: true,
            start_ts: Some("2026-07-24T10:00:00Z".to_string()),
            last_activity_ts: Some("2026-07-24T10:00:00Z".to_string()),
            machine: Some("Mac".to_string()),
            ..Default::default()
        };
        idx.insert("with-uid".to_string(), SessionAgg { machine_uid: Some("UID-A".to_string()), ..base.clone() });
        idx.insert("no-uid".to_string(), base);
        let now_ms = parse_flow_ts("2026-07-24T10:00:00Z").unwrap() * 1_000;
        let ghosts = ghost_runs(&idx, &HashSet::new(), &HashSet::new(), &HashSet::new(), now_ms);
        let uid_of = |id: &str| ghosts.iter().find(|g| g.id == id).unwrap().machine_uid.clone();
        assert_eq!(uid_of("with-uid").as_deref(), Some("UID-A"));
        assert_eq!(uid_of("no-uid"), None);
    }

    #[test]
    fn the_session_index_folds_machine_uid_from_records() {
        let flows = TempDir::new().unwrap();
        let fleet = vec![
            serde_json::json!({"ts": darkmux_flow::ts_utc_now(), "action": "dispatch.start", "session_id": "s-uid",
                "handle": "coder", "machine_id": "Mac", "machine_uid": "UID-B"}),
            serde_json::json!({"ts": darkmux_flow::ts_utc_now(), "action": "dispatch.start", "session_id": "s-nouid",
                "handle": "coder", "machine_id": "Mac"}),
        ];
        let idx = build_flow_session_index(flows.path(), &fleet, RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        assert_eq!(idx["s-uid"].machine_uid.as_deref(), Some("UID-B"));
        assert_eq!(idx["s-nouid"].machine_uid, None);
    }

    /// Why: #1915.
    #[test]
    #[serial_test::serial]
    fn a_peers_untracked_mission_carries_its_representative_session_as_the_drill_target() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let fleet = vec![
            peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
            peer_record("dispatch.complete", &darkmux_flow::ts_utc_now()),
        ];
        let runs = build_runs(flows.path(), None, &fleet);
        let row = runs.iter().find(|r| r.id == "review-on-the-hub").unwrap();
        assert!(!row.tracked, "this test's own premise: the row must be untracked");
        assert_eq!(
            row.dispatch_id.as_deref(),
            Some("peer-session-1"),
            "an untracked mission row must carry its representative session as a drill target, not None: {row:?}"
        );
    }

    /// Why: #1918.
    #[test]
    #[serial_test::serial]
    fn an_untracked_missions_ambiguous_representative_session_gets_no_drill_target() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let mut collided_record = peer_record("dispatch.start", &darkmux_flow::ts_utc_now());
        collided_record["mission_id"] = serde_json::json!("review-on-a-different-hub");
        let fleet = vec![
            peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
            peer_record("dispatch.complete", &darkmux_flow::ts_utc_now()),
            // Same session_id ("peer-session-1", from `peer_record`), a
            // DIFFERENT mission_id — the collision.
            collided_record,
        ];
        let runs = build_runs(flows.path(), None, &fleet);
        let row = runs.iter().find(|r| r.id == "review-on-the-hub").expect("row for review-on-the-hub");
        assert!(!row.tracked, "this test's own premise: the row must be untracked");
        assert_eq!(
            row.dispatch_id, None,
            "a representative session shared by another mission must never be handed out as a drill target, \
             even though the mechanical representative-session pick still succeeds: {row:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn with_no_fleet_records_there_is_no_peer_row() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let runs = build_runs(flows.path(), None, &[]);
        assert!(
            !runs.iter().any(|r| r.id == "review-on-the-hub"),
            "the peer row must come from the fleet stream, not from thin air"
        );
    }


    #[test]
    #[serial_test::serial]
    fn peer_mission_runs_matches_build_runs_peer_half_for_the_same_input() {
        let _g = CrewGuard::new();
        // The narrow entry point must agree with `build_runs`. Why: #1711.
        let flows = TempDir::new().unwrap();
        let fleet = vec![peer_record("mission.start", &darkmux_flow::ts_utc_now())];
        let known: HashSet<String> = HashSet::new();

        let via_build_runs = build_runs(flows.path(), None, &fleet);
        let from_build_runs =
            via_build_runs.iter().find(|r| r.id == "review-on-the-hub").expect("peer row from build_runs");

        let narrow = peer_mission_runs(flows.path(), &fleet, &known);
        let from_narrow =
            narrow.iter().find(|r| r.id == "review-on-the-hub").expect("peer row from peer_mission_runs");

        assert_eq!(from_narrow.status, from_build_runs.status);
        assert_eq!(from_narrow.machine, from_build_runs.machine);
        assert_eq!(from_narrow.tracked, from_build_runs.tracked);
        assert!(!from_narrow.tracked);
    }

    #[test]
    #[serial_test::serial]
    fn peer_mission_runs_excludes_a_known_local_mission_id() {
        let _g = CrewGuard::new();
        // A known local mission is never echoed back as a peer row. Why: #1711.
        let flows = TempDir::new().unwrap();
        let fleet = vec![peer_record("mission.start", &darkmux_flow::ts_utc_now())];
        let mut known: HashSet<String> = HashSet::new();
        known.insert("review-on-the-hub".to_string());

        let narrow = peer_mission_runs(flows.path(), &fleet, &known);
        assert!(
            !narrow.iter().any(|r| r.id == "review-on-the-hub"),
            "a mission in `known_mission_ids` must never appear as a peer row: {narrow:?}"
        );
    }

    #[test]
    fn peer_mission_runs_is_empty_with_no_fleet_records_and_no_local_orphans() {
        let flows = TempDir::new().unwrap();
        let known: HashSet<String> = HashSet::new();
        let narrow = peer_mission_runs(flows.path(), &[], &known);
        assert!(narrow.is_empty(), "{narrow:?}");
    }

    /// Why: #1711.
    #[test]
    #[serial_test::serial]
    fn peer_mission_runs_never_labels_a_same_machine_orphan_as_a_peer() {
        let prev = std::env::var("DARKMUX_MACHINE_ID").ok();
        // SAFETY: serialized via #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_MACHINE_ID", "this-reader") };

        let flows = TempDir::new().unwrap();
        let rec = serde_json::json!({
            "ts": darkmux_flow::ts_utc_now(), "level": "info", "category": "work",
            "tier": "local", "stage": "dispatch", "action": "mission.start",
            "handle": "review", "session_id": "orphan-s1", "machine_id": "this-reader",
            "mission_id": "orphan-local-1",
        });
        write_day_file(flows.path(), &today(), &[rec]);

        let known: HashSet<String> = HashSet::new();
        let narrow = peer_mission_runs(flows.path(), &[], &known);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_MACHINE_ID", v),
                None => std::env::remove_var("DARKMUX_MACHINE_ID"),
            }
        }

        assert!(
            !narrow.iter().any(|r| r.id == "orphan-local-1"),
            "a same-machine orphan must never render as a peer row: {narrow:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn peer_mission_runs_still_surfaces_a_genuinely_foreign_machine() {
        let prev = std::env::var("DARKMUX_MACHINE_ID").ok();
        unsafe { std::env::set_var("DARKMUX_MACHINE_ID", "this-reader") };

        let flows = TempDir::new().unwrap();
        let rec = serde_json::json!({
            "ts": darkmux_flow::ts_utc_now(), "level": "info", "category": "work",
            "tier": "local", "stage": "dispatch", "action": "mission.start",
            "handle": "review", "session_id": "peer-s1", "machine_id": "genuinely-a-peer",
            "mission_id": "peer-local-1",
        });
        write_day_file(flows.path(), &today(), &[rec]);

        let known: HashSet<String> = HashSet::new();
        let narrow = peer_mission_runs(flows.path(), &[], &known);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_MACHINE_ID", v),
                None => std::env::remove_var("DARKMUX_MACHINE_ID"),
            }
        }

        assert!(
            narrow.iter().any(|r| r.id == "peer-local-1"),
            "a genuinely foreign machine id must still surface as a peer row: {narrow:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_closed_peer_mission_reads_complete_not_running() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let fleet = vec![
            peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
            serde_json::json!({
                "ts": darkmux_flow::ts_utc_now(),
                "action": "mission.close",
                "source": "mission_lifecycle",
                "session_id": "mission-review-on-the-hub",
                "mission_id": "review-on-the-hub",
                "machine_id": "m1-max-32gb-studio",
            }),
        ];
        let runs = build_runs(flows.path(), None, &fleet);
        let row = runs.iter().find(|r| r.id == "review-on-the-hub").unwrap();
        assert_eq!(row.status, RunStatus::Complete);
        assert!(row.completed_ts.is_some(), "a closed mission carries its completion stamp");
        // (#3074) Peer mission resolves role and model from sessions just like local mission
        assert_eq!(row.role.as_deref(), Some("azure-review"));
        assert_eq!(row.model.as_deref(), Some("gpt-4o"));
    }

    /// (#3074) Peer mission accepts run.complete and run.error as terminal records.
    #[test]
    #[serial_test::serial]
    fn peer_mission_reads_run_complete_and_run_error_as_terminal() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let fleet_complete = vec![
            peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
            serde_json::json!({
                "ts": darkmux_flow::ts_utc_now(),
                "action": "run.complete",
                "session_id": "mission-review-on-the-hub",
                "mission_id": "review-on-the-hub",
                "machine_id": "m1-max-32gb-studio",
            }),
        ];
        let runs_complete = build_runs(flows.path(), None, &fleet_complete);
        let row_complete = runs_complete.iter().find(|r| r.id == "review-on-the-hub").unwrap();
        assert_eq!(row_complete.status, RunStatus::Complete);
        assert!(row_complete.completed_ts.is_some());

        let fleet_error = vec![
            peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
            serde_json::json!({
                "ts": darkmux_flow::ts_utc_now(),
                "action": "run.error",
                "session_id": "mission-review-on-the-hub",
                "mission_id": "review-on-the-hub",
                "machine_id": "m1-max-32gb-studio",
            }),
        ];
        let runs_error = build_runs(flows.path(), None, &fleet_error);
        let row_error = runs_error.iter().find(|r| r.id == "review-on-the-hub").unwrap();
        assert_eq!(row_error.status, RunStatus::Error);
    }

    fn left_active_record(action: &str, session: &str, ts: &str, payload: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "ts": ts, "action": action, "handle": "coder-phase", "session_id": session, "payload": payload,
            "mission_id": "left-active", "machine_id": "m1-max-32gb-studio", "machine_uid": "PEER-UID-1",
        })
    }

    /// The launch's own records, the run's bookends around `work`, `run_end` last.
    fn launch_records(ts: &str, work: &[(&str, serde_json::Value)], run_end: (&str, serde_json::Value)) -> Vec<serde_json::Value> {
        let run = |action: &str, payload| left_active_record(action, "left-active.run", ts, payload);
        let mut records = vec![run("mission.start", serde_json::json!({})), run("run.start", serde_json::json!({}))];
        for (end, payload) in work {
            records.push(left_active_record("dispatch.start", "left-active.task.t1", ts, serde_json::json!({})));
            records.push(left_active_record(end, "left-active.task.t1", ts, payload.clone()));
        }
        records.push(run(run_end.0, run_end.1));
        records
    }

    fn left_active_row(fleet: &[serde_json::Value]) -> Run {
        let flows = TempDir::new().unwrap();
        build_runs(flows.path(), None, fleet).into_iter().find(|r| r.id == "left-active").expect("the mission's row")
    }

    /// The same records, read by a peer and then by the machine that holds the mission. Why: #3760.
    #[test]
    #[serial_test::serial]
    fn a_peer_reads_a_mission_its_launch_left_active_as_the_owner_does() {
        let _g = CrewGuard::new();
        let _budget = InactivityBudgetGuard::seconds(60);
        let none = || serde_json::json!({});
        let gate = || serde_json::json!({"result_class": "ok", "gate": "coder-phase"});
        let failed = || serde_json::json!({"result_class": "error"});
        let stopped = || serde_json::json!({"result_class": "error", "stop_reason": "SIGINT"});
        let cases = [
            ("freeform", vec![], ("run.complete", none()), RunStatus::Running),
            ("at its gate", vec![("dispatch.complete", none())], ("run.complete", gate()), RunStatus::Running),
            ("at its gate, a seat failed", vec![("dispatch.error", failed())], ("run.complete", gate()), RunStatus::Error),
            ("unknown step kinds", vec![], ("run.error", failed()), RunStatus::Error),
            ("stopped", vec![("dispatch.error", stopped())], ("run.error", stopped()), RunStatus::Abandoned),
        ];
        // A mission may wait for days, so the second time is long past the liveness window.
        for ts in [darkmux_flow::ts_utc_now(), format!("{}T00:00:00Z", cutoff_date_string(1))] {
            for (what, work, run_end, want) in &cases {
                let records = launch_records(&ts, work, run_end.clone());
                let peer = left_active_row(&records);
                assert!(!peer.tracked, "{what}: the peer's reading");
                assert_eq!(peer.status, *want, "{what} at {ts}: {peer:?}");
                assert!(*want != RunStatus::Running || peer.completed_ts.is_none(), "{what} at {ts}: it has not completed");

                darkmux_crew::lifecycle::save_mission(&minimal_mission("left-active", vec![], None)).unwrap();
                let owner = left_active_row(&records);
                std::fs::remove_dir_all(_g.join("missions").join("left-active")).unwrap();
                assert!(owner.tracked, "{what}: the owner's reading");
                assert_eq!(owner.status, peer.status, "{what} at {ts}");
            }
        }
    }

    /// Why: #3760.
    #[test]
    #[serial_test::serial]
    fn a_missions_close_or_abort_after_its_gate_ends_it_on_a_peer() {
        let _g = CrewGuard::new();
        let gate = serde_json::json!({"result_class": "ok", "gate": "coder-phase"});
        let (launched, signed_off) = ("2026-09-27T10:00:00Z", "2026-09-28T09:00:00Z");
        for (end, status, completed) in [("mission.close", RunStatus::Complete, parse_flow_ts(signed_off)), ("mission.abort", RunStatus::Abandoned, None)] {
            let mut records = launch_records(launched, &[], ("run.complete", gate.clone()));
            records.push(left_active_record(end, "left-active.run", signed_off, serde_json::json!({})));
            let flows = TempDir::new().unwrap();
            let runs = build_runs_in(flows.path(), None, &records, &ScanWindow::since(1_790_467_200)).runs;
            let row = runs.iter().find(|r| r.id == "left-active").unwrap();
            assert_eq!((row.status, row.completed_ts), (status, completed), "{end}: it ends at the sign-off, not the gate");
        }
    }

    /// Why: #3760.
    #[test]
    #[serial_test::serial]
    fn a_finished_run_ends_the_mission_on_a_peer_without_a_close() {
        let _g = CrewGuard::new();
        let cases = [
            (serde_json::json!({"result_class": "ok", "status": "Clean"}), RunStatus::Complete),
            (serde_json::json!({"result_class": "ok", "status": "Degraded"}), RunStatus::Degraded),
            // A panel or radio command's run: it holds no mission, so no close ever follows.
            (serde_json::json!({"result_class": "ok"}), RunStatus::Complete),
        ];
        for (payload, want) in cases {
            let row = left_active_row(&launch_records(&darkmux_flow::ts_utc_now(), &[], ("run.complete", payload)));
            assert_eq!(row.status, want, "{row:?}");
            assert!(row.completed_ts.is_some());
        }
    }

    /// `with_starts` false leaves the starts out, as when they aged out of the window.
    /// The ids sort the run session first, so the first session's handle would be the config id.
    fn peer_run_and_execution(with_starts: bool) -> Vec<serde_json::Value> {
        let now = darkmux_flow::ts_utc_now();
        let rec = |action: &str, session: &str, handle: &str| {
            serde_json::json!({
                "ts": now, "action": action, "handle": handle, "session_id": session,
                "mission_id": "peer-role", "machine_id": "m1-max-32gb-studio",
            })
        };
        let mut records = Vec::new();
        if with_starts {
            records.extend([rec("run.start", "peer-role.run", "review"), rec("dispatch.start", "peer-role.task.probe", "reviewer")]);
        }
        records.extend([rec("dispatch.complete", "peer-role.task.probe", "reviewer"), rec("run.complete", "peer-role.run", "review")]);
        records
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn a_peer_mission_row_names_the_executions_role_not_the_run_bookends_config_id() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let runs = build_runs(flows.path(), None, peer_run_and_execution(true));
        let row = runs.iter().find(|r| r.id == "peer-role").expect("the peer mission's row");
        assert_eq!(row.role.as_deref(), Some("reviewer"), "{row:?}");
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn a_peer_mission_row_whose_starts_aged_out_still_names_the_executions_role() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let runs = build_runs(flows.path(), None, peer_run_and_execution(false));
        let row = runs.iter().find(|r| r.id == "peer-role").expect("the peer mission's row");
        assert_eq!(row.role.as_deref(), Some("reviewer"), "{row:?}");
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn peer_mission_run_error_after_mission_close_reads_error() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let mission_rec = |action: &str, ts: &str| {
            let mut r = peer_record(action, ts);
            r["session_id"] = serde_json::json!("mission-review-on-the-hub");
            r
        };
        let fleet = vec![
            peer_record("dispatch.start", "2026-09-27T10:00:00Z"),
            peer_record("dispatch.complete", "2026-09-27T10:01:00Z"),
            mission_rec("mission.close", "2026-09-27T10:02:00Z"),
            mission_rec("run.error", "2026-09-27T10:03:00Z"),
        ];
        // The window reaches the fixture's own day, so the result never depends on today's date.
        let runs = build_runs_in(flows.path(), None, &fleet, &ScanWindow::since(1_790_467_200)).runs;
        let row = runs.iter().find(|r| r.id == "review-on-the-hub").unwrap();
        assert_eq!(row.status, RunStatus::Error, "the run's bookend outranks the close: {row:?}");
    }

    /// (#3074) When dispatch.start has aged out, mission_to_run falls back to a session
    /// that still has a role and model.
    #[test]
    #[serial_test::serial]
    fn mission_with_aged_out_dispatch_start_falls_back_to_session_with_role_and_model() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let rec = serde_json::json!({
            "ts": darkmux_flow::ts_utc_now(),
            "level": "info",
            "category": "work",
            "tier": "local",
            "stage": "dispatch",
            "action": "dispatch.complete",
            "handle": "fallback-coder",
            "model": "qwen3.6",
            "session_id": "task-aged-1",
            "mission_id": "mission-aged-out",
        });
        write_day_file(flows.path(), &today(), &[rec]);

        let mission_dir = _g.join("missions").join("mission-aged-out");
        std::fs::create_dir_all(&mission_dir).unwrap();
        let mission = serde_json::json!({
            "id": "mission-aged-out",
            "description": "aged mission",
            "phase_ids": [],
            "created_ts": 1_700_000_000u64,
        });
        std::fs::write(mission_dir.join("mission.json"), serde_json::to_string(&mission).unwrap()).unwrap();

        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "mission-aged-out").expect("mission row present");
        assert_eq!(row.role.as_deref(), Some("fallback-coder"));
        assert_eq!(row.model.as_deref(), Some("qwen3.6"));
    }

    /// Why: #3074.
    #[test]
    #[serial_test::serial]
    fn a_mission_whose_starts_aged_out_names_the_executions_role_not_the_run_bookends_config_id() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = darkmux_flow::ts_utc_now();
        let rec = |action: &str, session: &str, handle: &str| {
            serde_json::json!({
                "ts": now, "action": action, "handle": handle, "session_id": session, "mission_id": "mission-aged-two",
            })
        };
        write_day_file(
            flows.path(),
            &today(),
            &[rec("dispatch.complete", "mission-aged-two.task.t", "coder"), rec("run.complete", "mission-aged-two.run", "coder-phase")],
        );
        let mission_dir = _g.join("missions").join("mission-aged-two");
        std::fs::create_dir_all(&mission_dir).unwrap();
        let mission = serde_json::json!({
            "id": "mission-aged-two",
            "description": "aged mission",
            "phase_ids": [],
            "created_ts": 1_700_000_000u64,
        });
        std::fs::write(mission_dir.join("mission.json"), serde_json::to_string(&mission).unwrap()).unwrap();

        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "mission-aged-two").expect("mission row present");
        assert_eq!(row.role.as_deref(), Some("coder"), "{row:?}");
    }

    /// Why: #1705.
    #[test]
    #[serial_test::serial]
    fn a_stale_unclosed_peer_mission_is_abandoned_not_running() {
        let _g = CrewGuard::new();
        // Budget pinned: `stale_after_ms()` is twice a knob the environment owns. Why: #2682.
        let _budget = InactivityBudgetGuard::seconds(60);
        let flows = TempDir::new().unwrap();
        // Yesterday: inside the 14-day scan window, outside the 120s liveness window.
        let stale_ts = format!("{}T00:00:00Z", cutoff_date_string(1));
        let fleet = vec![peer_record("dispatch.start", &stale_ts)];
        let runs = build_runs(flows.path(), None, &fleet);
        let row = runs.iter().find(|r| r.id == "review-on-the-hub").unwrap();
        assert_eq!(row.status, RunStatus::Abandoned);
        // Why: #1907.
        assert_eq!(row.abandoned_reason, Some(AbandonReason::NoTerminal));
    }

    /// Why: #1627, #1707.
    #[test]
    #[serial_test::serial]
    fn an_aborted_peer_mission_reads_abandoned_not_complete() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let fleet = vec![
            peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
            serde_json::json!({
                "ts": darkmux_flow::ts_utc_now(),
                "action": "mission.abort",
                "source": "mission_lifecycle",
                "session_id": "mission-review-on-the-hub",
                "mission_id": "review-on-the-hub",
                "machine_id": "m1-max-32gb-studio",
            }),
        ];
        let runs = build_runs(flows.path(), None, &fleet);
        let row = runs.iter().find(|r| r.id == "review-on-the-hub").unwrap();
        assert_eq!(
            row.status,
            RunStatus::Abandoned,
            "an abort is teardown, not success — this is what the tracked path does \
             (MissionStatus::Aborted => RunStatus::Abandoned)"
        );
        assert!(
            row.completed_ts.is_none(),
            "a torn-down mission never completed, so it carries no completion stamp"
        );
        // Why: #1907.
        assert_eq!(
            row.abandoned_reason,
            Some(AbandonReason::Aborted),
            "a `mission abort` record must carry the Aborted reason on the wire, not just the collapsed status"
        );
    }

    /// A run's status is decided once, and every view renders it. A signal's stop was saved as finalized before #4045.
    /// Why: #3158.
    #[test]
    #[serial_test::serial]
    fn a_finalized_run_the_operator_stopped_reads_aborted_for_a_mission_and_a_dispatch() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let finalize = |id: &str, config: &str, stop: Option<&str>| {
            let mut m = minimal_mission(id, vec![], Some(MissionSpec { config_id: config.to_string(), inputs_fingerprint: "fp".to_string(), origin: None }));
            m.status = MissionStatus::Finalized;
            darkmux_crew::lifecycle::save_mission(&m).unwrap();
            let env = MissionEnvelope { stop_reason: stop.map(str::to_string), ..MissionEnvelope::new(id, MissionOutcomeStatus::Error, &[]) };
            darkmux_crew::lifecycle::save_envelope(id, &env).unwrap();
        };
        finalize("m-stopped", "review", Some("SIGTERM"));
        finalize("d-stopped", "dispatch", Some("SIGTERM"));
        finalize("m-failed", "review", None);
        let runs = build_runs(flows.path(), None, &[]);
        let row = |id: &str| runs.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("no row {id}"));
        assert_eq!(row("d-stopped").kind, RunKind::Dispatch);
        for id in ["m-stopped", "d-stopped"] {
            assert_eq!((row(id).status, row(id).abandoned_reason), (RunStatus::Abandoned, Some(AbandonReason::Aborted)), "{id}");
        }
        assert_eq!((row("m-failed").status, row("m-failed").abandoned_reason), (RunStatus::Error, None));
    }

    /// Why: #3158.
    #[test]
    #[serial_test::serial]
    fn a_peer_runs_terminal_reads_as_its_owner_decided_it() {
        for (action, payload, want) in [
            ("run.error", serde_json::json!({"result_class": "error", "stop_reason": "SIGTERM"}), (RunStatus::Abandoned, Some(AbandonReason::Aborted))),
            ("run.error", serde_json::json!({"result_class": "error"}), (RunStatus::Error, None)),
            ("run.complete", serde_json::json!({"result_class": "ok", "status": "Degraded"}), (RunStatus::Degraded, None)),
            ("run.complete", serde_json::json!({"result_class": "ok", "status": "Clean"}), (RunStatus::Complete, None)),
        ] {
            let _g = CrewGuard::new();
            let flows = TempDir::new().unwrap();
            let run_rec = |action: &str, payload: serde_json::Value| {
                serde_json::json!({
                    "ts": darkmux_flow::ts_utc_now(),
                    "level": "info",
                    "category": "work",
                    "stage": "dispatch",
                    "action": action,
                    "handle": "review",
                    "session_id": "review-on-the-hub.run",
                    "mission_id": "review-on-the-hub",
                    "machine_id": "m1-max-32gb-studio",
                    "machine_uid": "PEER-UID-1",
                    "payload": payload,
                })
            };
            let fleet = vec![run_rec("run.start", serde_json::json!({})), run_rec(action, payload.clone())];
            let runs = build_runs(flows.path(), None, &fleet);
            let row = runs.iter().find(|r| r.id == "review-on-the-hub").unwrap();
            assert_eq!((row.status, row.abandoned_reason), want, "{action} {payload}");
        }
    }

    /// Why: #3089.
    #[test]
    #[serial_test::serial]
    fn a_peer_mission_abort_outranks_a_later_run_terminal() {
        for (late, outcome) in [("run.complete", "Clean"), ("run.error", "")] {
            let _g = CrewGuard::new();
            let flows = TempDir::new().unwrap();
            let rec = |action: &str| {
                let mut v = serde_json::json!({
                    "ts": darkmux_flow::ts_utc_now(),
                    "action": action,
                    "source": "mission_lifecycle",
                    "session_id": "mission-abort-first",
                    "mission_id": "abort-first",
                    "machine_id": "m1-max-32gb-studio",
                });
                if !outcome.is_empty() {
                    v["outcome"] = serde_json::json!(outcome);
                }
                v
            };
            let fleet = vec![
                peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
                rec("mission.abort"),
                rec(late),
            ];
            let runs = build_runs(flows.path(), None, &fleet);
            let row = runs.iter().find(|r| r.id == "abort-first").unwrap();
            assert_eq!(row.status, RunStatus::Abandoned, "abort then {late} must stay Abandoned");
            assert_eq!(row.abandoned_reason, Some(AbandonReason::Aborted), "abort then {late}");
            assert!(row.completed_ts.is_none(), "abort then {late} carries no completion stamp");
        }
    }

    /// Why: #3089.
    #[test]
    #[serial_test::serial]
    fn a_peer_mission_abort_outranks_an_earlier_terminal() {
        for (early, outcome) in [("run.complete", "Clean"), ("run.error", ""), ("mission.close", "")] {
            let _g = CrewGuard::new();
            let flows = TempDir::new().unwrap();
            let rec = |action: &str| {
                let mut v = serde_json::json!({
                    "ts": darkmux_flow::ts_utc_now(),
                    "action": action,
                    "source": "mission_lifecycle",
                    "session_id": "mission-abort-last",
                    "mission_id": "abort-last",
                    "machine_id": "m1-max-32gb-studio",
                });
                if !outcome.is_empty() && action == early {
                    v["outcome"] = serde_json::json!(outcome);
                }
                v
            };
            let fleet = vec![
                peer_record("dispatch.start", &darkmux_flow::ts_utc_now()),
                rec(early),
                rec("mission.abort"),
            ];
            let runs = build_runs(flows.path(), None, &fleet);
            let row = runs.iter().find(|r| r.id == "abort-last").unwrap();
            assert_eq!(row.status, RunStatus::Abandoned, "{early} then abort must read Abandoned");
            assert_eq!(row.abandoned_reason, Some(AbandonReason::Aborted), "{early} then abort");
            assert!(row.completed_ts.is_none(), "{early} then abort carries no completion stamp");
        }
    }

    /// Arrival order is not time order: the fleet stream and the day files interleave.
    #[test]
    #[serial_test::serial]
    fn a_flow_mission_row_spans_its_earliest_to_its_latest_record_in_any_order() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let now = now_unix();
        let at = |secs_ago: u64| darkmux_flow::ts_utc_at(now.saturating_sub(secs_ago) as i64);
        let rec = |secs_ago: u64, action: &str| {
            serde_json::json!({ "ts": at(secs_ago), "action": action, "session_id": "span-session", "mission_id": "span-mission", "handle": "coder" })
        };
        // Middle first, then the earliest, then the latest.
        write_day_file(
            flows.path(),
            &today(),
            &[rec(600, "dispatch.start"), rec(900, "dispatch.turn"), rec(300, "dispatch.turn")],
        );
        let runs = build_runs(flows.path(), None, &[]);
        let row = runs.iter().find(|r| r.id == "span-mission").unwrap_or_else(|| panic!("no row: {runs:?}"));
        assert_eq!(row.started_ts, parse_flow_ts(&at(900)), "started is the earliest record, not the first to arrive: {row:?}");
        assert_eq!(row.updated_ts, parse_flow_ts(&at(300)), "updated is the latest record, not the first to arrive: {row:?}");
    }

    /// It grows with the sessions a mission has, never with how many records it wrote.
    #[test]
    fn a_flow_mission_lists_each_session_once_and_no_empty_one() {
        let mut agg = FlowMissionAgg::default();
        for sid in ["s1", "s1", "", "s2", "s1", "", "s2"] {
            agg.fold_record(&serde_json::json!({ "ts": "2026-01-01T00:00:00Z", "action": "dispatch.turn", "session_id": sid, "mission_id": "m" }));
        }
        assert_eq!(agg.session_ids, ["s1", "s2"]);
    }

    /// Why: #1707.
    #[test]
    #[serial_test::serial]
    fn a_fleet_record_older_than_the_scan_window_never_enters_runs() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let fleet = vec![peer_record("dispatch.start", "2020-01-01T00:00:00Z")];
        let runs = build_runs(flows.path(), None, &fleet);
        assert!(
            !runs.iter().any(|r| r.id == "review-on-the-hub"),
            "a fleet record far outside RUNS_FLOW_SCAN_WINDOW_DAYS must not build a row"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_record_present_in_both_sinks_is_counted_once() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        // The same record in the local day file and the fleet stream, as this machine's own work is.
        let rec = peer_record("dispatch.start", &darkmux_flow::ts_utc_now());
        write_day_file(flows.path(), &today(), std::slice::from_ref(&rec));
        let idx = build_flow_session_index(flows.path(), std::slice::from_ref(&rec), RUNS_FLOW_SCAN_WINDOW_DAYS, &PeerClocks::default());
        let agg = idx.get("peer-session-1").expect("session present");
        assert!(agg.has_start);
        let runs = build_runs(flows.path(), None, std::slice::from_ref(&rec));
        assert_eq!(
            runs.iter().filter(|r| r.id == "review-on-the-hub").count(),
            1,
            "a record in both sinks must not produce two runs"
        );
    }

    // The run-state matrix at the `/runs` boundary: every row of every kind carries a sort key.
    // Why: #2812, #2813.

    /// `runActivity`'s twin, with JavaScript falsiness: `Some(0)` sorts like none. Why: #2812.
    fn activity_key(r: &Run) -> u64 {
        // `.flatten()`, not `.or()`: an `.or()` chain would accept `Some(0)`.
        for ts in [r.updated_ts, r.completed_ts, r.started_ts].into_iter().flatten() {
            if ts != 0 {
                return ts;
            }
        }
        0
    }

    /// Exhaustive, no wildcard: a new variant fails the build. Kept in sync with `REACHABLE` and
    /// `REACHABLE_UNTRACKED` in `ui/src/lib/runMatrix.ts`.
    fn tracked_cell_is_reachable(kind: RunKind, status: RunStatus) -> bool {
        match (kind, status) {
            (RunKind::Mission | RunKind::Dispatch, RunStatus::Planned) => true,
            (RunKind::Mission | RunKind::Dispatch, RunStatus::Running) => true,
            (RunKind::Mission | RunKind::Dispatch, RunStatus::Complete) => true,
            // A degraded dispatch row comes only from an envelope written before 5.0.
            (RunKind::Mission | RunKind::Dispatch, RunStatus::Degraded) => true,
            (RunKind::Mission | RunKind::Dispatch, RunStatus::Error) => true,
            (RunKind::Mission | RunKind::Dispatch, RunStatus::Abandoned) => true,
            (RunKind::Mission | RunKind::Dispatch, RunStatus::Unparseable) => true,
            // No Planned (the run directory exists because it dispatched) and no Unparseable (no envelope).
            (RunKind::Lab, RunStatus::Planned) => false,
            (RunKind::Lab, RunStatus::Running) => true,
            (RunKind::Lab, RunStatus::Complete) => true,
            // A lab run has no mission envelope; its manifest says ok or not.
            (RunKind::Lab, RunStatus::Degraded) => false,
            (RunKind::Lab, RunStatus::Error) => true,
            (RunKind::Lab, RunStatus::Abandoned) => true,
            (RunKind::Lab, RunStatus::Unparseable) => false,
            // (F2) A lab run's manifest names its escalation; no mission
            // envelope or flow terminal carries one today.
            (RunKind::Lab, RunStatus::Escalated) => true,
            (RunKind::Mission | RunKind::Dispatch, RunStatus::Escalated) => false,
        }
    }

    /// `ghost_runs` makes only Dispatch and `flow_mission_to_run` only Mission; no untracked lab row.
    fn untracked_cell_is_reachable(kind: RunKind, status: RunStatus) -> bool {
        match (kind, status) {
            // `ending_of` yields Complete, Error and Abandoned; the staleness gate Running or Abandoned.
            (RunKind::Dispatch, RunStatus::Running) => true,
            (RunKind::Dispatch, RunStatus::Complete) => true,
            (RunKind::Dispatch, RunStatus::Error) => true,
            (RunKind::Dispatch, RunStatus::Abandoned) => true,
            (
                RunKind::Dispatch,
                RunStatus::Planned | RunStatus::Degraded | RunStatus::Unparseable | RunStatus::Escalated,
            ) => false,
            // No envelope here, so no Error and no Unparseable.
            (RunKind::Mission, RunStatus::Running) => true,
            (RunKind::Mission, RunStatus::Complete) => true,
            (RunKind::Mission, RunStatus::Abandoned) => true,
            (
                RunKind::Mission,
                RunStatus::Planned
                | RunStatus::Degraded
                | RunStatus::Error
                | RunStatus::Unparseable
                | RunStatus::Escalated,
            ) => false,
            (RunKind::Lab, _) => false,
        }
    }

    const ALL_KINDS: [RunKind; 3] = [RunKind::Mission, RunKind::Dispatch, RunKind::Lab];
    const ALL_STATUSES: [RunStatus; 8] = [
        RunStatus::Planned,
        RunStatus::Running,
        RunStatus::Complete,
        RunStatus::Degraded,
        RunStatus::Error,
        RunStatus::Escalated,
        RunStatus::Abandoned,
        RunStatus::Unparseable,
    ];

    /// A silent change to either reachability function shows as a number.
    #[test]
    fn run_state_matrix_cell_count_is_pinned() {
        let tracked = ALL_KINDS
            .iter()
            .flat_map(|k| ALL_STATUSES.iter().map(move |s| (*k, *s)))
            .filter(|(k, s)| tracked_cell_is_reachable(*k, *s))
            .count();
        let untracked = ALL_KINDS
            .iter()
            .flat_map(|k| ALL_STATUSES.iter().map(move |s| (*k, *s)))
            .filter(|(k, s)| untracked_cell_is_reachable(*k, *s))
            .count();
        assert_eq!(tracked, 19, "tracked cells: mission 7 + dispatch 7 + lab 5");
        assert_eq!(untracked, 7, "untracked cells: ghost dispatch 4 + peer mission 3");
    }

    #[test]
    fn every_run_status_is_reachable_by_some_kind() {
        for status in ALL_STATUSES {
            let reachable = ALL_KINDS.iter().any(|k| {
                tracked_cell_is_reachable(*k, status) || untracked_cell_is_reachable(*k, status)
            });
            assert!(reachable, "{status:?} is on the wire but no /runs mapper produces it");
        }
    }


    /// The run directory a `coding-task` or `prompt` workload leaves: a lifecycle record only. Why: #2812.
    fn write_lifecycle_only_lab_run(
        lab_dir: &StdPath,
        dir: &str,
        status: &str,
        session_id: Option<&str>,
    ) {
        let run_dir = lab_dir.join(dir);
        std::fs::create_dir_all(&run_dir).unwrap();
        // A sandbox subdirectory: a directory's mtime must never be read as activity.
        std::fs::create_dir_all(run_dir.join("sandbox")).unwrap();
        let mut rec = serde_json::json!({
            "schema_version": "1.1",
            "run_id": dir,
            "kind": "lab",
            "workload": "long-agentic",
            "profile": "dogfood-compact",
            "started_at_ms": 1_700_000_000_000u64,
            "status": status,
        });
        if let Some(sid) = session_id {
            rec["session_id"] = serde_json::Value::String(sid.to_string());
        }
        std::fs::write(
            run_dir.join(darkmux_lab::lab::lifecycle::LIFECYCLE_FILE),
            serde_json::to_string(&rec).unwrap(),
        )
        .unwrap();
    }

    /// Artifacts idle on disk while the flow session says otherwise, as in a long `coding-task` run.
    /// Why: #2812.
    fn backdate_lab_run_artifacts(lab_dir: &StdPath, dir: &str) {
        let when = std::time::SystemTime::now()
            - std::time::Duration::from_millis(stale_after_ms() + 60_000);
        for entry in std::fs::read_dir(lab_dir.join(dir)).unwrap().flatten() {
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                let f = std::fs::File::options().write(true).open(entry.path()).unwrap();
                f.set_modified(when).unwrap();
            }
        }
    }

    /// Why: #2812.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_lifecycle_only_lab_run_has_a_non_zero_sort_key() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_lifecycle_only_lab_run(lab.path(), "long-agentic-dogfood-compact-1-1", "running", None);

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        let row = runs.iter().find(|r| r.kind == RunKind::Lab).expect("the lab row exists");
        assert_ne!(
            activity_key(row),
            0,
            "a lab run with no review-funnel artifact still has to be orderable — a zero key \
             puts it below every other row forever and RUNS_CAP hides it: {row:?}"
        );
        assert_ne!(
            row.updated_ts,
            Some(0),
            "`Some(0)` is not an improvement on `None`: it publishes 'last active at the Unix \
             epoch' as an affirmative claim and is falsy in the viewer's sort key anyway"
        );
        // Pins the `mtime_ms` half: `started_ts` also rescues the sort key, so `updated_ts` must sit
        // far ahead of it. Why: #2812.
        let updated = row.updated_ts.expect(
            "a lab run's newest-artifact time comes from READING its directory — a fixed list of \
             review-funnel filenames finds nothing in a coding-task run and leaves this absent",
        );
        let started = row.started_ts.expect("the fixture's lifecycle record declares a start");
        assert!(
            updated > started,
            "`updated_ts` ({updated}) must track the run's newest artifact, which this fixture \
             wrote just now — falling back to the recorded start ({started}) means the artifact \
             scan found nothing: {row:?}"
        );
    }

    /// Why: #2812.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_live_lifecycle_only_lab_run_reads_running_not_abandoned() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        let sid = "darkmux-coding-long-agentic-1789797003515";
        write_lifecycle_only_lab_run(lab.path(), "long-agentic-dogfood-compact-2-1", "running", Some(sid));
        // Hours in, so the artifact heuristic and the session evidence disagree.
        backdate_lab_run_artifacts(lab.path(), "long-agentic-dogfood-compact-2-1");
        // The real clock: `session_is_live` measures against it.
        let now = darkmux_flow::ts_utc_now();
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({"ts": now, "action": "dispatch.start", "session_id": sid, "handle": "coder"}),
                serde_json::json!({"ts": now, "action": "dispatch.tool", "session_id": sid, "handle": "coder"}),
            ],
        );

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        let row = runs.iter().find(|r| r.kind == RunKind::Lab).expect("the lab row exists");
        assert_eq!(
            row.status,
            RunStatus::Running,
            "a lab run whose own flow session is emitting RIGHT NOW is running — reading it as \
             abandoned is what made /runs return zero running rows with two dispatches in \
             flight: {row:?}"
        );
        assert_eq!(row.abandoned_reason, None, "a running row carries no abandonment reason");
        assert_ne!(activity_key(row), 0, "and it must still be orderable: {row:?}");
    }

    /// A lab run is running until its own record ends, verify included. Why: #3158.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_lab_run_verifying_after_its_dispatch_ended_reads_running() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        let sid = "darkmux-coding-pepper-grinder-verify-1";
        write_lifecycle_only_lab_run(lab.path(), "pepper-grinder-verify-1", "running", Some(sid));
        // Hours in, as a real coding-task run is: its run directory has not
        // moved since it started.
        backdate_lab_run_artifacts(lab.path(), "pepper-grinder-verify-1");
        let now = darkmux_flow::ts_utc_now();
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({"ts": now, "action": "dispatch.start", "session_id": sid, "handle": "coder"}),
                serde_json::json!({"ts": now, "action": "dispatch.complete", "session_id": sid, "handle": "coder", "payload": {"result_class": "ok"}}),
            ],
        );
        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        let row = runs.iter().find(|r| r.kind == RunKind::Lab).expect("the lab row exists");
        assert_eq!(
            (row.status, row.abandoned_reason),
            (RunStatus::Running, None),
            "the dispatch ended, the run has not: it is verifying: {row:?}"
        );
    }

    /// A hard-killed run whose dispatch ended long ago is abandoned; the quiet clock runs from that end.
    /// Why: #3158.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_lab_run_whose_dispatch_ended_long_ago_with_no_ending_of_its_own_is_abandoned() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        let sid = "darkmux-coding-pepper-grinder-killed-1";
        write_lifecycle_only_lab_run(lab.path(), "pepper-grinder-killed-1", "running", Some(sid));
        backdate_lab_run_artifacts(lab.path(), "pepper-grinder-killed-1");
        // The dispatch ended a minute past the quiet budget ago, measured from
        // the real clock `build_runs` judges by.
        let ended_ago = stale_after_ms() / 1000 + 60;
        let at = |ago: u64| darkmux_flow::ts_utc_at(now_unix().saturating_sub(ago) as i64);
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({"ts": at(ended_ago + 600), "action": "dispatch.start", "session_id": sid, "handle": "coder"}),
                serde_json::json!({"ts": at(ended_ago), "action": "dispatch.complete", "session_id": sid, "handle": "coder"}),
            ],
        );
        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        let row = runs.iter().find(|r| r.kind == RunKind::Lab).expect("the lab row exists");
        assert_eq!((row.status, row.abandoned_reason), (RunStatus::Abandoned, Some(AbandonReason::NoTerminal)), "{row:?}");
    }

    /// Why: #1621, #2812.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_lifecycle_only_lab_run_whose_session_went_quiet_is_abandoned() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        let sid = "darkmux-coding-long-agentic-dead-1";
        write_lifecycle_only_lab_run(lab.path(), "long-agentic-dogfood-compact-3-1", "running", Some(sid));
        write_day_file(
            flows.path(),
            &today(),
            &[serde_json::json!({
                "ts": "2026-01-01T00:00:00Z",
                "action": "dispatch.start",
                "session_id": sid,
                "handle": "coder",
            })],
        );

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        let row = runs.iter().find(|r| r.kind == RunKind::Lab).expect("the lab row exists");
        assert_eq!(
            row.status,
            RunStatus::Abandoned,
            "a session that stopped emitting long ago is observed-dead, not live: {row:?}"
        );
        assert_ne!(
            activity_key(row),
            0,
            "an abandoned row is still a row the operator has to be able to FIND: {row:?}"
        );
    }

    /// A sweep, because the defect is a row class nobody built a fixture for. Why: #2812.
    #[test]
    #[serial_test::serial]
    fn build_runs_every_row_of_every_kind_is_orderable() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();

        // lab: the lifecycle-only shape, live and dead.
        write_lifecycle_only_lab_run(lab.path(), "lab-live-1", "running", Some("lab-live-sess"));
        write_lifecycle_only_lab_run(lab.path(), "lab-dead-1", "interrupted", None);
        // lab: the review-funnel shape, which has always been orderable —
        // present so a regression that broke IT would show up here too.
        write_lab_run_with_dispatch_session(lab.path(), "lab-funnel-1", "lab-funnel-sess");

        let now = darkmux_flow::ts_utc_now();
        write_day_file(
            flows.path(),
            &today(),
            &[
                serde_json::json!({"ts": now, "action": "dispatch.start", "session_id": "lab-live-sess", "handle": "coder"}),
                // an untracked ghost, still running
                serde_json::json!({"ts": now, "action": "dispatch.start", "session_id": "ghost-live", "handle": "reviewer"}),
                // an untracked ghost that completed
                serde_json::json!({"ts": "2026-07-24T09:00:00Z", "action": "dispatch.start", "session_id": "ghost-done", "handle": "reviewer"}),
                serde_json::json!({"ts": "2026-07-24T09:10:00Z", "action": "dispatch.complete", "session_id": "ghost-done", "handle": "reviewer"}),
                // a peer's mission this daemon does not own
                serde_json::json!({"ts": "2026-07-24T08:00:00Z", "action": "mission.start", "session_id": "peer-sess", "mission_id": "peer-mission-1", "machine_id": "studio"}),
                serde_json::json!({"ts": "2026-07-24T08:40:00Z", "action": "mission.close", "session_id": "peer-sess", "mission_id": "peer-mission-1", "machine_id": "studio"}),
            ],
        );

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        assert!(runs.len() >= 5, "the fixture must actually produce rows of several kinds: {runs:?}");
        for row in &runs {
            assert_ne!(
                activity_key(row),
                0,
                "every /runs row must carry something to sort on, whatever its kind or status \
                 — this is the assertion that would have caught #2812: {row:?}"
            );
        }
        // The fixture's own premise: it really does span kinds and
        // tracked-ness, so the sweep above is not vacuously scoped to one.
        assert!(runs.iter().any(|r| r.kind == RunKind::Lab), "fixture premise: a lab row: {runs:?}");
        assert!(
            runs.iter().any(|r| r.kind == RunKind::Dispatch),
            "fixture premise: a ghost dispatch row: {runs:?}"
        );
        assert!(runs.iter().any(|r| !r.tracked), "fixture premise: an untracked row: {runs:?}");
    }

    /// Why: #2812.
    #[test]
    #[serial_test::serial]
    fn build_runs_a_lab_row_carries_the_lifecycle_records_own_start() {
        let _g = CrewGuard::new();
        let flows = TempDir::new().unwrap();
        let lab = TempDir::new().unwrap();
        write_lifecycle_only_lab_run(lab.path(), "lab-start-1", "running", None);

        let runs = build_runs(flows.path(), Some(lab.path()), &[]);
        let row = runs.iter().find(|r| r.kind == RunKind::Lab).expect("the lab row exists");
        assert_eq!(
            row.started_ts,
            Some(1_700_000_000),
            "the fixture's lifecycle `started_at_ms` is 1_700_000_000_000 ms: {row:?}"
        );
    }

    /// The other half: a run recorded before the lifecycle record existed
    /// has no start to report, and must not have one invented for it.
    #[test]
    fn lab_summary_with_no_lifecycle_start_reports_no_start() {
        let summary = minimal_lab_summary("legacy/no-lifecycle", true, false);
        assert_eq!(summary.lifecycle_started_at_ms, None, "this test's own premise");
        let run = lab_summary_to_run(&summary, None, FIXTURE_NOW_MS, None);
        assert_eq!(run.started_ts, None, "no record, no claim");
    }


    /// Why: #3035.
    #[test]
    fn an_enum_value_from_a_newer_darkmux_reads_as_unknown() {
        fn read<T: serde::de::DeserializeOwned>() -> T {
            serde_json::from_str("\"from_the_future\"").unwrap()
        }
        assert_eq!(read::<AbandonReason>(), AbandonReason::Unknown);
    }
}
