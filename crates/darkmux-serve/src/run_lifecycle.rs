//! The daemon's executor of the run lifecycle rules (1-5) `ui/src/lib/lifecycle.ts` states; `tests/lifecycle/cases.json` asserts both.
//! Missions launched from one config share a task session and run at once, so another mission never supersedes (#2125).

use crate::runs::{AbandonReason, RunStatus};
use darkmux_flow::{Edge, FlowAction, Grain};
use darkmux_types::execution_id::ExecutionId;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ending {
    pub status: RunStatus,
    pub reason: Option<AbandonReason>,
}

#[derive(Debug, Clone)]
struct Folded {
    action: Option<FlowAction>,
    mission: Option<String>,
    execution: Option<ExecutionId>,
    ts: String,
    /// `None` when unparsable.
    at: Option<u64>,
    /// Every `budget.stop` reason its producers write is an operator's stop; a terminal's `stop_reason` is a caught signal.
    names_a_reason: bool,
    degraded: bool,
    wait_ms: u64,
    /// The task's session goes on (#3074).
    later_step_planned: bool,
    /// A model load's time so far (#3467), or a queue wait's (#3504), ms.
    model_elapsed_ms: Option<u64>,
}

/// Read only off those two, so no other record pays for the payload parse.
fn model_elapsed_of(action: Option<&FlowAction>, v: &serde_json::Value) -> Option<u64> {
    if !matches!(action, Some(FlowAction::DispatchModelLoading | FlowAction::DispatchQueueWait)) {
        return None;
    }
    match darkmux_flow::reader::payload_of(v) {
        Some(darkmux_flow::Payload::DispatchModelLoading(p) | darkmux_flow::Payload::DispatchQueueWait(p)) => p.elapsed_ms,
        _ => None,
    }
}

impl Folded {
    fn of(action: Option<&FlowAction>, mission: Option<&str>, ts: &str, v: &serde_json::Value) -> Self {
        let named = |r: &Option<String>| r.as_deref().is_some_and(|r| !r.is_empty());
        let (names_a_reason, wait_ms, later_step_planned) = match darkmux_flow::reader::payload_of(v) {
            Some(darkmux_flow::Payload::BudgetStop(p)) => (named(&p.reason), 0, false),
            Some(darkmux_flow::Payload::DispatchError(p)) => (named(&p.stop_reason), 0, false),
            Some(darkmux_flow::Payload::RunError(p)) => (named(&p.stop_reason), 0, false),
            Some(darkmux_flow::Payload::StepError(p)) => (named(&p.stop_reason), 0, false),
            Some(darkmux_flow::Payload::BudgetWait(p)) => (false, p.wait_ms.unwrap_or(0), false),
            Some(darkmux_flow::Payload::StepComplete(p)) => (false, 0, p.later_step_planned == Some(true)),
            _ => (false, 0, false),
        };
        let degraded = matches!(darkmux_flow::reader::payload_of(v), Some(darkmux_flow::Payload::RunComplete(p)) if p.is_degraded());
        let model_elapsed_ms = model_elapsed_of(action, v);
        Folded {
            action: action.cloned(),
            mission: mission.map(str::to_string),
            execution: action.filter(|a| a.grain() == Some(Grain::Execution)).and_then(|_| darkmux_flow::reader::execution_id_of(v)),
            ts: ts.to_string(),
            at: crate::runs::parse_flow_ts(ts),
            names_a_reason,
            degraded,
            wait_ms,
            later_step_planned,
            model_elapsed_ms,
        }
    }

    /// Rule 2.
    fn ending(&self) -> Option<Ending> {
        let action = self.action.as_ref()?;
        if *action == FlowAction::StepComplete && self.later_step_planned {
            return None;
        }
        ending_of(action, self.names_a_reason, self.degraded)
    }

    /// Rule 3.
    fn is_bookend_terminal(&self) -> bool {
        self.action.as_ref().and_then(FlowAction::bookend).is_some_and(|b| b.edge.is_terminal())
    }
}

/// The one reading every fold shares (a session's attempts, a peer's mission row).
pub(crate) fn ending_of_record(v: &serde_json::Value) -> Option<Ending> {
    let action = darkmux_flow::reader::action_of(v)?;
    Folded::of(Some(&action), None, "", v).ending()
}

