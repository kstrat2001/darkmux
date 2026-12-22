//! The one stdout line the runtime prints under `--json`. No counts: turns, tokens and rests are in the
//! trajectory it points at, and the host folds that.

use serde::{Deserialize, Serialize};

/// A bash invocation that **failed to run** (never executed), as opposed to
/// one that ran and exited non-zero. Stamped onto the envelope so a SIGNOFF
/// claiming a verifier passed can be mechanically contradicted: the gate
/// cross-checks the claim against this list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct FailedExec {
    /// The command the model asked to run (from the bash tool args).
    #[serde(default)]
    pub command: String,
    /// Why it is classified as failed-to-run (e.g. "command not found (exit 127)").
    #[serde(default)]
    pub reason: String,
}

/// The checkpoint reloaded and its own turn: where this resumed from, not where it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ResumedFrom {
    pub path: String,
    pub turn_index: u64,
}

/// The error envelope has `final_assistant: null` and no `failed_tool_invocations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct RuntimeEnvelope {
    /// `stop`, `error`, an escalation reason; absent when the runtime did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// `null` on the error envelope.
    #[serde(default)]
    pub final_assistant: Option<String>,
    /// Under the runtime's out-dir; the host rewrites it to a path the caller can open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory_path: Option<String>,
    /// Empty on an honest run, absent on the error envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_tool_invocations: Option<Vec<FailedExec>>,
    /// Only when this execution reloaded a checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<ResumedFrom>,
}

impl RuntimeEnvelope {
    pub fn error(trajectory_path: String) -> Self {
        RuntimeEnvelope {
            result: Some("error".to_string()),
            final_assistant: None,
            trajectory_path: Some(trajectory_path),
            failed_tool_invocations: None,
            resumed_from: None,
        }
    }
}
