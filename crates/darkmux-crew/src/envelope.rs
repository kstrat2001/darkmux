//! `MissionEnvelope`, the output contract every mission emits, and the one finalization every driver reuses.
//! Every mission reaches a terminal phase and mission status; finalization reads only `status`. Why: #1284, #1365.

use crate::lifecycle;
use crate::run_outcome::RunOutcome;
use crate::types::{MissionStatus, PhaseStatus};
use serde::{Deserialize, Serialize};

/// Semver of the envelope's data shape: an optional field or a `#[serde(other)]`-caught variant is minor, though a
/// new status renders `Unparseable` on older binaries (#1881). History: `CHANGELOG.md` and each bump's issue.
pub const MISSION_ENVELOPE_SCHEMA: &str = "1.6";

/// (#1881) `Unknown` is a `#[serde(other)]` catch-all; `runs.rs`'s `mission_run_status` maps it to `Unparseable`,
/// never to `Complete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MissionOutcomeStatus {
    Clean,
    Degraded,
    Degenerate,
    Error,
    /// (#1881) Read-only fallback; no writer constructs it.
    #[serde(other)]
    Unknown,
}

/// What a run's grow templates did: templates grown, copies minted, and templates zero because their producer
/// ended non-`Complete`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GrowthTally {
    pub copies_grown: usize,
    pub producers_total: usize,
    pub producers_errored: usize,
}

impl GrowthTally {
    /// Every producer errored and nothing grew; one producer erroring while others planned zero is a lost slice (#2658).
    pub fn planned_nothing_after_errors(&self) -> bool {
        self.producers_errored > 0
            && self.producers_errored == self.producers_total
            && self.copies_grown == 0
    }
}

/// The typed facts a run's status is decided from (see `partition_step_outcomes` in `mission_launch.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunTally {
    pub completed: usize,
    pub errored: usize,
    pub never_ran: usize,
    pub degraded: usize,
    pub growth: GrowthTally,
    /// The `outcome_from` task did not complete: a run that delivered nothing is not a success. Why: #3742.
    pub delivery_failed: bool,
    /// Never cleaner than `Degraded`, but any real `Error` still wins.
    pub wall_clock_bound: bool,
    /// Errored steps cut off by the bound's interrupt; counted only when the bound fired.
    pub interrupted: usize,
}

impl RunTally {
    pub fn bound_explains_every_error(&self) -> bool {
        self.wall_clock_bound && self.interrupted == self.errored
    }
}

impl MissionOutcomeStatus {
    /// The lowercase word every operator surface prints for this status (the
    /// same spelling the envelope serializes), so no surface re-derives it.
    pub fn word(self) -> &'static str {
        match self {
            MissionOutcomeStatus::Clean => "clean",
            MissionOutcomeStatus::Degraded => "degraded",
            MissionOutcomeStatus::Degenerate => "degenerate",
            MissionOutcomeStatus::Error => "error",
            MissionOutcomeStatus::Unknown => "unknown",
        }
    }

    /// The one place a gate-less generic run's status is decided; the exit code, `run list` and the runs board read it.
    /// Not `coder_phase.rs`'s `finalize_mission_if_complete`, which decides from phase outcomes.
    pub fn decide(t: &RunTally) -> Self {
        let lost = t.errored > 0 || t.never_ran > 0 || t.degraded > 0;
        // Under the bound, "nothing completed" is the interrupt's doing, but only when it explains every error.
        let nothing_completed = t.completed == 0 && t.errored > 0 && !t.bound_explains_every_error();
        let did_none_of_its_work = nothing_completed
            || t.delivery_failed
            || t.growth.planned_nothing_after_errors();
        if lost && did_none_of_its_work {
            MissionOutcomeStatus::Error
        } else if lost || t.wall_clock_bound {
            MissionOutcomeStatus::Degraded
        } else {
            MissionOutcomeStatus::Clean
        }
    }

    /// `Partial` collapses into `Degraded` (no fifth status). `Unknown` maps to `Unknown`, never `Degraded`, which
    /// consumers read as a pass. Why: #1877, #1881.
    pub fn from_outcome(outcome: &RunOutcome) -> Self {
        match outcome {
            RunOutcome::Complete => MissionOutcomeStatus::Clean,
            RunOutcome::Partial { .. } => MissionOutcomeStatus::Degraded,
            RunOutcome::Empty { .. } => MissionOutcomeStatus::Degenerate,
            RunOutcome::Unknown => MissionOutcomeStatus::Unknown,
        }
    }

    /// Clean/Degraded complete (a degraded run still posted real findings); Degenerate/Error abandon.
    pub fn phase_outcome(self) -> PhaseOutcomeKind {
        match self {
            MissionOutcomeStatus::Clean | MissionOutcomeStatus::Degraded => PhaseOutcomeKind::Complete,
            // (#1881) Unreachable in practice; a status this binary cannot interpret is never assumed complete.
            MissionOutcomeStatus::Degenerate | MissionOutcomeStatus::Error | MissionOutcomeStatus::Unknown => {
                PhaseOutcomeKind::Abandoned
            }
        }
    }

    /// Finalization always records some reason on the mission-close record, never a bare close.
    fn default_reason(self) -> &'static str {
        match self {
            MissionOutcomeStatus::Clean => "mission completed",
            MissionOutcomeStatus::Degraded => "mission completed (degraded)",
            MissionOutcomeStatus::Degenerate => "mission ended degenerate",
            MissionOutcomeStatus::Error => "mission errored",
            MissionOutcomeStatus::Unknown => "mission status unrecognized by this darkmux version",
        }
    }
}

/// (#2406) `Degraded` is not a lifecycle terminal: it drives `phase_complete` like `Complete`, and only the envelope
/// tells a clean phase from a mixed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PhaseOutcomeKind {
    Complete,
    Abandoned,
    /// (#2406) A mix of `Complete` and `Error`/`Abandoned` among the phase's steps.
    Degraded,
    /// (#2406) `#[serde(other)]` catch-all so one phase's unknown outcome does not fail the document; no writer builds it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseOutcome {
    pub phase_id: String,
    pub outcome: PhaseOutcomeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Field-for-field identical to each mission type's budget record, so a mapping is a plain struct copy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchBudgetRow {
    pub stage: String,
    pub max_tokens: u64,
    pub used_tokens: u64,
    pub exhausted: bool,
    pub skipped_calls: u32,
}

/// (#2310) `status` is not the whole exit-code rule: when a config names `outcome_from` and that task failed,
/// `mission_launch::launch` exits `1` regardless of `status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionEnvelope {
    pub mission_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    pub status: MissionOutcomeStatus,
    /// (#1877) The typed outcome `status` came from; `None` for drivers that set `status` directly, and 1.0 envelopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RunOutcome>,
    /// Recorded on the mission-close record; `None` falls back to [`MissionOutcomeStatus::default_reason`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Ordered, so a graph lens renders phases in declaration order.
    #[serde(default)]
    pub phases: Vec<PhaseOutcome>,
    /// Non-fatal findings the operator should read; empty on a clean run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatch_budgets: Vec<DispatchBudgetRow>,
    /// The mission type's own envelope maps into this. Always present on write, possibly `Null`.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub payload: serde_json::Value,
    /// (#2421) `None` only before finalization or in an older envelope; finalization always sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records_emitted: Option<crate::records_emitted::RecordsEmitted>,
    /// (#2678) Monotonic run wall-clock from entry to finalization; the timestamps give only whole seconds.
    /// `None` means not measured, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    /// The operator's stop that ended the run, from `darkmux_types::interrupt::stop_reason` (never the wall-clock bound),
    /// stamped on a non-clean ending so the run reads as aborted. `None`: no stop recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

