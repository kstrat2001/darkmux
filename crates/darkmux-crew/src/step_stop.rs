//! The stop a run looks for before it starts work: this process's interrupt, or what `darkmux mission abort` wrote
//! from another process, which never signals the launch. Why: #3763.

use darkmux_flow::payload::DispatchEndPayload;
use darkmux_flow::{FlowRecord, Payload};
use darkmux_types::interrupt::{self, MISSION_ABORT};
use darkmux_types::session_id::RunId;
use std::cell::RefCell;
use std::path::Path;
use std::time::{Duration, Instant};

pub const PHASE_ABORT: &str = "darkmux mission abort --phase";

const REREAD: Duration = Duration::from_millis(500);

pub fn aborted(mission_id: Option<&str>, phase_id: Option<&str>) -> Option<&'static str> {
    let mission_id = mission_id?;
    if status_is(&crate::lifecycle::mission_path(mission_id), "aborted") {
        return Some(MISSION_ABORT);
    }
    phase_abandoned(mission_id, phase_id?).then_some(PHASE_ABORT)
}

/// The abort that ends a step of `phase_id`: its own, or that of a phase whose completed work it `needs`. Why: #3763.
pub(crate) fn aborted_for(mission_id: Option<&str>, phase_id: &str, needs: &[String]) -> Option<&'static str> {
    let mission_id = mission_id?;
    let needed = || needs.iter().any(|p| phase_abandoned(mission_id, p));
    aborted(Some(mission_id), Some(phase_id)).or_else(|| needed().then_some(PHASE_ABORT))
}

pub(crate) fn phase_abandoned(mission_id: &str, phase_id: &str) -> bool {
    status_is(&crate::lifecycle::phase_path(mission_id, phase_id), "abandoned")
}

fn status_is(path: &Path, status: &str) -> bool {
    crate::budget::status_at(path).as_deref() == Some(status)
}

/// A failed execution's terminal, naming the recorded abort that ended it when nothing else is named. Why: #3158.
pub(crate) fn naming_abort(mut record: FlowRecord) -> FlowRecord {
    let abort = || aborted(record.mission_id.as_deref(), record.phase_id.as_deref()).or_else(abort_of_this_step);
    if let Some(Payload::DispatchError(end)) = &record.payload {
        let stop = end.stop_reason.clone().or_else(|| abort().map(str::to_string));
        record.payload = Some(Payload::DispatchError(DispatchEndPayload { stop_reason: stop, ..end.clone() }));
    }
    record
}

#[derive(Clone)]
pub(crate) struct Scope {
    run: RunId,
    phase_id: String,
    needs: Vec<String>,
    last_read: Option<(Instant, bool)>,
}

impl Scope {
    fn abort(&self) -> Option<&'static str> {
        aborted_for(self.run.mission_id(), &self.phase_id, &self.needs)
    }

    fn abort_lately(&mut self) -> bool {
        match self.last_read {
            Some((at, stopped)) if stopped || at.elapsed() < REREAD => stopped,
            _ => {
                let stopped = self.abort().is_some();
                self.last_read = Some((Instant::now(), stopped));
                stopped
            }
        }
    }
}

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

struct Leave(Option<Scope>);

impl Drop for Leave {
    fn drop(&mut self) {
        SCOPE.set(self.0.take());
    }
}

pub fn within<T>(run: &RunId, phase_id: &str, work: impl FnOnce() -> T) -> T {
    within_needing(run, phase_id, &[], work)
}

pub(crate) fn within_needing<T>(run: &RunId, phase_id: &str, needs: &[String], work: impl FnOnce() -> T) -> T {
    let scope = Scope { run: run.clone(), phase_id: phase_id.to_string(), needs: needs.to_vec(), last_read: None };
    inherit(Some(scope), work)
}

pub(crate) fn current() -> Option<Scope> {
    SCOPE.with_borrow(Clone::clone)
}

pub(crate) fn inherit<T>(scope: Option<Scope>, work: impl FnOnce() -> T) -> T {
    let _leave = Leave(SCOPE.replace(scope));
    work()
}

/// Aborted work never starts, and work that ends after the abort is not used, unless the step's kind says otherwise.
/// Why: #3074, #3763.
pub(crate) fn run_step<T>(
    run: &RunId,
    phase_id: &str,
    needs: &[String],
    kind: &dyn crate::step_kinds::StepKind,
    work: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let unless_aborted = |exempt: bool, context: &str| if exempt { Ok(()) } else { bail_if_aborted(context) };
    within_needing(run, phase_id, needs, || {
        unless_aborted(kind.runs_after_interrupt(), "the step did not start")?;
        let done = work()?;
        unless_aborted(kind.result_outlives_abort(), "the step ended after the abort, so its result is not used")?;
        Ok(done)
    })
}

fn abort_of_this_step() -> Option<&'static str> {
    SCOPE.with_borrow(|s| s.as_ref().and_then(Scope::abort))
}

/// What `reason` reads for the step this thread works for: its dispatch may run in a run of its own, which no abort
/// names. Why: #3763.
pub(crate) fn of_this_step(reason: impl FnOnce(Option<&str>, Option<&str>) -> Option<String>) -> Option<String> {
    let step = current()?;
    reason(step.run.mission_id(), Some(&step.phase_id))
}

pub fn is_stopped() -> bool {
    interrupt::is_set() || abort_of_this_step().is_some()
}

pub(crate) fn is_stopped_lately() -> bool {
    interrupt::is_set() || SCOPE.with_borrow_mut(|s| s.as_mut().is_some_and(Scope::abort_lately))
}

pub fn interrupted_by() -> String {
    match abort_of_this_step().filter(|_| !interrupt::is_set()) {
        Some(stop) => format!("interrupted by `{stop}`"),
        None => interrupt::interrupted_by().to_string(),
    }
}

pub(crate) fn bail_if_stopped(context: &str) -> anyhow::Result<()> {
    interrupt::bail_if_set(context)?;
    bail_if_aborted(context)
}

pub(crate) fn bail_if_aborted(context: &str) -> anyhow::Result<()> {
    match abort_of_this_step() {
        Some(stop) => anyhow::bail!("interrupted by `{stop}`: {context}"),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "step_stop_tests.rs"]
pub(crate) mod tests;