/// A terminal naming the operator's stop is abandoned as aborted, not a failure.
pub(crate) fn ending_of(action: &FlowAction, names_a_reason: bool, degraded: bool) -> Option<Ending> {
    action
        .bookend()
        .and_then(|b| bookend_ending(&b.edge, names_a_reason, degraded))
        .or_else(|| closing_ending(action, names_a_reason))
}

fn bookend_ending(edge: &Edge, names_a_reason: bool, degraded: bool) -> Option<Ending> {
    let (status, reason) = match edge {
        Edge::Complete if degraded => (RunStatus::Degraded, None),
        Edge::Complete => (RunStatus::Complete, None),
        Edge::Error if names_a_reason => (RunStatus::Abandoned, Some(AbandonReason::Aborted)),
        Edge::Error => (RunStatus::Error, None),
        Edge::Start => return None,
    };
    Some(Ending { status, reason })
}

fn closing_ending(action: &FlowAction, names_a_reason: bool) -> Option<Ending> {
    let ended = |status, reason| Some(Ending { status, reason });
    if matches!(action, FlowAction::StepComplete | FlowAction::MissionClose) {
        return ended(RunStatus::Complete, None);
    }
    if *action == FlowAction::StepError && !names_a_reason {
        return ended(RunStatus::Error, None);
    }
    if *action == FlowAction::SessionEnd {
        return ended(RunStatus::Abandoned, Some(AbandonReason::NoTerminal));
    }
    if *action == FlowAction::MissionAbort || (matches!(action, FlowAction::BudgetStop | FlowAction::StepError) && names_a_reason) {
        return ended(RunStatus::Abandoned, Some(AbandonReason::Aborted));
    }
    (*action == FlowAction::BudgetStop).then_some(Ending { status: RunStatus::Abandoned, reason: Some(AbandonReason::NoTerminal) })
}

/// Rules 2 and 3 as one decision, so a session's attempt and a peer's mission row cannot read a sequence differently.
#[derive(Debug, Clone, Default)]
pub(crate) struct CloseFold {
    pub close: Option<(String, Ending)>,
    terminal: Option<Ending>,
}

impl CloseFold {
    pub fn fold(&mut self, ts: &str, ending: Ending, bookend_terminal: bool) {
        if self.close.is_none() {
            self.close = Some((ts.to_string(), ending));
        }
        if bookend_terminal && self.terminal.is_none() {
            self.terminal = Some(ending);
        }
    }

    pub fn ending(&self) -> Option<Ending> {
        self.close.as_ref().map(|(_, e)| self.terminal.unwrap_or(*e))
    }
}

fn is_bookend_start(a: &FlowAction) -> bool {
    a.bookend().is_some_and(|b| b.edge == Edge::Start)
}

fn is_reopener(a: &FlowAction) -> bool {
    is_bookend_start(a) || matches!(a, FlowAction::BudgetWait | FlowAction::MissionStart | FlowAction::StepStart)
}

fn is_first_opener(a: &FlowAction) -> bool {
    matches!(a, FlowAction::DispatchTurn | FlowAction::DispatchTurnHeartbeat | FlowAction::DispatchTool | FlowAction::DispatchRest)
}

/// Rule 1.
#[derive(Debug, Clone, Default)]
pub(crate) struct Attempt {
    pub mission: Option<String>,
    /// `None` for an attempt no execution has touched (a run's, a step's).
    execution: Option<ExecutionId>,
    pub has_start: bool,
    pub start_ts: Option<String>,
    pub waited: bool,
    /// An unparsable `ts` never counts.
    pub last_activity_ts: Option<String>,
    pub fold: CloseFold,
    /// Epoch ms.
    pub wait_until_ms: Option<u64>,
    /// From `dispatch.model.start` until `.ready`: the latest `.loading`'s time, ms (0 before the first). Why: #3467.
    model_starting: Option<u64>,
    /// From `dispatch.queue.wait` until `.resume`: the latest wait's time, ms. Why: #3504.
    queued: Option<u64>,
}

impl Attempt {
    pub fn ending(&self) -> Option<Ending> {
        self.fold.ending()
    }

    /// The one reading every run surface takes. Why: #3467.
    pub fn starting_model(&self) -> Option<u64> {
        self.model_starting.filter(|_| self.fold.close.is_none())
    }