impl MissionEnvelope {
    /// Every phase shares one run-level outcome; a mission whose phases diverge builds `phases` by hand.
    pub fn new(mission_id: impl Into<String>, status: MissionOutcomeStatus, phase_ids: &[&str]) -> Self {
        let phase_outcome_kind = status.phase_outcome();
        MissionEnvelope {
            mission_id: mission_id.into(),
            schema_version: Some(MISSION_ENVELOPE_SCHEMA.to_string()),
            status,
            outcome: None,
            reason: None,
            phases: phase_ids
                .iter()
                .map(|id| PhaseOutcome { phase_id: id.to_string(), outcome: phase_outcome_kind, reason: None })
                .collect(),
            warnings: Vec::new(),
            dispatch_budgets: Vec::new(),
            payload: serde_json::Value::Null,
            records_emitted: None,
            // (#2678) The launcher stamps it from its own `Instant` once the run has finished.
            wall_ms: None,
            stop_reason: None,
        }
    }

    /// (#1877) `status` is always [`MissionOutcomeStatus::from_outcome`] of `outcome`, so the two cannot disagree.
    pub fn from_outcome(mission_id: impl Into<String>, outcome: RunOutcome, phase_ids: &[&str]) -> Self {
        let status = MissionOutcomeStatus::from_outcome(&outcome);
        let mut envelope = MissionEnvelope::new(mission_id, status, phase_ids);
        envelope.outcome = Some(outcome);
        envelope
    }
}

/// (#1406, #1433) A finalize transition refusal: a benign idempotent no-op, or drift worth a loud, named warning.
/// Finalization is best-effort: a persistence failure degrades only the view, never the run.
#[derive(Debug, PartialEq, Eq)]
enum FinalizeRefusal {
    /// Already in the terminal state the outcome wanted: stay quiet.
    Benign,
    /// The #1406 shape: a state the declared outcome cannot reach. Warn, loud and named.
    Drift,
}

/// Benign only when the phase already sits in the matching terminal; a `Planned` phase asked to `Complete` is drift.
fn classify_phase_refusal(
    outcome: PhaseOutcomeKind,
    current: Option<PhaseStatus>,
) -> FinalizeRefusal {
    let already_terminal = matches!(
        (outcome, current),
        // (#2406) `Degraded` drives the same transition as `Complete`, so re-finalizing a `Complete` phase is benign.
        (PhaseOutcomeKind::Complete | PhaseOutcomeKind::Degraded, Some(PhaseStatus::Complete))
            | (PhaseOutcomeKind::Abandoned, Some(PhaseStatus::Abandoned))
    );
    if already_terminal {
        FinalizeRefusal::Benign
    } else {
        FinalizeRefusal::Drift
    }
}

/// Benign when already ended: [`follow_abort`] makes the envelope agree with an `Aborted` mission. Anything else, an
/// unreadable mission included, is drift (#1433).
fn classify_mission_close_refusal(current: Option<MissionStatus>) -> FinalizeRefusal {
    match current {
        Some(MissionStatus::Finalized | MissionStatus::Aborted) => FinalizeRefusal::Benign,
        _ => FinalizeRefusal::Drift,
    }
}

/// (#2426) Records with no `machine_uid` mean the host-sample join had nothing to join, which would otherwise read
/// as "sampler not running". Reached only when `total_records > 0`.
fn missing_machine_uid_warning(emitted: &crate::records_emitted::RecordsEmitted) -> Option<String> {
    if emitted.machine_uid.is_none() {
        Some("records carry no machine_uid; host samples not joined".to_string())
    } else {
        None
    }
}

pub fn finalize_mission(envelope: &MissionEnvelope) {
    finalize_mission_with_payload(envelope, None);
}

/// What `darkmux mission abort` recorded is how the run ended, whatever the launch had concluded by itself. Why: #3158.
fn follow_abort(envelope: &mut MissionEnvelope) {
    let stop = crate::step_stop::aborted(Some(&envelope.mission_id), None);
    if let Some(stop) = stop {
        follow_mission_abort(envelope, stop);
    }
    let mission_id = &envelope.mission_id;
    let cut = envelope.phases.iter_mut().filter(|p| phase_was_cut(mission_id, p, stop.is_some()));
    for phase in cut {
        abandon(phase, "the operator aborted it (`darkmux mission abort`)".to_string());
        if envelope.status == MissionOutcomeStatus::Clean {
            envelope.status = MissionOutcomeStatus::Degraded;
        }
    }
}

fn abandon(phase: &mut PhaseOutcome, reason: String) {
    phase.outcome = PhaseOutcomeKind::Abandoned;
    phase.reason = Some(reason);
}

fn follow_mission_abort(envelope: &mut MissionEnvelope, stop: &str) {
    envelope.stop_reason.get_or_insert_with(|| stop.to_string());
    read_as_error(envelope, format!("the operator aborted the mission (`{stop}`)"));
}

fn read_as_error(envelope: &mut MissionEnvelope, reason: String) {
    if envelope.status != MissionOutcomeStatus::Error {
        envelope.status = MissionOutcomeStatus::Error;
        envelope.outcome = None;
        envelope.reason = Some(reason);
    }
}

/// The operator's stop that ended the whole mission, not one phase of it. Why: #4045.
fn mission_stop(envelope: &MissionEnvelope) -> Option<&str> {
    envelope.stop_reason.as_deref().filter(|stop| *stop != crate::step_stop::PHASE_ABORT)
}

/// The mission and each phase the stop cut say so, as `darkmux mission abort` records them. Why: #4045.
fn follow_own_stop(envelope: &mut MissionEnvelope) {
    let Some(stop) = mission_stop(envelope).map(str::to_string) else { return };
    read_as_error(envelope, format!("the operator stopped the mission ({stop})"));
    let mission_id = &envelope.mission_id;
    for phase in envelope.phases.iter_mut().filter(|p| stop_cut_phase(mission_id, p)) {
        abandon(phase, format!("stopped by the operator ({stop})"));
    }
}

/// A phase whose every step ended by itself had ended before the stop, although the launch closes it only once the next
/// one starts. Why: #4045.
fn stop_cut_phase(mission_id: &str, phase: &PhaseOutcome) -> bool {
    let steps = lifecycle::load_steps_for_phase(mission_id, &phase.phase_id).unwrap_or_default();
    steps.iter().any(|s| s.stopped_by_operator() && s.stop_reason.as_deref() != Some(crate::step_stop::PHASE_ABORT))
}

