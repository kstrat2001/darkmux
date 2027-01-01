//! The event log one role execution writes ([`TrajectoryEvent`]), read through one fold ([`TrajectoryFold`]).
//! The host tails it live and the lab reads it after; it is the only per-execution record. Why: #2992.

pub mod auth_key;
pub mod envelope;
pub mod event;
pub mod fold;
pub mod prompt_progress;
pub mod url_authority;
pub mod usage;

pub use auth_key::AuthKey;
pub use envelope::{FailedExec, ResumedFrom, RuntimeEnvelope};
pub use event::*;
pub use fold::*;
pub use prompt_progress::PromptProgressSample;
pub use usage::{estimate_tokens, TokenSum, Usage, UsageCounts, CHARS_PER_TOKEN};

/// Under the runtime's out-dir mount.
pub const TRAJECTORY_SUBDIR: &str = ".darkmux-runtime";

/// Not the release number: a minor bump adds a field or event, a major one renames or retypes. Why: #3035.
/// 1.1 added `model.prompt.progress` (#3210), 1.2 `dispatch.endpoint.tool_call_refused` (#3839),
/// 1.3 `dispatch.start`'s `request` (#3395) and `model.completed`'s `stream_fault` (#3999).
pub const TRAJECTORY_SCHEMA_VERSION: &str = "1.3";

pub const TRAJECTORY_FILE: &str = "trajectory.jsonl";

/// Productive reasoning scored 1.000 and synthetic loops 0.013-0.015, on one engine: #2846. Kept low: a false
/// degenerate loses a reasoning pass, a false clean costs one more checkpoint.
pub const DEGENERATE_TAIL_RATIO: f64 = 0.25;

pub fn trajectory_path(out_dir: &std::path::Path) -> std::path::PathBuf {
    out_dir.join(TRAJECTORY_SUBDIR).join(TRAJECTORY_FILE)
}

/// Appends the terminal record a killed execution could not write; `Ok(false)` when there is nothing to close.
/// A torn last line stays, and every reader skips it. Why: #3014.
pub fn close_if_unterminated(path: &std::path::Path) -> std::io::Result<bool> {
    use std::io::Write;
    let bytes = std::fs::read(path)?;
    let raw = String::from_utf8_lossy(&bytes);
    let fold = TrajectoryFold::from_lines(&raw);
    if fold.events == 0 || fold.complete.is_some() {
        return Ok(false);
    }
    let event = TrajectoryEvent::DispatchComplete(DispatchComplete {
        ts: fold.last_ts.unwrap_or(0),
        result: RESULT_INTERRUPTED.to_string(),
        wall_ms: fold.wall_ms().unwrap_or(0),
        turn_delay_effective_ms: None,
    });
    let mut line = String::new();
    if !raw.ends_with('\n') {
        line.push('\n');
    }
    line.push_str(&serde_json::to_string(&event).map_err(std::io::Error::other)?);
    line.push('\n');
    std::fs::OpenOptions::new().append(true).open(path)?.write_all(line.as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests;
