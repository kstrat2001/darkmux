//! The stop a run looks for before it starts work: this process's interrupt, or what `darkmux mission abort` wrote
//! from another process, which never signals the launch. Why: #3763.

use darkmux_flow::payload::DispatchEndPayload;
use darkmux_flow::{FlowRecord, Payload};
use darkmux_types::interrupt::{self, MISSION_ABORT};
use darkmux_types::session_id::RunId;
use std::cell::RefCell;
use std::path::Path;
use std::time::{Duration, Instant};

/// How a step names a stop of its phase alone.
pub const PHASE_ABORT: &str = "darkmux mission abort --phase";

/// How stale a running command's read of the abort may be.
const REREAD: Duration = Duration::from_millis(500);

/// The abort recorded for this mission, or for this phase of it, as a step's `stop_reason` names it.
pub fn aborted(mission_id: Option<&str>, phase_id: Option<&str>) -> Option<&'static str> {
    let mission_id = mission_id?;
    if status_is(&crate::lifecycle::mission_path(mission_id), "aborted") {
        return Some(MISSION_ABORT);
    }
    phase_abandoned(mission_id, phase_id?).then_some(PHASE_ABORT)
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

/// The step a thread works for, so everything it calls can look for its stop.
#[derive(Clone)]
pub(crate) struct Scope {
    run: RunId,
    phase_id: String,
    last_read: Option<(Instant, bool)>,
}

impl Scope {
    fn abort(&self) -> Option<&'static str> {
        aborted(self.run.mission_id(), Some(&self.phase_id))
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

/// Runs `work` as the step of `phase_id` in `run`, on this thread.
pub fn within<T>(run: &RunId, phase_id: &str, work: impl FnOnce() -> T) -> T {
    inherit(Some(Scope { run: run.clone(), phase_id: phase_id.to_string(), last_read: None }), work)
}

/// This thread's step, for a thread it spawns to [`inherit`].
pub(crate) fn current() -> Option<Scope> {
    SCOPE.with_borrow(Clone::clone)
}

pub(crate) fn inherit<T>(scope: Option<Scope>, work: impl FnOnce() -> T) -> T {
    let _leave = Leave(SCOPE.replace(scope));
    work()
}

/// One step's work, unless its mission or phase is aborted: it then never starts, and work that ends after the
/// abort is not used. A `cleanup` step runs either way, as it does after a signal.
pub(crate) fn run_step<T>(
    run: &RunId,
    phase_id: &str,
    cleanup: bool,
    work: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let unless_aborted = |context: &str| if cleanup { Ok(()) } else { bail_if_aborted(context) };
    within(run, phase_id, || {
        unless_aborted("the step did not start")?;
        let done = work()?;
        unless_aborted("the step ended after the abort, so its result is not used")?;
        Ok(done)
    })
}

fn abort_of_this_step() -> Option<&'static str> {
    SCOPE.with_borrow(|s| s.as_ref().and_then(Scope::abort))
}

/// Read fresh from disk: ask it before starting one more command, call or draw.
pub fn is_stopped() -> bool {
    interrupt::is_set() || abort_of_this_step().is_some()
}

/// [`is_stopped`] for a tight wait: it reads the disk at most every half second.
pub(crate) fn is_stopped_lately() -> bool {
    interrupt::is_set() || SCOPE.with_borrow_mut(|s| s.as_mut().is_some_and(Scope::abort_lately))
}

/// Why this step's work stopped, for an error that says so.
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

/// The disk alone: a caught signal is each step kind's own to answer.
pub(crate) fn bail_if_aborted(context: &str) -> anyhow::Result<()> {
    match abort_of_this_step() {
        Some(stop) => anyhow::bail!("interrupted by `{stop}`: {context}"),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "step_stop_tests.rs"]
pub(crate) mod tests;