/// An abort of the mission ends every phase that had not ended yet. Why: #3158.
fn phase_was_cut(mission_id: &str, phase: &PhaseOutcome, mission_aborted: bool) -> bool {
    let went_on = matches!(phase.outcome, PhaseOutcomeKind::Complete | PhaseOutcomeKind::Degraded);
    went_on && match crate::budget::status_at(&lifecycle::phase_path(mission_id, &phase.phase_id)).as_deref() {
        Some("abandoned") => true,
        Some("planned" | "running") => mission_aborted,
        _ => false,
    }
}

/// A non-clean ending while the operator stopped this process is that stop (the same decider `run.error` uses).
fn stamp_operator_stop(envelope: &mut MissionEnvelope) {
    if envelope.stop_reason.is_none() && envelope.status != MissionOutcomeStatus::Clean {
        envelope.stop_reason = darkmux_types::interrupt::stop_reason().map(str::to_string);
    }
}

fn end_run(envelope: &mut MissionEnvelope, close: impl FnOnce(&MissionEnvelope)) {
    follow_abort(envelope);
    stamp_operator_stop(envelope);
    follow_own_stop(envelope);
    close(envelope);
    // An abort that landed during the close refused it, so it is read once more. Why: #3158.
    follow_abort(envelope);
}

/// (#2301) The generic launcher promotes its last phase's last JSON-object output to the `mission close` payload;
/// a `None` payload is byte-identical to [`finalize_mission`]. Returns the envelope as saved.
pub fn finalize_mission_with_payload(envelope: &MissionEnvelope, payload: Option<serde_json::Value>) -> MissionEnvelope {
    // (#2421) Owned so `records_emitted` can be attached before the save; nothing else changes.
    let mut envelope = envelope.clone();
    end_run(&mut envelope, |ending| {
        drive_phases(ending);
        close_mission(ending, payload);
    });

    // (#2421) Always attached; an unloadable mission degrades to an all-zero block plus a named warning.
    let (records_emitted, records_emitted_warnings) = records_emitted_block(&envelope.mission_id);
    for reason in records_emitted_warnings {
        envelope.warnings.push(format!("records-emitted: {reason}"));
    }
    envelope.records_emitted = Some(records_emitted);

    let _ = lifecycle::save_envelope(&envelope.mission_id, &envelope);
    envelope
}

fn drive_phases(envelope: &MissionEnvelope) {
    for phase in &envelope.phases {
        let result = match phase.outcome {
            // (#2406) No third lifecycle terminal: the mix lives only in the envelope's `PhaseOutcome::outcome`.
            PhaseOutcomeKind::Complete | PhaseOutcomeKind::Degraded => lifecycle::phase_complete(&phase.phase_id),
            // (#2406) Unreachable in practice; an outcome this binary cannot interpret is never assumed complete.
            PhaseOutcomeKind::Abandoned | PhaseOutcomeKind::Unknown => lifecycle::phase_abandon(&phase.phase_id),
        };
        if let Err(e) = result {
            let current = lifecycle::load_phase_by_id(&phase.phase_id).map(|p| p.status).ok();
            if classify_phase_refusal(phase.outcome, current) == FinalizeRefusal::Drift {
                eprintln!(
                    "warning: mission `{}` finalize could not drive phase `{}` to {:?}: {e:#}; \
                     phase left as-is, reconcile with `darkmux mission finalize` / `darkmux mission abort` (#1463)",
                    envelope.mission_id, phase.phase_id, phase.outcome
                );
            }
        }
    }
}

fn mission_terminal(envelope: &MissionEnvelope) -> MissionStatus {
    if mission_stop(envelope).is_some() { MissionStatus::Aborted } else { MissionStatus::Finalized }
}

fn close_mission(envelope: &MissionEnvelope, payload: Option<serde_json::Value>) {
    let reason = envelope
        .reason
        .clone()
        .unwrap_or_else(|| envelope.status.default_reason().to_string());
    if let Err(e) = lifecycle::mission_terminal_with_reasoning_and_payload(
        &envelope.mission_id,
        mission_terminal(envelope),
        Some(&reason),
        payload,
    ) {
        // (#1433) Quiet only when already ended; a refusal otherwise leaves the envelope disagreeing with disk.
        let current = lifecycle::load_mission_by_id(&envelope.mission_id).map(|m| m.status).ok();
        if classify_mission_close_refusal(current) == FinalizeRefusal::Drift {
            eprintln!(
                "warning: mission `{}` finalize could not close it: {e:#}; mission left as-is, \
                 reconcile with `darkmux mission finalize` (#1463)",
                envelope.mission_id
            );
        }
    }
}

