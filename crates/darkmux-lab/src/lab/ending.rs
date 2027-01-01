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
    /// Shared with its reason. The model's own break is never a pass; at a limit the grade decides, as the work may
    /// have been done.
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
    /// The server closed it with no end, or said nothing more.
    pub last_reply_broke_off: bool,
    pub broken_replies: u32,
    /// A command of the model's was running, or had run.
    pub ran_a_command: bool,
    /// The last reply ended at the token cap of its request.
    pub cut_at_cap: bool,
}

enum Verdict {
    Broke(CausedBy, &'static str),
    Infrastructure(&'static str),
}

const MEMORY_LIMIT: &str = "memory_limit";
const OUTPUT_CAP: &str = "output_cap";
const ESCALATED: &str = "escalation_";
/// The one tool that runs a command of the model's choosing.
const COMMAND_TOOL: &str = "bash";

/// Every word a run can end with but `stop`, `error` and an interrupt. A word that is not here is unknown.
const REASONS: [(&str, Verdict); 12] = [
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
    ("endpoint_broke_off", Verdict::Infrastructure("the model server broke off replies, or went silent in them")),
];

impl Ending {
    pub fn of(f: &EndRecord) -> Self {
        Self::from_outside(f).unwrap_or_else(|| Self::by_word(f))
    }

    /// What ended it, when that was not the run's own last word.
    fn from_outside(f: &EndRecord) -> Option<Self> {
        if let Some(killed) = f.killed_by {
            return Some(Self::killed(killed, f.ran_a_command));
        }
        let cause = match (f.was_stopped(), f.last_reply_broke_off) {
            (true, _) => "it was stopped before it ended (a signal, or `darkmux` itself was)",
            (_, true) => "the model server broke off the last reply, with no finish reason and no end of the stream",
            _ => return None,
        };
        Some(Self::Infrastructure(cause.into()))
    }

    fn by_word(f: &EndRecord) -> Self {
        match f.result.as_deref().unwrap_or_default() {
            // A run from before the runtime recorded its end, or a single call, says only whether it completed.
            "stop" | "" if f.ok && f.cut_at_cap => Self::Broke {
                reason: OUTPUT_CAP,
                by: CausedBy::Limit,
                says: "its one reply was cut at the token cap",
            },
            "stop" | "" if f.ok => Self::Finished,
            "error" => Self::Infrastructure(f.error.clone().unwrap_or_else(|| "the dispatch failed and left no message".into())),
            "" => Self::no_word(f.error.as_deref()),
            word => Self::named(word),
        }
    }

    fn killed(by: KilledBy, ran_a_command: bool) -> Self {
        match by {
            KilledBy::RuntimeMemoryLimit => {
                Self::Infrastructure("darkmux's own runtime went over the sandbox's memory limit, with no command of the model's counted in".into())
            }
            KilledBy::MemoryLimit if !ran_a_command => {
                Self::Infrastructure("the sandbox went over its memory limit before the model ran a command".into())
            }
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

    /// Whether the grade says pass or fail, and not the ending.
    pub fn is_graded(&self) -> bool {
        matches!(self, Self::Finished | Self::Broke { by: CausedBy::Limit, .. })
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
        let replies = super::inspect::run_trajectory(run_dir);
        let last = replies.last_reply.as_ref();
        let recorded = manifest.get("ran_with").is_some_and(|v| v.is_object());
        EndRecord {
            ok: manifest.get("ok").and_then(|v| v.as_bool()) == Some(true),
            result: text("escalation").or_else(|| result.map(str::to_string)),
            killed_by: manifest.get("killed_by").and_then(|v| serde_json::from_value(v.clone()).ok()),
            error: life.as_ref().and_then(|l| l.error.clone()).or_else(|| last_error(run_dir)),
            status: life.map(|l| l.status),
            last_reply_broke_off: last.is_some_and(|r| r.stream_fault.is_some()),
            broken_replies: replies.stream_faults,
            ran_a_command: ran_a_command(&replies),
            cut_at_cap: recorded && last.is_some_and(|r| matches!(r.finish_reason.as_str(), "length" | "max_tokens")),
        }
    }
}

fn ran_a_command(replies: &darkmux_trajectory::TrajectoryFold) -> bool {
    let called = replies.last_reply.iter().flat_map(|r| r.calls.iter().map(String::as_str));
    replies.tools.iter().map(|t| t.name.as_str()).chain(called).any(|name| name == COMMAND_TOOL)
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