    /// The one reading every run surface takes. Why: #3504.
    pub fn queued(&self) -> Option<u64> {
        self.queued.filter(|_| self.fold.close.is_none())
    }

    fn add(&mut self, r: &Folded) {
        if self.mission.is_none() {
            self.mission.clone_from(&r.mission);
        }
        if self.execution.is_none() {
            self.execution.clone_from(&r.execution);
        }
        // Segmented in time order, so the newest timed record is the last.
        if r.at.is_some() {
            self.last_activity_ts = Some(r.ts.clone());
        }
        let Some(action) = r.action.as_ref() else { return };
        if is_bookend_start(action) && !self.has_start {
            self.has_start = true;
            self.start_ts = (!r.ts.is_empty()).then(|| r.ts.clone());
        }
        if let Some(ending) = r.ending() {
            self.close_with(&r.ts, ending, r.is_bookend_terminal());
        }
        self.fold_wait(action, r);
        self.fold_model(action, r);
    }

    /// Why: #3467.
    fn fold_model(&mut self, action: &FlowAction, r: &Folded) {
        match action {
            FlowAction::DispatchModelStart => self.model_starting = Some(0),
            // A `.loading` proves a start is under way: its `.start` may be in a day file the window no longer reads.
            FlowAction::DispatchModelLoading => self.model_starting = r.model_elapsed_ms.or(self.model_starting),
            FlowAction::DispatchModelReady => self.model_starting = None,
            FlowAction::DispatchQueueWait => self.queued = r.model_elapsed_ms.or(self.queued).or(Some(0)),
            FlowAction::DispatchQueueResume => self.queued = None,
            _ => {}
        }
    }

    fn close_with(&mut self, ts: &str, ending: Ending, bookend_terminal: bool) {
        self.fold.fold(ts, ending, bookend_terminal);
        self.wait_until_ms = None;
    }

    /// Rule 4.
    fn fold_wait(&mut self, action: &FlowAction, r: &Folded) {
        if *action == FlowAction::BudgetWait {
            self.waited = true;
            self.wait_until_ms = r.at.map(|secs| {
                secs.saturating_mul(1_000).saturating_add(r.wait_ms).saturating_add(crate::runs::BUDGET_WAIT_GRACE_MS)
            });
        } else if *action == FlowAction::BudgetResume {
            self.wait_until_ms = None;
        }
    }
}

fn target_for(attempts: &[Attempt], mission: Option<&str>, execution: Option<&ExecutionId>) -> Option<usize> {
    if let Some(own) = execution.and_then(|x| attempts.iter().rposition(|a| a.execution.as_ref() == Some(x))) {
        return Some(own);
    }
    let cur = attempts.len().checked_sub(1);
    let Some(m) = mission else {
        return attempts.iter().rposition(|a| a.fold.close.is_none()).or(cur);
    };
    let own = attempts.iter().rposition(|a| a.mission.as_deref() == Some(m));
    own.or_else(|| cur.filter(|&i| attempts[i].mission.is_none()))
}

fn opens(attempts: &[Attempt], mine: Option<usize>, action: &FlowAction) -> bool {
    let Some(i) = mine else { return is_reopener(action) || is_first_opener(action) };
    let a = &attempts[i];
    is_reopener(action) && (a.fold.close.is_some() || (is_bookend_start(action) && a.has_start))
}

/// Rule 2's skew case.
fn place_orphans(attempts: &mut [Attempt], orphans: &[&Folded]) {
    for o in orphans {
        let home = attempts.iter_mut().find(|a| a.fold.close.is_none() && (o.mission.is_none() || a.mission == o.mission));
        if let (Some(a), Some(ending)) = (home, o.ending()) {
            a.fold.close = Some((o.ts.clone(), ending));
        }
    }
}

/// Both are shared, so a copy of a session costs two reference counts, not a re-fold.
#[derive(Debug, Clone, Default)]
pub(crate) struct RunFold {
    records: Arc<Vec<Folded>>,
    attempts: Arc<Vec<Attempt>>,
}

