//! A lab run's status is recorded, never inferred from which files exist (#1930, #1937). SIGKILL, power loss and
//! `panic = "abort"` skip `Drop` and leave `running` on disk; the staleness heuristic is only for those.

use anyhow::{Context, Result};
use darkmux_types::session_id::SessionId;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Also the marker the lab scan knows a live run by (#1937).
pub const LIFECYCLE_FILE: &str = "lifecycle.json";

/// `1.1` added `session_id` (#2511). Per-run-local, unrelated to `FLOW_SCHEMA_VERSION`.
pub const LIFECYCLE_SCHEMA_VERSION: &str = "1.1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum LifecycleStatus {
    /// Start bookend written; no terminal record yet. Either genuinely live,
    /// or killed hard enough that `Drop` never ran (see the module doc).
    Running,
    /// Ran to completion. Says nothing about whether the work SUCCEEDED —
    /// `verify` and the provider's own result carry that.
    Complete,
    /// Ended with an error, and `error` says which.
    Error,
    /// The process exited without finishing the run — `Drop` fired on an
    /// early return, a `?`, or an unwinding panic — OR the run's own error
    /// path explicitly detected that a caught SIGINT/SIGTERM/SIGHUP was the
    /// cause (`darkmux_types::interrupt::stop_reason()`) and called
    /// [`RunLifecycle::finish_interrupted`] rather than
    /// [`RunLifecycle::finish_error`] (#2462). The two entry paths share
    /// this one status deliberately: both mean "did not finish on its
    /// own" — the explicit path just also knows why, and records it in
    /// `error` rather than leaving the field empty.
    Interrupted,
    /// A status this binary does not recognize, from a newer writer.
    #[serde(other)]
    Unknown,
}

impl LifecycleStatus {
    /// The word the record spells it with.
    pub fn word(self) -> String {
        serde_json::to_value(self).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
    }

    /// `Running` may still be live and `Unknown` must not be interpreted, so neither is terminal.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Complete | Self::Error | Self::Interrupted)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LifecycleRecord {
    pub schema_version: String,
    pub run_id: String,
    /// Always `"lab"`, so a scan need not infer the kind from the directory.
    pub kind: String,
    pub workload: String,
    pub profile: String,
    pub started_at_ms: u64,
    pub status: LifecycleStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// (#2511) Set while the run is still live, so its row joins its flow session. Stays `None` for a provider with
    /// many sessions (`tool-bench`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A malformed record reads as `None`: one bad file must not stop a scan from listing runs.
pub fn read(run_dir: &Path) -> Option<LifecycleRecord> {
    let raw = fs::read_to_string(run_dir.join(LIFECYCLE_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Start it right after the run directory exists, before anything that can fail (#1937).
#[derive(Debug)]
pub struct RunLifecycle {
    path: PathBuf,
    record: LifecycleRecord,
    finished: bool,
}

/// Every scan of the runs dir reads the record, so it stays small (#2986).
pub(crate) const ERROR_RECORD_MAX_BYTES: usize = 4096;

impl RunLifecycle {
    /// Fails loudly: a run must be visible from its first moment. Why: #1937.
    pub fn start(
        run_dir: &Path,
        run_id: &str,
        workload: &str,
        profile: &str,
    ) -> Result<Self> {
        let record = LifecycleRecord {
            schema_version: LIFECYCLE_SCHEMA_VERSION.to_string(),
            run_id: run_id.to_string(),
            kind: "lab".to_string(),
            workload: workload.to_string(),
            profile: profile.to_string(),
            started_at_ms: now_ms(),
            status: LifecycleStatus::Running,
            ended_at_ms: None,
            error: None,
            session_id: None,
        };
        let me = Self { path: run_dir.join(LIFECYCLE_FILE), record, finished: false };
        me.write().with_context(|| {
            format!("writing the lifecycle start record at {}", me.path.display())
        })?;
        Ok(me)
    }

    fn write(&self) -> Result<()> {
        let json = serde_json::to_string_pretty(&self.record)?;
        // Write then rename: a reader never sees a torn record.
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, json.as_bytes())?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// (#2511) Best-effort: a failed write never fails the dispatch. The first call wins; a second one panics in debug
    /// builds and is ignored in release, so a joined session is never re-pointed.
    pub fn set_session_id(&mut self, session: &SessionId) {
        let session_id = session.wire();
        debug_assert!(
            self.record.session_id.is_none(),
            "set_session_id called more than once on {} (already {:?}, now attempting {session_id:?}) \
             — the trait's own doc says AT MOST ONCE",
            self.path.display(),
            self.record.session_id,
        );
        if self.record.session_id.is_some() {
            return;
        }
        self.record.session_id = Some(session_id);
        if let Err(e) = self.write() {
            eprintln!(
                "[lab] warn: could not attach the dispatch session id to {}: {e}",
                self.path.display()
            );
        }
    }

    fn terminate(&mut self, status: LifecycleStatus, error: Option<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.record.status = status;
        self.record.ended_at_ms = Some(now_ms());
        self.record.error = error;
        // The run is over and `Drop` cannot return an error; a failed write leaves a stale `running`.
        if let Err(e) = self.write() {
            eprintln!(
                "[lab] warn: could not write the terminal lifecycle record at {}: {e}",
                self.path.display()
            );
        }
    }

    /// Consumes the guard, so a later `Drop` cannot overwrite the outcome.
    pub fn finish_complete(mut self) {
        self.terminate(LifecycleStatus::Complete, None);
    }

    /// Keeps the whole cause chain, the only durable trace of why the run failed (#2986).
    pub fn finish_error(mut self, error: impl std::fmt::Display) {
        self.terminate(LifecycleStatus::Error, Some(error_summary(&error)));
    }

    /// (#2462) The operator's signal ended the run, not the endpoint or the model. The caller checks
    /// `darkmux_types::interrupt::stop_reason()` first.
    pub fn finish_interrupted(mut self, error: impl std::fmt::Display) {
        self.terminate(LifecycleStatus::Interrupted, Some(error_summary(&error)));
    }
}

/// The full cause chain (`{:#}`) on one line, cut on a char boundary (#2986).
pub(crate) fn error_summary(error: &impl std::fmt::Display) -> String {
    let line = format!("{error:#}").split_whitespace().collect::<Vec<_>>().join(" ");
    if line.len() <= ERROR_RECORD_MAX_BYTES {
        return line;
    }
    let mut cut = ERROR_RECORD_MAX_BYTES - '…'.len_utf8();
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &line[..cut])
}

impl Drop for RunLifecycle {
    fn drop(&mut self) {
        // Reached on `?`, an early `return`, or an unwinding panic.
        self.terminate(LifecycleStatus::Interrupted, None);
    }
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