fn records_emitted_block(mission_id: &str) -> (crate::records_emitted::RecordsEmitted, Vec<String>) {
    let finalize_secs = crate::records_emitted::now_secs();
    let mut records_emitted_warnings: Vec<String> = Vec::new();
    let records_emitted = match lifecycle::load_mission_by_id(mission_id) {
        Ok(mission) => {
            let (emitted, day_files_searched) = crate::records_emitted::records_emitted_for_mission(
                mission_id,
                mission.created_ts,
                finalize_secs,
            );
            if emitted.total_records == 0 {
                records_emitted_warnings.push(format!(
                    "no flow records found for mission `{}` (searched day file(s): {})",
                    mission_id,
                    if day_files_searched.is_empty() {
                        "none".to_string()
                    } else {
                        day_files_searched.join(", ")
                    }
                ));
            } else if let Some(reason) = missing_machine_uid_warning(&emitted) {
                records_emitted_warnings.push(format!("mission `{}`'s {reason}", mission_id));
            }
            emitted
        }
        Err(e) => {
            records_emitted_warnings.push(format!(
                "could not resolve mission `{}`'s created_ts to scan day files for records-emitted: {e:#}",
                mission_id
            ));
            crate::records_emitted::RecordsEmitted::default()
        }
    };
    (records_emitted, records_emitted_warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Mission, MissionStatus, NodeStatus, Phase, PhaseStatus};


    fn tally(completed: usize, errored: usize, never_ran: usize, degraded: usize) -> RunTally {
        RunTally { completed, errored, never_ran, degraded, ..Default::default() }
    }

    #[test]
    fn decide_reads_every_typed_result_in_one_place() {
        use MissionOutcomeStatus::*;
        assert_eq!(MissionOutcomeStatus::decide(&tally(3, 0, 0, 0)), Clean);
        assert_eq!(MissionOutcomeStatus::decide(&tally(3, 0, 0, 1)), Degraded);
        assert_eq!(MissionOutcomeStatus::decide(&tally(2, 1, 0, 0)), Degraded);
        assert_eq!(MissionOutcomeStatus::decide(&tally(2, 0, 1, 0)), Degraded);
        assert_eq!(MissionOutcomeStatus::decide(&tally(0, 2, 0, 0)), Error);
    }

    #[test]
    fn decide_is_error_when_growth_planned_nothing_because_producers_errored() {
        let mut t = tally(8, 7, 0, 0);
        t.growth = GrowthTally { copies_grown: 0, producers_total: 7, producers_errored: 7 };
        assert_eq!(MissionOutcomeStatus::decide(&t), MissionOutcomeStatus::Error);
        t.growth = GrowthTally { copies_grown: 5, producers_total: 7, producers_errored: 2 };
        assert_eq!(MissionOutcomeStatus::decide(&t), MissionOutcomeStatus::Degraded);
        t = tally(8, 0, 0, 0);
        t.growth = GrowthTally { copies_grown: 0, producers_total: 3, producers_errored: 0 };
        assert_eq!(MissionOutcomeStatus::decide(&t), MissionOutcomeStatus::Clean);
    }

    #[test]
    fn decide_is_degraded_when_only_some_producers_errored_and_the_rest_planned_zero() {
        let mut t = tally(8, 1, 0, 0);
        t.growth = GrowthTally { copies_grown: 0, producers_total: 3, producers_errored: 1 };
        assert_eq!(MissionOutcomeStatus::decide(&t), MissionOutcomeStatus::Degraded);
    }

    #[test]
    fn decide_a_failed_delivery_is_error_and_the_wall_clock_bound_never_downgrades_an_error() {
        use MissionOutcomeStatus::*;
        let mut t = tally(5, 1, 0, 0);
        t.delivery_failed = true;
        assert_eq!(MissionOutcomeStatus::decide(&t), Error);
        t.wall_clock_bound = true;
        assert_eq!(MissionOutcomeStatus::decide(&t), Error, "the bound must not downgrade an Error");
        let mut bound = tally(3, 0, 0, 0);
        bound.wall_clock_bound = true;
        assert_eq!(MissionOutcomeStatus::decide(&bound), Degraded);
        let mut none = tally(0, 1, 0, 0);
        none.wall_clock_bound = true;
        none.interrupted = 1;
        assert_eq!(MissionOutcomeStatus::decide(&none), Degraded);
        let mut real = tally(0, 2, 0, 0);
        real.wall_clock_bound = true;
        real.interrupted = 1;
        assert_eq!(MissionOutcomeStatus::decide(&real), Error);
        none.growth = GrowthTally { copies_grown: 0, producers_total: 2, producers_errored: 2 };
        assert_eq!(MissionOutcomeStatus::decide(&none), Error);
    }


    #[test]
    fn phase_refusal_loud_on_planned_asked_to_complete() {
        assert_eq!(
            classify_phase_refusal(PhaseOutcomeKind::Complete, Some(PhaseStatus::Planned)),
            FinalizeRefusal::Drift
        );
    }

    #[test]
    fn phase_refusal_quiet_when_already_in_the_target_terminal_state() {
        assert_eq!(
            classify_phase_refusal(PhaseOutcomeKind::Complete, Some(PhaseStatus::Complete)),
            FinalizeRefusal::Benign
        );
        assert_eq!(
            classify_phase_refusal(PhaseOutcomeKind::Abandoned, Some(PhaseStatus::Abandoned)),
            FinalizeRefusal::Benign
        );
    }

    #[test]
    fn phase_refusal_quiet_for_degraded_against_a_persisted_complete_phase() {
        assert_eq!(
            classify_phase_refusal(PhaseOutcomeKind::Degraded, Some(PhaseStatus::Complete)),
            FinalizeRefusal::Benign
        );
    }

    #[test]
    fn phase_refusal_loud_on_cross_terminal_mismatch_and_unknown() {
        assert_eq!(
            classify_phase_refusal(PhaseOutcomeKind::Complete, Some(PhaseStatus::Abandoned)),
            FinalizeRefusal::Drift
        );
        assert_eq!(
            classify_phase_refusal(PhaseOutcomeKind::Abandoned, None),
            FinalizeRefusal::Drift
        );
    }

    #[test]
    fn mission_close_refusal_quiet_only_when_already_closed() {
        assert_eq!(
            classify_mission_close_refusal(Some(MissionStatus::Finalized)),
            FinalizeRefusal::Benign
        );
        assert_eq!(
            classify_mission_close_refusal(Some(MissionStatus::Active)),
            FinalizeRefusal::Drift
        );
        assert_eq!(
            classify_mission_close_refusal(Some(MissionStatus::Aborted)),
            FinalizeRefusal::Benign
        );
        assert_eq!(classify_mission_close_refusal(None), FinalizeRefusal::Drift);
    }

    /// (#2697) An alias over the one isolation guard; callers hold `#[serial_test::serial]`.
    type CrewGuard = darkmux_types::test_isolation::IsolatedState;

    /// `lifecycle::save_json` is private to that module, so fixtures are written directly.
    fn write_json<T: Serialize>(path: &std::path::Path, value: &T) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
    }

    fn seed_mission(id: &str) -> Mission {
        let m = Mission {
            id: id.to_string(),
            description: "test mission".to_string(),
            status: MissionStatus::Active,
            phase_ids: vec!["p1".to_string(), "p2".to_string()],
            created_ts: 1_700_000_000,
            started_ts: Some(1_700_000_000),
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        };
        write_json(&lifecycle::mission_path(id), &m);
        m
    }

    fn seed_phase(mission_id: &str, phase_id: &str) -> Phase {
        let p = Phase {
            id: phase_id.to_string(),
            mission_id: mission_id.to_string(),
            description: "test phase".to_string(),
            display_name: None,
            status: PhaseStatus::Running,
            created_ts: 1_700_000_000,
            started_ts: Some(1_700_000_000),
            completed_ts: None,
            abandoned_ts: None,
            task_ids: Vec::new(),
        };
        write_json(&lifecycle::phase_path(mission_id, phase_id), &p);
        p
    }

    fn phase_status(mission_id: &str, phase_id: &str) -> PhaseStatus {
        let text = std::fs::read_to_string(lifecycle::phase_path(mission_id, phase_id)).unwrap();
        serde_json::from_str::<Phase>(&text).unwrap().status
    }

    fn mission_status(mission_id: &str) -> MissionStatus {
        let text = std::fs::read_to_string(lifecycle::mission_path(mission_id)).unwrap();
        serde_json::from_str::<Mission>(&text).unwrap().status
    }

    #[serial_test::serial]
    #[test]
    fn an_envelope_finalized_after_an_operator_stop_names_the_stop() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let _g = CrewGuard::new();
        darkmux_types::interrupt::reset_for_test();
        let stop_of = |id: &str, status| {
            seed_mission(id);
            finalize_mission(&MissionEnvelope::new(id, status, &[]));
            lifecycle::load_envelope(id).unwrap().unwrap().stop_reason
        };
        let before = stop_of("m-before", MissionOutcomeStatus::Error);
        darkmux_types::interrupt::simulate_sigterm_for_test();
        let error = stop_of("m-error", MissionOutcomeStatus::Error);
        let degraded = stop_of("m-degraded", MissionOutcomeStatus::Degraded);
        let clean = stop_of("m-clean", MissionOutcomeStatus::Clean);
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::mark_bound_exceeded();
        let bound = stop_of("m-bound", MissionOutcomeStatus::Degraded);
        darkmux_types::interrupt::reset_for_test();
        assert_eq!(before, None, "nothing stopped the process yet");
        assert_eq!(error.as_deref(), Some("SIGTERM"));
        assert_eq!(degraded.as_deref(), Some("SIGTERM"), "a crew-of-one dispatch the stop cut short (a non-zero exit) is Degraded");
        assert_eq!(clean, None, "a clean end is never a stop");
        assert_eq!(bound, None, "the run's own bound is not the operator's stop");
    }

    /// Why: #3158.
    #[serial_test::serial]
    #[test]
    fn an_abort_the_launch_never_noticed_still_decides_the_envelope() {
        let _g = CrewGuard::new();
        seed_mission("m1");
        seed_phase("m1", "p1");
        seed_phase("m1", "p2");
        lifecycle::phase_complete("p1").unwrap();
        let _its_phases_are_still_open = lifecycle::mission_abort_begin("m1").unwrap();
        let saved = finalize_mission_with_payload(&MissionEnvelope::new("m1", MissionOutcomeStatus::Clean, &["p1", "p2"]), None);
        assert_eq!(phase_status("m1", "p2"), PhaseStatus::Abandoned, "an open phase of an aborted mission is not completed");
        assert_eq!((saved.status, saved.stop_reason.as_deref()), (MissionOutcomeStatus::Error, Some("darkmux mission abort")));
        assert!(saved.reason.unwrap().contains("the operator aborted the mission"));
        let outcomes: Vec<_> = saved.phases.iter().map(|p| p.outcome).collect();
        assert_eq!(outcomes, [PhaseOutcomeKind::Complete, PhaseOutcomeKind::Abandoned], "each as its phase file says");
        assert_eq!(lifecycle::load_envelope("m1").unwrap().unwrap().status, MissionOutcomeStatus::Error);
        assert_eq!(mission_status("m1"), MissionStatus::Aborted);

        let mut errored = MissionEnvelope::new("m1", MissionOutcomeStatus::Error, &[]);
        errored.reason = Some("its own reason".into());
        let saved = finalize_mission_with_payload(&errored, None);
        assert_eq!((saved.reason.as_deref(), saved.stop_reason.as_deref()), (Some("its own reason"), Some("darkmux mission abort")));
    }

    fn seed_phase_with_step(mission_id: &str, phase_id: &str, steps: &[(NodeStatus, Option<&str>)]) {
        seed_phase(mission_id, phase_id);
        for (i, (status, stop)) in steps.iter().enumerate() {
            let mut step: crate::types::Step = serde_json::from_value(serde_json::json!({
                "id": format!("{phase_id}-s{i}"), "task_id": "t", "kind": "procedural.shell", "status": "planned"
            }))
            .unwrap();
            (step.status, step.stop_reason) = (*status, stop.map(str::to_string));
            lifecycle::save_step(mission_id, phase_id, &step).unwrap();
        }
    }

    fn outcome(phase_id: &str, outcome: PhaseOutcomeKind) -> PhaseOutcome {
        PhaseOutcome { phase_id: phase_id.to_string(), outcome, reason: Some("its own".to_string()) }
    }

    /// Why: #4045.
    #[serial_test::serial]
    #[test]
    fn a_signal_aborts_the_mission_and_abandons_only_the_phases_it_stopped() {
        use NodeStatus::{Abandoned, Complete, Error};
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let _g = CrewGuard::new();
        darkmux_types::interrupt::reset_for_test();
        seed_mission("m1");
        seed_phase_with_step("m1", "done", &[(Complete, None)]);
        seed_phase_with_step("m1", "mixed", &[(Complete, None), (Error, None)]);
        seed_phase_with_step("m1", "cut", &[(Complete, None), (Abandoned, Some("SIGINT"))]);
        seed_phase_with_step("m1", "other", &[(Complete, None), (Abandoned, Some(crate::step_stop::PHASE_ABORT))]);
        seed_phase("m1", "unlisted");
        darkmux_types::interrupt::simulate_sigint_for_test();
        let mut envelope = MissionEnvelope::new("m1", MissionOutcomeStatus::Error, &[]);
        envelope.phases = vec![
            outcome("done", PhaseOutcomeKind::Complete),
            outcome("mixed", PhaseOutcomeKind::Degraded),
            outcome("cut", PhaseOutcomeKind::Degraded),
            outcome("other", PhaseOutcomeKind::Degraded),
        ];
        let saved = finalize_mission_with_payload(&envelope, None);
        darkmux_types::interrupt::reset_for_test();

        assert_eq!(mission_status("m1"), MissionStatus::Aborted);
        let on_disk = ["done", "mixed", "cut", "other", "unlisted"].map(|p| phase_status("m1", p));
        let (kept, ended) = (PhaseStatus::Complete, PhaseStatus::Abandoned);
        assert_eq!(on_disk, [kept, kept, ended, kept, ended]);
        let outcomes: Vec<_> = saved.phases.iter().map(|p| (p.outcome, p.reason.as_deref().unwrap())).collect();
        let own = |outcome| (outcome, "its own");
        let cut = (PhaseOutcomeKind::Abandoned, "stopped by the operator (SIGINT)");
        assert_eq!(outcomes, [own(PhaseOutcomeKind::Complete), own(PhaseOutcomeKind::Degraded), cut, own(PhaseOutcomeKind::Degraded)]);
    }

    /// Why: #4045.
    #[serial_test::serial]
    #[test]
    fn only_a_stop_of_the_whole_run_aborts_the_mission() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let _g = CrewGuard::new();
        let end = |id: &str, status, stop: Option<&str>| {
            seed_mission(id);
            let envelope = MissionEnvelope { stop_reason: stop.map(str::to_string), ..MissionEnvelope::new(id, status, &[]) };
            let saved = finalize_mission_with_payload(&envelope, None);
            (mission_status(id), saved.status, saved.reason)
        };
        use MissionOutcomeStatus::{Clean, Degraded, Error};
        darkmux_types::interrupt::reset_for_test();
        assert_eq!(end("m-phase", Error, Some(crate::step_stop::PHASE_ABORT)), (MissionStatus::Finalized, Error, None));
        darkmux_types::interrupt::simulate_sighup_for_test();
        assert_eq!(end("m-clean", Clean, None), (MissionStatus::Finalized, Clean, None), "it had finished before the signal");
        let stopped = Some("the operator stopped the mission (SIGHUP)".to_string());
        assert_eq!(end("m-degraded", Degraded, None), (MissionStatus::Aborted, Error, stopped));
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::mark_bound_exceeded();
        assert_eq!(end("m-bound", Degraded, None), (MissionStatus::Finalized, Degraded, None), "a time limit is no signal");
        darkmux_types::interrupt::reset_for_test();
    }

    /// Why: #3158.
    #[serial_test::serial]
    #[test]
    fn an_abort_that_lands_while_the_run_closes_still_decides_the_envelope() {
        let _g = CrewGuard::new();
        seed_mission("m1");
        let mut envelope = MissionEnvelope::new("m1", MissionOutcomeStatus::Clean, &[]);
        end_run(&mut envelope, |closing| {
            assert_eq!(closing.status, MissionOutcomeStatus::Clean, "nothing had aborted it yet");
            lifecycle::mission_abort_begin("m1").unwrap().finish();
            close_mission(closing, None);
        });
        assert_eq!((envelope.status, envelope.stop_reason.as_deref()), (MissionOutcomeStatus::Error, Some("darkmux mission abort")));
        assert_eq!(mission_status("m1"), MissionStatus::Aborted, "the close does not overwrite the abort");
        let mut late = MissionEnvelope::new("m1", MissionOutcomeStatus::Clean, &[]);
        end_run(&mut late, |closing| assert_eq!(closing.status, MissionOutcomeStatus::Error, "the close records the abort"));
    }

    /// Why: #3158.
    #[serial_test::serial]
    #[test]
    fn an_aborted_phase_is_never_reported_complete_nor_its_run_clean() {
        let _g = CrewGuard::new();
        for (id, ran_to, reads) in [
            ("m-clean", MissionOutcomeStatus::Clean, MissionOutcomeStatus::Degraded),
            ("m-degraded", MissionOutcomeStatus::Degraded, MissionOutcomeStatus::Degraded),
        ] {
            seed_mission(id);
            for phase in ["p1", "p2"] {
                seed_phase(id, &format!("{id}-{phase}"));
            }
            let (p1, p2) = (format!("{id}-p1"), format!("{id}-p2"));
            lifecycle::phase_abort(&p1).unwrap();
            let saved = finalize_mission_with_payload(&MissionEnvelope::new(id, ran_to, &[&p1, &p2]), None);
            assert_eq!((saved.status, saved.stop_reason), (reads, None), "{id}");
            assert_eq!(saved.phases[0].outcome, PhaseOutcomeKind::Abandoned);
            assert!(saved.phases[0].reason.as_deref().unwrap().contains("aborted"));
            assert_eq!(saved.phases[1].outcome, PhaseOutcomeKind::Complete);
            assert_eq!((phase_status(id, &p1), mission_status(id)), (PhaseStatus::Abandoned, MissionStatus::Finalized));
        }
    }

    #[serial_test::serial]
    #[test]
    fn clean_status_completes_phases_and_closes_mission() {
        let _g = CrewGuard::new();
        seed_mission("m1");
        seed_phase("m1", "p1");
        seed_phase("m1", "p2");

        let envelope = MissionEnvelope::new("m1", MissionOutcomeStatus::Clean, &["p1", "p2"]);
        finalize_mission(&envelope);

        assert_eq!(phase_status("m1", "p1"), PhaseStatus::Complete);
        assert_eq!(phase_status("m1", "p2"), PhaseStatus::Complete);
        assert_eq!(mission_status("m1"), MissionStatus::Finalized);
    }

    #[serial_test::serial]
    #[test]
    fn degraded_status_completes_phases_same_as_clean() {
        let _g = CrewGuard::new();
        seed_mission("m2");
        seed_phase("m2", "p1");
        seed_phase("m2", "p2");

        let mut envelope = MissionEnvelope::new("m2", MissionOutcomeStatus::Degraded, &["p1", "p2"]);
        envelope.warnings = vec!["remote probe seat failed after bounded retries".to_string()];
        finalize_mission(&envelope);

        assert_eq!(phase_status("m2", "p1"), PhaseStatus::Complete);
        assert_eq!(phase_status("m2", "p2"), PhaseStatus::Complete);
        assert_eq!(mission_status("m2"), MissionStatus::Finalized);
    }

    #[serial_test::serial]
    #[test]
    fn degenerate_status_abandons_phases_and_closes_mission() {
        let _g = CrewGuard::new();
        seed_mission("m3");
        seed_phase("m3", "p1");
        seed_phase("m3", "p2");

        let mut envelope = MissionEnvelope::new("m3", MissionOutcomeStatus::Degenerate, &["p1", "p2"]);
        envelope.reason = Some("no bundles produced from the diff".to_string());
        finalize_mission(&envelope);

        assert_eq!(phase_status("m3", "p1"), PhaseStatus::Abandoned);
        assert_eq!(phase_status("m3", "p2"), PhaseStatus::Abandoned);
        assert_eq!(mission_status("m3"), MissionStatus::Finalized);
    }

    #[serial_test::serial]
    #[test]
    fn error_status_abandons_phases_and_closes_mission() {
        let _g = CrewGuard::new();
        seed_mission("m4");
        seed_phase("m4", "p1");
        seed_phase("m4", "p2");

        let mut envelope = MissionEnvelope::new("m4", MissionOutcomeStatus::Error, &["p1", "p2"]);
        envelope.reason = Some("review errored: probe dispatch failed".to_string());
        finalize_mission(&envelope);

        assert_eq!(phase_status("m4", "p1"), PhaseStatus::Abandoned);
        assert_eq!(phase_status("m4", "p2"), PhaseStatus::Abandoned);
        assert_eq!(mission_status("m4"), MissionStatus::Finalized);
    }

    #[serial_test::serial]
    #[test]
    fn payload_round_trips_a_mission_type_specific_shape() {
        let envelope = MissionEnvelope {
            payload: serde_json::json!({"confirmed": 3, "needs_check": 1}),
            ..MissionEnvelope::new("m5", MissionOutcomeStatus::Clean, &[])
        };
        let json = serde_json::to_string(&envelope).unwrap();
        let back: MissionEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.payload["confirmed"], serde_json::json!(3));
        assert_eq!(back.payload["needs_check"], serde_json::json!(1));
    }

    #[serial_test::serial]
    #[test]
    fn finalize_mission_persists_envelope_json_beside_mission_json() {
        let _g = CrewGuard::new();
        seed_mission("m6");
        seed_phase("m6", "p1");

        let mut envelope = MissionEnvelope::new("m6", MissionOutcomeStatus::Degraded, &["p1"]);
        envelope.warnings = vec!["remote probe token budget exhausted".to_string()];
        envelope.payload = serde_json::json!({"confirmed": 2});
        finalize_mission(&envelope);

        let path = lifecycle::envelope_path("m6");
        assert_eq!(path, lifecycle::mission_path("m6").parent().unwrap().join("envelope.json"));
        let persisted = lifecycle::load_envelope("m6")
            .expect("load_envelope must succeed")
            .expect("an envelope.json must exist after finalize_mission");
        assert_eq!(persisted.mission_id, "m6");
        assert_eq!(persisted.status, MissionOutcomeStatus::Degraded);
        // Finalize adds a records-emitted warning when records carry no machine_uid, as on a host whose platform has none.
        let mut expected = vec!["remote probe token budget exhausted".to_string()];
        if darkmux_hardware::machine_uid().is_none() {
            expected.push(
                "records-emitted: mission `m6`'s records carry no machine_uid; host samples not joined"
                    .to_string(),
            );
        }
        assert_eq!(persisted.warnings, expected);
        assert_eq!(persisted.payload["confirmed"], serde_json::json!(2));
    }

    #[serial_test::serial]
    #[test]
    fn finalize_mission_drives_a_degraded_phase_to_complete_on_disk() {
        let _g = CrewGuard::new();
        seed_mission("m6d");
        seed_phase("m6d", "p1");

        let envelope = MissionEnvelope {
            phases: vec![PhaseOutcome {
                phase_id: "p1".to_string(),
                outcome: PhaseOutcomeKind::Degraded,
                reason: Some("11 of 12 step(s) completed, 1 errored, 0 abandoned".to_string()),
            }],
            ..MissionEnvelope::new("m6d", MissionOutcomeStatus::Degraded, &[])
        };
        finalize_mission(&envelope);

        let phase = lifecycle::load_phase_by_id("p1").expect("phase p1 must load");
        assert_eq!(
            phase.status,
            PhaseStatus::Complete,
            "a Degraded phase outcome drives the SAME lifecycle terminal a Complete one does"
        );
        let persisted = lifecycle::load_envelope("m6d").unwrap().expect("envelope.json persisted");
        assert_eq!(persisted.phases[0].outcome, PhaseOutcomeKind::Degraded, "the envelope itself still says Degraded");
    }

    #[serial_test::serial]
    #[test]
    fn load_envelope_returns_none_when_no_envelope_json_exists_yet() {
        let _g = CrewGuard::new();
        seed_mission("m7");
        assert!(lifecycle::load_envelope("m7").unwrap().is_none());
    }


    #[test]
    fn from_outcome_maps_all_three_run_outcome_variants() {
        assert_eq!(MissionOutcomeStatus::from_outcome(&RunOutcome::Complete), MissionOutcomeStatus::Clean);
        assert_eq!(
            MissionOutcomeStatus::from_outcome(&RunOutcome::Partial { reasons: vec!["x".to_string()] }),
            MissionOutcomeStatus::Degraded
        );
        assert_eq!(
            MissionOutcomeStatus::from_outcome(&RunOutcome::Empty { reason: "y".to_string() }),
            MissionOutcomeStatus::Degenerate
        );
    }

    #[test]
    fn from_outcome_maps_unknown_to_unknown_not_degraded() {
        assert_eq!(MissionOutcomeStatus::from_outcome(&RunOutcome::Unknown), MissionOutcomeStatus::Unknown);
        assert_eq!(
            MissionOutcomeStatus::from_outcome(&RunOutcome::Unknown).phase_outcome(),
            PhaseOutcomeKind::Abandoned
        );
    }

    #[test]
    fn mission_envelope_from_outcome_never_lets_status_disagree_with_outcome() {
        let reasons = vec!["3 of 12 flags went unjudged on the `judge-pass1` stage".to_string()];
        let envelope =
            MissionEnvelope::from_outcome("m-partial", RunOutcome::Partial { reasons: reasons.clone() }, &["p1"]);
        assert_eq!(envelope.status, MissionOutcomeStatus::Degraded);
        assert_eq!(envelope.outcome, Some(RunOutcome::Partial { reasons: reasons.clone() }));
        assert_eq!(
            match &envelope.outcome {
                Some(RunOutcome::Partial { reasons }) => reasons.clone(),
                other => panic!("expected Partial, got {other:?}"),
            },
            reasons
        );
        assert_eq!(envelope.phases[0].outcome, PhaseOutcomeKind::Complete);
    }

    #[test]
    fn mission_envelope_new_leaves_outcome_none() {
        let envelope = MissionEnvelope::new("m-plain", MissionOutcomeStatus::Clean, &[]);
        assert!(envelope.outcome.is_none());
    }

    #[test]
    fn older_envelope_json_without_the_outcome_field_deserializes_with_a_sensible_default() {
        // A hand-written 1.0-era envelope.json with no `outcome` key.
        let old_json = r#"{
            "mission_id": "m-old",
            "schema_version": "1.0",
            "status": "degraded",
            "reason": "remote judge token budget exhausted",
            "phases": [],
            "warnings": ["remote judge token budget exhausted"],
            "dispatch_budgets": [{"stage": "judge-pass1", "max_tokens": 10, "used_tokens": 12, "exhausted": true, "skipped_calls": 0}]
        }"#;
        let envelope: MissionEnvelope =
            serde_json::from_str(old_json).expect("a pre-#1877 envelope must still deserialize");
        assert_eq!(envelope.mission_id, "m-old");
        assert_eq!(envelope.status, MissionOutcomeStatus::Degraded);
        assert_eq!(envelope.warnings, vec!["remote judge token budget exhausted".to_string()]);
        assert_eq!(envelope.dispatch_budgets.len(), 1);
        assert!(envelope.outcome.is_none());
    }

    #[test]
    fn outcome_field_round_trips_through_json_when_present() {
        let envelope = MissionEnvelope::from_outcome(
            "m-rt",
            RunOutcome::Empty { reason: "no bundles produced from the diff".to_string() },
            &[],
        );
        let json = serde_json::to_string(&envelope).unwrap();
        assert!(json.contains(r#""outcome":{"state":"empty""#), "outcome must serialize under its own key: {json}");
        let back: MissionEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.outcome, envelope.outcome);
        assert_eq!(back.status, MissionOutcomeStatus::Degenerate);
    }

    #[serial_test::serial]
    #[test]
    fn finalize_mission_persists_the_outcome_field_alongside_status() {
        let _g = CrewGuard::new();
        seed_mission("m8");
        seed_phase("m8", "p1");

        let envelope = MissionEnvelope::from_outcome(
            "m8",
            RunOutcome::Partial { reasons: vec!["2 of 9 flags went unjudged".to_string()] },
            &["p1"],
        );
        finalize_mission(&envelope);

        let persisted = lifecycle::load_envelope("m8")
            .expect("load_envelope must succeed")
            .expect("an envelope.json must exist after finalize_mission");
        assert_eq!(persisted.status, MissionOutcomeStatus::Degraded);
        assert_eq!(
            persisted.outcome,
            Some(RunOutcome::Partial { reasons: vec!["2 of 9 flags went unjudged".to_string()] })
        );
    }

    #[test]
    fn an_unrecognized_outcome_variant_degrades_to_unknown_and_the_rest_of_the_document_still_parses() {
        let json = r#"{
            "mission_id": "m1",
            "schema_version": "1.2",
            "status": "degraded",
            "outcome": {"state": "throttled"},
            "phases": []
        }"#;
        let envelope: MissionEnvelope =
            serde_json::from_str(json).expect("an unrecognized RunOutcome variant must degrade, not fail the whole parse");
        assert_eq!(envelope.outcome, Some(RunOutcome::Unknown));
        assert_eq!(envelope.mission_id, "m1");
        assert_eq!(envelope.status, MissionOutcomeStatus::Degraded);
        assert!(envelope.phases.is_empty());
    }

    #[test]
    fn an_unrecognized_status_degrades_to_unknown_and_the_rest_of_the_document_still_parses() {
        let json = r#"{
            "mission_id": "m2",
            "schema_version": "1.2",
            "status": "throttled",
            "phases": []
        }"#;
        let envelope: MissionEnvelope =
            serde_json::from_str(json).expect("an unrecognized status value must degrade, not fail the whole parse");
        assert_eq!(envelope.status, MissionOutcomeStatus::Unknown);
        assert_eq!(envelope.mission_id, "m2");
    }


    #[test]
    fn phase_outcome_kind_degraded_round_trips_through_json() {
        assert_eq!(serde_json::to_string(&PhaseOutcomeKind::Degraded).unwrap(), "\"degraded\"");
        assert_eq!(
            serde_json::from_str::<PhaseOutcomeKind>("\"degraded\"").unwrap(),
            PhaseOutcomeKind::Degraded
        );
    }

    #[test]
    fn an_unrecognized_phase_outcome_degrades_to_unknown_and_the_rest_of_the_envelope_still_parses() {
        let json = r#"{
            "mission_id": "m3",
            "schema_version": "1.3",
            "status": "clean",
            "phases": [
                {"phase_id": "p1", "outcome": "complete"},
                {"phase_id": "p2", "outcome": "some-future-value"}
            ]
        }"#;
        let envelope: MissionEnvelope = serde_json::from_str(json)
            .expect("an unrecognized PhaseOutcomeKind value must degrade ONE phase, not fail the whole parse");
        assert_eq!(envelope.mission_id, "m3");
        assert_eq!(envelope.phases.len(), 2, "both phases still present, not dropped");
        assert_eq!(envelope.phases[0].outcome, PhaseOutcomeKind::Complete);
        assert_eq!(envelope.phases[1].outcome, PhaseOutcomeKind::Unknown);
    }


    #[test]
    fn missing_machine_uid_warning_fires_only_when_the_field_is_none() {
        let mut re = crate::records_emitted::RecordsEmitted { total_records: 5, ..Default::default() };
        assert_eq!(
            missing_machine_uid_warning(&re),
            Some("records carry no machine_uid; host samples not joined".to_string())
        );
        re.machine_uid = Some("mac-1".to_string());
        assert_eq!(missing_machine_uid_warning(&re), None);
    }


    #[test]
    fn old_envelope_without_records_emitted_deserializes() {
        let old_json = r#"{
            "mission_id": "m-old-2421",
            "schema_version": "1.2",
            "status": "clean",
            "phases": []
        }"#;
        let envelope: MissionEnvelope = serde_json::from_str(old_json)
            .expect("a pre-#2421 envelope (no records_emitted key) must still deserialize");
        assert_eq!(envelope.mission_id, "m-old-2421");
        assert!(envelope.records_emitted.is_none());
    }

    /// Writes a day-file line directly: these tests need it on disk, not a real sink.
    fn write_flow_line(day_file: &std::path::Path, json: &serde_json::Value) {
        use std::io::Write;
        if let Some(parent) = day_file.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(day_file).unwrap();
        writeln!(f, "{}", serde_json::to_string(json).unwrap()).unwrap();
    }

    #[serial_test::serial]
    #[test]
    fn finalize_populates_records_emitted_from_the_flow_stream() {
        let _g = CrewGuard::new();
        seed_mission("m9"); // created_ts = 1_700_000_000 -> UTC day 2023-11-14
        seed_phase("m9", "p1");

        let day_file = darkmux_flow::flows_dir().join("2023-11-14.jsonl");
        write_flow_line(
            &day_file,
            &serde_json::json!({
                "ts": "2023-11-14T10:00:00Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "dispatch.start",
                "handle": "coder", "mission_id": "m9", "session_id": "s1", "execution_id": "exec-s1",
                "machine_uid": "mac-1"
            }),
        );
        write_flow_line(
            &day_file,
            &serde_json::json!({
                "ts": "2023-11-14T10:00:05Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "dispatch.complete",
                "handle": "coder", "mission_id": "m9", "session_id": "s1", "execution_id": "exec-s1"
            }),
        );
        // A sibling mission's record in the same day file: must not leak in.
        write_flow_line(
            &day_file,
            &serde_json::json!({
                "ts": "2023-11-14T10:00:02Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "dispatch.start",
                "handle": "coder", "mission_id": "sibling-mission", "session_id": "sX", "execution_id": "exec-sX"
            }),
        );
        // A machine-scoped host sample (#2413) inside the window, same machine.
        write_flow_line(
            &day_file,
            &serde_json::json!({
                "ts": "2023-11-14T10:00:03Z", "level": "info", "category": "telemetry",
                "tier": "local", "stage": "dispatch", "action": "machine.telemetry",
                "handle": "host", "machine_uid": "mac-1"
            }),
        );

        let envelope = MissionEnvelope::new("m9", MissionOutcomeStatus::Clean, &["p1"]);
        finalize_mission(&envelope);

        let persisted = lifecycle::load_envelope("m9")
            .expect("load_envelope must succeed")
            .expect("an envelope.json must exist after finalize_mission");
        let re = persisted.records_emitted.expect("finalize must always populate records_emitted");
        // Finalize's own clock-stamped records count too, so `wall_seconds` is only bounded below, never exact.
        assert_eq!(
            re.total_records, 4,
            "m9's 2 synthetic + finalize's own `phase complete` + `mission close`, never the sibling's"
        );
        assert_eq!(re.by_action.get("dispatch.start"), Some(&1));
        assert_eq!(re.by_action.get("dispatch.complete"), Some(&1));
        assert_eq!(re.by_action.get("phase.complete"), Some(&1));
        assert_eq!(re.by_action.get("mission.close"), Some(&1));
        assert_eq!(re.by_action.values().sum::<u64>(), 4, "no sibling leakage into the totals");
        assert_eq!(re.dispatch_seconds, 5.0, "the ONLY dispatch bookend pair present, unaffected by the lifecycle records");
        assert!(re.wall_seconds >= 5.0, "wall_seconds spans at least the synthetic window: {}", re.wall_seconds);
        assert_eq!(re.host_samples_in_window, 1);
        assert!(persisted.warnings.is_empty(), "a clean hit must not warn: {:?}", persisted.warnings);
    }

    #[serial_test::serial]
    #[test]
    fn finalize_on_a_records_emitted_miss_warns_and_zeroes_the_block() {
        let _g = CrewGuard::new();
        seed_mission("m10");
        seed_phase("m10", "p1");

        // A genuine miss: `DARKMUX_FLOWS_DIR` is a plain file, so no day file is read and finalize's own records land nowhere.
        let bad_flows_path = std::env::temp_dir().join(format!("darkmux-2421-not-a-dir-{}", std::process::id()));
        std::fs::write(&bad_flows_path, b"not a directory").unwrap();
        // SAFETY: serialized via #[serial_test::serial].
        unsafe {
            std::env::set_var("DARKMUX_FLOWS_DIR", &bad_flows_path);
        }

        let envelope = MissionEnvelope::new("m10", MissionOutcomeStatus::Clean, &["p1"]);
        finalize_mission(&envelope);

        std::fs::remove_file(&bad_flows_path).ok();

        let persisted = lifecycle::load_envelope("m10").unwrap().unwrap();
        let re = persisted.records_emitted.expect("a miss still populates the block, never leaves it absent");
        assert_eq!(re, crate::records_emitted::RecordsEmitted::default());
        assert!(
            persisted.warnings.iter().any(|w| w.starts_with("records-emitted:") && w.contains("m10")),
            "a miss must name the mission id in a warning: {:?}",
            persisted.warnings
        );
    }
}