fn segment(records: &[Folded]) -> Vec<Attempt> {
    let mut order: Vec<&Folded> = records.iter().collect();
    order.sort_by_key(|r| (r.at.is_none(), r.at));
    let mut attempts: Vec<Attempt> = Vec::new();
    let mut orphans: Vec<&Folded> = Vec::new();
    for r in order {
        let mut target = target_for(&attempts, r.mission.as_deref(), r.execution.as_ref());
        if r.action.as_ref().is_some_and(|a| opens(&attempts, target, a)) {
            attempts.push(Attempt { mission: r.mission.clone(), ..Attempt::default() });
            target = Some(attempts.len() - 1);
        }
        match target {
            Some(i) => attempts[i].add(r),
            None if r.ending().is_some() => orphans.push(r),
            None => {}
        }
    }
    place_orphans(&mut attempts, &orphans);
    attempts
}

impl RunFold {
    /// `ts` in the flow schema's spelling.
    pub fn fold(&mut self, action: Option<&FlowAction>, mission: Option<&str>, ts: &str, v: &serde_json::Value) {
        Arc::make_mut(&mut self.records).push(Folded::of(action, mission, ts, v));
    }

    /// Reads until the next `seal` use these.
    pub fn seal(&mut self) {
        self.attempts = Arc::new(segment(&self.records));
    }

    pub fn latest(&self) -> Option<&Attempt> {
        self.attempts.last()
    }

    /// How the session reads for `mission` when several share it.
    pub fn latest_of(&self, mission: &str) -> Option<&Attempt> {
        self.attempts.iter().rev().find(|a| a.mission.as_deref() == Some(mission))
    }

    /// The crash shape: a session that recorded its end with nothing opened (rule 2).
    /// Read only where no attempt opened: an opened session's closes are its attempts'.
    pub fn recorded_end(&self, mission: Option<&str>) -> Option<Attempt> {
        let mut closes: Vec<&Folded> =
            self.records.iter().filter(|r| r.ending().is_some() && (mission.is_none() || r.mission.as_deref() == mission)).collect();
        closes.sort_by_key(|r| (r.at.is_none(), r.at));
        let record = closes.iter().find(|r| r.is_bookend_terminal()).or(closes.first())?;
        let mut end = Attempt { mission: record.mission.clone(), ..Attempt::default() };
        end.add(record);
        Some(end)
    }
}

