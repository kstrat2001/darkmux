//! How a lab run ended and who caused it: the one reading `lab submit` shares or refuses a run by. Why: #3999.

use super::lifecycle::LifecycleStatus;
use darkmux_flow::payload::KilledBy;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CausedBy {
    Model,
    /// A limit this run was given: the work did not fit in it.
    Limit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// The model stopped by itself; the grade decides.
    Finished,
    /// Never a pass, and shared with its reason.
    Broke { reason: &'static str, by: CausedBy, says: &'static str },
    /// No result of the model's: never shared.
    Infrastructure(String),
    /// Never shared either: what ended it is not guessed.
    Unknown(String),
}

/// What the run recorded of its end.
#[derive(Debug, Clone, Default)]
pub struct EndRecord {
    pub ok: bool,
    /// The runtime's terminal word, or the escalation the manifest names.
    pub result: Option<String>,
    pub killed_by: Option<KilledBy>,
    pub status: Option<LifecycleStatus>,
    /// The error the run left, for a message to this machine's user only.
    pub error: Option<String>,
}

enum Verdict {
    Broke(CausedBy, &'static str),
    Infrastructure(&'static str),
}

const MEMORY_LIMIT: &str = "memory_limit";
const ESCALATED: &str = "escalation_";

/// Every word a run can end with but `stop`, `error` and an interrupt. A word that is not here is unknown.
const REASONS: [(&str, Verdict); 11] = [
    ("max_turns", Verdict::Broke(CausedBy::Limit, "it used all its turns")),
    ("cumulative_tokens_exceeded", Verdict::Broke(CausedBy::Limit, "it used all its tokens")),
    ("compaction_limit_reached", Verdict::Broke(CausedBy::Limit, "it reached its limit of compactions")),
    ("malformed_tool_calls", Verdict::Broke(CausedBy::Model, "the model kept sending tool calls that are not valid")),
    ("empty_tool_calls", Verdict::Broke(CausedBy::Model, "the model kept sending empty tool calls")),
    ("intra_turn_stall_exhausted", Verdict::Broke(CausedBy::Model, "the model kept ending its turns with neither a tool call nor an answer")),
    ("generation_checkpoint_budget_exhausted", Verdict::Broke(CausedBy::Model, "the model's reply went on without an end")),
    ("turn_continuations_exhausted", Verdict::Broke(CausedBy::Model, "one reply of the model filled its context window")),
    ("cycle_unbroken", Verdict::Broke(CausedBy::Model, "the model repeated the same steps in a loop")),
    ("compaction_reread_loop", Verdict::Broke(CausedBy::Model, "the model read the same files again after every compaction")),
    ("compaction_unproductive", Verdict::Infrastructure("darkmux's compaction could not make room in the context")),
];

impl Ending {
    pub fn of(f: &EndRecord) -> Self {
        if let Some(killed) = f.killed_by {
            return Self::killed(killed);
        }
        if f.was_stopped() {
            return Self::Infrastructure("it was stopped before it ended (a signal, or `darkmux` itself was)".into());
        }
        match f.result.as_deref().unwrap_or_default() {
            // A run from before the runtime recorded its end, or a single call, says only whether it completed.
            "stop" | "" if f.ok => Self::Finished,
            "error" => Self::Infrastructure(f.error.clone().unwrap_or_else(|| "the dispatch failed and left no message".into())),
            "" => Self::no_word(f.error.as_deref()),
            word => Self::named(word),
        }
    }

    fn killed(by: KilledBy) -> Self {
        match by {
            KilledBy::MemoryLimit => Self::Broke {
                reason: MEMORY_LIMIT,
                by: CausedBy::Model,
                says: "the commands it ran went over the sandbox's memory limit",
            },
            KilledBy::InactivityTimeout => {
                Self::Infrastructure("nothing happened for the whole inactivity timeout, so the model server or the sandbox hung".into())
            }
            KilledBy::Unknown => Self::Unknown("darkmux ended it for a cause this darkmux does not know".into()),
        }
    }

    fn no_word(error: Option<&str>) -> Self {
        let error = error.map_or_else(String::new, |e| format!(": {e}"));
        Self::Unknown(format!("it did not complete, and it did not record why{error}"))
    }

    fn named(word: &str) -> Self {
        let bare = word.strip_prefix(ESCALATED).unwrap_or(word);
        match REASONS.iter().find(|(reason, _)| *reason == bare) {
            Some((reason, Verdict::Broke(by, says))) => Self::Broke { reason, by: *by, says },
            Some((_, Verdict::Infrastructure(cause))) => Self::Infrastructure((*cause).to_string()),
            None => Self::Unknown(format!("it ended with `{word}`, which this darkmux does not know")),
        }
    }

    /// Why `lab submit` does not share it.
    pub fn refusal(&self) -> Option<String> {
        match self {
            Self::Finished | Self::Broke { .. } => None,
            Self::Infrastructure(cause) => Some(format!("it broke before the model could finish, so it says nothing of the model: {cause}")),
            Self::Unknown(what) => Some(format!("darkmux cannot tell what ended it, and it does not guess: {what}")),
        }
    }
}

impl EndRecord {
    fn was_stopped(&self) -> bool {
        self.status == Some(LifecycleStatus::Interrupted) || self.result.as_deref() == Some(darkmux_trajectory::RESULT_INTERRUPTED)
    }

    pub fn read(run_dir: &std::path::Path, manifest: &serde_json::Value, result: Option<&str>) -> Self {
        let text = |k: &str| manifest.get(k).and_then(|v| v.as_str()).map(str::to_string);
        let life = super::lifecycle::read(run_dir);
        EndRecord {
            ok: manifest.get("ok").and_then(|v| v.as_bool()) == Some(true),
            result: text("escalation").or_else(|| result.map(str::to_string)),
            killed_by: manifest.get("killed_by").and_then(|v| serde_json::from_value(v.clone()).ok()),
            error: life.as_ref().and_then(|l| l.error.clone()).or_else(|| last_error(run_dir)),
            status: life.map(|l| l.status),
        }
    }
}

/// The runtime's own last word in the log the run kept. One line, as the file is a whole run's.
fn last_error(run_dir: &std::path::Path) -> Option<String> {
    let log = std::fs::read(run_dir.join("qa-reply.err")).ok()?;
    let log = String::from_utf8_lossy(&log);
    let line = log.lines().rev().map(str::trim).find(|l| l.contains("dispatch failed:"))?;
    Some(super::lifecycle::error_summary(&line.chars().take(MAX_ERROR).collect::<String>()))
}

const MAX_ERROR: usize = 400;

#[cfg(test)]
#[path = "ending_tests.rs"]
mod tests;