/// The one staleness rule: a wait still ahead holds it live outright; no activity at all is not live.
pub(crate) fn quiet_clock_live(last_activity_ts: Option<&str>, wait_until_ms: Option<u64>, now_ms: u64, stale_after_ms: u64) -> bool {
    let last_ms = last_activity_ts.and_then(crate::runs::parse_flow_ts).map(|s| s.saturating_mul(1_000));
    let Some(quiet_from) = last_ms.max(wait_until_ms) else { return false };
    now_ms.saturating_sub(quiet_from) <= stale_after_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_terminal_naming_the_operators_stop_reads_aborted() {
        let rec = |action: &str, payload: serde_json::Value| serde_json::json!({"action": action, "payload": payload});
        let aborted = Some(Ending { status: RunStatus::Abandoned, reason: Some(AbandonReason::Aborted) });
        let error = Some(Ending { status: RunStatus::Error, reason: None });
        for action in ["dispatch.error", "run.error", "step.error"] {
            // `cause` is `step.error`'s required field; the others ignore it.
            let stopped = serde_json::json!({"cause": "interrupted", "stop_reason": "SIGTERM"});
            assert_eq!(ending_of_record(&rec(action, stopped)), aborted, "{action} naming a stop");
            assert_eq!(ending_of_record(&rec(action, serde_json::json!({"cause": "boom"}))), error, "{action} naming none");
        }
    }

    fn fold(f: &mut RunFold, action: FlowAction, mission: &str, ts: &str) {
        f.fold(Some(&action), Some(mission), ts, &serde_json::json!({}));
    }

    #[test]
    fn reads_use_the_sealed_attempts_without_refolding() {
        let mut f = RunFold::default();
        fold(&mut f, FlowAction::DispatchStart, "a", "2026-09-27T10:00:00Z");
        f.seal();
        fold(&mut f, FlowAction::DispatchComplete, "a", "2026-09-27T10:01:00Z");
        assert!(f.latest().is_some_and(|a| a.fold.close.is_none()), "unsealed records are not read");
        f.seal();
        assert!(f.latest().is_some_and(|a| a.fold.close.is_some()), "a seal reads every record");
    }

    /// Why: #2101.
    #[test]
    fn a_run_stays_live_through_tool_and_turn_records_without_heartbeats() {
        let mut f = RunFold::default();
        fold(&mut f, FlowAction::DispatchStart, "a", "2026-09-27T10:00:00Z");
        fold(&mut f, FlowAction::DispatchTurn, "a", "2026-09-27T10:01:00Z");
        fold(&mut f, FlowAction::DispatchTool, "a", "2026-09-27T10:02:00Z");
        f.seal();
        let latest = f.latest().expect("an attempt");
        assert!(latest.fold.close.is_none(), "still open");
        assert_eq!(latest.last_activity_ts.as_deref(), Some("2026-09-27T10:02:00Z"));
        let at = |ts: &str| crate::runs::parse_flow_ts(ts).unwrap() * 1_000;
        let stale = 1_200_000;
        assert!(quiet_clock_live(latest.last_activity_ts.as_deref(), None, at("2026-09-27T10:12:00Z"), stale));
        assert!(!quiet_clock_live(latest.last_activity_ts.as_deref(), None, at("2026-09-27T10:23:00Z"), stale));
    }

    fn exec_record(f: &mut RunFold, action: &str, ts: &str, payload: serde_json::Value) {
        let v = serde_json::json!({"action": action, "ts": ts, "execution_id": "exec-a", "payload": payload});
        let a = darkmux_flow::reader::action_of(&v);
        f.fold(a.as_ref(), None, ts, &v);
    }

    fn model(elapsed_ms: Option<u64>) -> serde_json::Value {
        let mut p = serde_json::json!({"engine": "tensorfold", "endpoint": "tf", "model": "TF/m"});
        if let Some(ms) = elapsed_ms {
            p["elapsed_ms"] = ms.into();
        }
        p
    }

    /// Why: #3467.
    #[test]
    fn an_attempt_is_starting_its_model_between_model_start_and_ready() {
        let mut f = RunFold::default();
        exec_record(&mut f, "dispatch.start", "2026-11-09T10:00:00Z", serde_json::json!({}));
        f.seal();
        assert_eq!(f.latest().unwrap().starting_model(), None, "a dispatch that starts no model");
        exec_record(&mut f, "dispatch.model.start", "2026-11-09T10:00:01Z", model(None));
        f.seal();
        assert_eq!(f.latest().unwrap().starting_model(), Some(0));
        exec_record(&mut f, "dispatch.model.loading", "2026-11-09T10:00:11Z", model(Some(10_000)));
        exec_record(&mut f, "dispatch.model.loading", "2026-11-09T10:00:21Z", model(Some(20_000)));
        f.seal();
        assert_eq!(f.latest().unwrap().starting_model(), Some(20_000), "the latest `.loading`'s elapsed time");
        exec_record(&mut f, "dispatch.model.ready", "2026-11-09T10:00:25Z", model(Some(24_000)));
        f.seal();
        let latest = f.latest().unwrap();
        assert_eq!(latest.starting_model(), None, "ready: running as usual");
        assert!(latest.fold.close.is_none(), "still running");
    }

    /// Why: #3467.
    #[test]
    fn a_failed_model_start_is_not_starting_any_more() {
        let mut f = RunFold::default();
        exec_record(&mut f, "dispatch.start", "2026-11-09T10:00:00Z", serde_json::json!({}));
        exec_record(&mut f, "dispatch.model.start", "2026-11-09T10:00:01Z", model(None));
        exec_record(&mut f, "dispatch.model.loading", "2026-11-09T10:00:11Z", model(Some(10_000)));
        exec_record(&mut f, "dispatch.error", "2026-11-09T10:00:12Z", serde_json::json!({"code": "model_start_failed"}));
        f.seal();
        assert_eq!(f.latest().unwrap().starting_model(), None);
    }

    #[test]
    fn a_copy_shares_records_and_attempts() {
        let mut f = RunFold::default();
        fold(&mut f, FlowAction::DispatchStart, "a", "2026-09-27T10:00:00Z");
        f.seal();
        let copy = f.clone();
        assert!(Arc::ptr_eq(&f.records, &copy.records));
        assert!(Arc::ptr_eq(&f.attempts, &copy.attempts));
    }
}
