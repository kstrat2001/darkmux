//! Turn-boundary checkpoint, written atomically to the out dir: #2114. A call that
//! can change the workspace is never replayed silently on resume: #3074.

use crate::lmstudio::{Message, ToolCall};
use crate::tools::Tool;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Why v2 bumped rather than defaulted, and why v3's `role_id` has no default:
/// #3894.
pub const CHECKPOINT_SCHEMA_VERSION: u32 = 3;

/// The hand-back pending mid-continuation, so a resume rebuilds the same prefill:
/// #1221. A separate type because `TurnAccum` is private to `loop_runner`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PendingHandBack {
    pub thought: String,
    pub answer: String,
    pub think_closed: bool,
    pub is_reasoning: bool,
    /// Must round-trip, or a resumed prefill can double-wrap the opener: #1221.
    #[serde(default)]
    pub carries_own_opener: bool,
    /// Must round-trip, or a resumed turn can lose answer text: #3966.
    #[serde(default)]
    pub unmarked: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunCheckpoint {
    pub schema_version: u32,
    /// Compared only by the host, which refuses a resume under another role: #3894.
    pub role_id: String,
    /// Mid-turn, the tail is the in-flight assistant message and its completed
    /// results; `pending_tool_calls` names what is left: #2114.
    pub messages: Vec<Message>,
    /// A hand-back continuation does not advance it; a mid-turn checkpoint counts the
    /// turn in progress.
    pub turns: u32,
    /// Read by the resumed loop's cumulative completion cap.
    pub total_completion_tokens: u32,
    /// The only compaction state a resume carries; the compacted history is `messages`.
    pub compactions: u32,
    /// `None` on a clean turn boundary.
    pub pending_hand_back: Option<PendingHandBack>,
    /// A resume finishes exactly these before the next turn: #2114. Detector state
    /// starts fresh on resume, a scope cut tracked on #2114.
    #[serde(default)]
    pub pending_tool_calls: Option<Vec<ToolCall>>,
    /// So a call keeps one `tool_seq` across a kill and resume: #3894.
    #[serde(default)]
    pub pending_tool_calls_seq_base: u32,
    /// The head had begun, so a resume reports it interrupted instead of re-running
    /// it: #3074.
    #[serde(default)]
    pub pending_head_started: bool,
    pub written_at_unix_ms: u64,
}

/// Why the out dir and not `<workspace>/.darkmux`: #2114.
pub fn checkpoint_file_path(out_dir: &Path) -> PathBuf {
    out_dir.join("checkpoint.json")
}

/// Temp file, fsync, rename, fsync the directory: a reader never sees a torn
/// checkpoint. Why the temp name carries a nanosecond timestamp: #3894.
pub fn write_checkpoint(out_dir: &Path, checkpoint: &RunCheckpoint) -> std::io::Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let final_path = checkpoint_file_path(out_dir);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = out_dir.join(format!("checkpoint.json.tmp.{}-{nanos}", std::process::id()));
    let body = serde_json::to_vec_pretty(checkpoint)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    {
        let file = std::fs::File::create(&tmp_path)?;
        use std::io::Write;
        (&file).write_all(&body)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp_path, &final_path)?;
    if let Ok(dir_handle) = std::fs::File::open(out_dir) {
        // Best-effort: not every platform can fsync a directory, and the rename landed.
        let _ = dir_handle.sync_all();
    }
    Ok(())
}

/// Errors propagate: a resume is explicit, so a bad checkpoint fails the dispatch.
pub fn read_checkpoint(path: &Path) -> anyhow::Result<RunCheckpoint> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("reading checkpoint {}: {e}", path.display()))?;
    let checkpoint: RunCheckpoint = serde_json::from_str(&contents)
        .map_err(|e| anyhow::anyhow!("parsing checkpoint {}: {e}", path.display()))?;
    if checkpoint.schema_version != CHECKPOINT_SCHEMA_VERSION {
        anyhow::bail!(
            "checkpoint {} has schema_version={}, this runtime supports {}",
            path.display(),
            checkpoint.schema_version,
            CHECKPOINT_SCHEMA_VERSION
        );
    }
    Ok(checkpoint)
}

/// Refuses a cross-role or cross-prompt resume only; it does not defend against a
/// same-role forgery. What it checks and what it cannot: #3894.
pub fn validate_for_resume(
    checkpoint: &RunCheckpoint,
    allowed_tool_names: &[&str],
    fresh_system_message: &str,
) -> anyhow::Result<()> {
    if let Some(pending) = &checkpoint.pending_tool_calls {
        for call in pending {
            if !allowed_tool_names.contains(&call.function.name.as_str()) {
                anyhow::bail!(
                    "RESUME CHECKPOINT REFUSED — pending tool call `{}` names a tool this run \
                     did not grant; refusing to re-execute it (the checkpoint may have been \
                     written under a different, more permissive role or tool set)",
                    call.function.name
                );
            }
        }
    }
    let checkpoint_system = checkpoint
        .messages
        .first()
        .filter(|m| m.role == "system")
        .and_then(|m| m.content.as_deref())
        .unwrap_or("");
    if checkpoint_system != fresh_system_message {
        anyhow::bail!(
            "RESUME CHECKPOINT REFUSED — the checkpoint's system message does not byte-match \
             this run's own system prompt. This is often BENIGN: the role's .md prompt \
             changed, ~/.darkmux/identity.md changed, or this darkmux build differs from the \
             one that wrote the checkpoint — start the dispatch fresh instead of resuming. It \
             can also mean the checkpoint was forged, edited, or written under a different \
             role; if you did not expect the prompt to have changed, treat this checkpoint as \
             untrusted rather than retrying the resume."
        );
    }
    Ok(())
}

/// Recorded just before a call that may change the workspace is dispatched, so a
/// kill mid-call leaves a checkpoint saying it began: #3074.
pub struct ToolStart<'a> {
    pub out_dir: &'a Path,
    pub role_id: &'a str,
    pub messages: &'a [Message],
    pub turns: u32,
    pub total_completion_tokens: u32,
    pub compactions: u32,
    /// This turn's calls not yet recorded, the one about to run first.
    pub pending: &'a [ToolCall],
    /// The `tool_seq` of `pending[0]`.
    pub seq_base: u32,
}

impl ToolStart<'_> {
    /// Best-effort: a failure is logged and the dispatch continues without the marker.
    pub fn write(&self) {
        let Some(head) = self.pending.first() else { return };
        let changes_workspace = Tool::from_name(&head.function.name).is_some_and(Tool::may_change_workspace);
        if !changes_workspace {
            return;
        }
        let snapshot = RunCheckpoint {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            role_id: self.role_id.to_string(),
            messages: self.messages.to_vec(),
            turns: self.turns,
            total_completion_tokens: self.total_completion_tokens,
            compactions: self.compactions,
            pending_hand_back: None,
            pending_tool_calls: Some(self.pending.to_vec()),
            pending_tool_calls_seq_base: self.seq_base,
            pending_head_started: true,
            written_at_unix_ms: unix_ms(),
        };
        if let Err(e) = write_checkpoint(self.out_dir, &snapshot) {
            eprintln!("darkmux-runtime: ⚠ failed to write checkpoint: {e} (continuing without one)");
        }
    }
}

/// `None` for every call a resume should simply dispatch: #3074.
pub fn interrupted_call_notice(checkpoint: &RunCheckpoint, idx: usize, call: &ToolCall) -> Option<String> {
    if idx != 0 || !checkpoint.pending_head_started {
        return None;
    }
    let name = &call.function.name;
    // These two write to the output dir, so their risk is a duplicate record.
    let advice = match Tool::from_name(name) {
        Some(Tool::CreateFinding | Tool::CreateMod) => "the report may already have been recorded \
             and its result was lost. It was NOT re-run. Re-issue it only if you still need \
             it; it may then be recorded twice."
            .to_string(),
        _ => "it may have changed the workspace and its result was lost. It was NOT re-run. \
              Inspect the workspace to see whether its effect is already there, and re-issue \
              the call only if it is not."
            .to_string(),
    };
    Some(format!(
        "[darkmux-runtime] This `{name}` call was interrupted: the run stopped while it was \
         executing, so {advice}"
    ))
}

pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> RunCheckpoint {
        RunCheckpoint {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            role_id: "coder".to_string(),
            messages: vec![Message::system("sys"), Message::user("hi")],
            turns: 1,
            total_completion_tokens: 5,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: None,
            pending_tool_calls_seq_base: 0,
            pending_head_started: false,
            written_at_unix_ms: unix_ms(),
        }
    }

    #[test]
    fn round_trips_through_write_and_read() {
        let out_dir = tempfile::tempdir().unwrap();
        let checkpoint = sample();
        write_checkpoint(out_dir.path(), &checkpoint).unwrap();
        let loaded = read_checkpoint(&checkpoint_file_path(out_dir.path())).unwrap();
        assert_eq!(loaded.turns, 1);
        assert_eq!(loaded.messages.len(), 2);
    }

    #[test]
    fn a_checkpoint_carries_only_what_a_resume_reads() {
        let v = serde_json::to_value(sample()).unwrap();
        for dead in ["total_prompt_tokens", "rest_ms", "rests"] {
            assert!(v.get(dead).is_none(), "{dead} has no reader: {v}");
        }
        assert_eq!(v["total_completion_tokens"], 5);
        let mut old = v;
        old["total_prompt_tokens"] = serde_json::json!(10);
        old["rest_ms"] = serde_json::json!(400);
        old["rests"] = serde_json::json!(1);
        let loaded: RunCheckpoint = serde_json::from_value(old).expect("an older checkpoint still resumes");
        assert_eq!(loaded.total_completion_tokens, 5);
    }

    #[test]
    fn write_is_atomic_no_tmp_file_left_behind() {
        let out_dir = tempfile::tempdir().unwrap();
        write_checkpoint(out_dir.path(), &sample()).unwrap();
        let entries: Vec<_> = std::fs::read_dir(out_dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["checkpoint.json".to_string()]);
    }

    #[test]
    fn read_rejects_mismatched_schema_version() {
        let out_dir = tempfile::tempdir().unwrap();
        let mut checkpoint = sample();
        checkpoint.schema_version = 999;
        write_checkpoint(out_dir.path(), &checkpoint).unwrap();
        let err = read_checkpoint(&checkpoint_file_path(out_dir.path())).unwrap_err();
        assert!(err.to_string().contains("schema_version"));
    }

    #[test]
    fn pending_tool_calls_round_trips() {
        use crate::lmstudio::{FunctionCall, ToolCall};
        let out_dir = tempfile::tempdir().unwrap();
        let mut checkpoint = sample();
        checkpoint.pending_tool_calls = Some(vec![ToolCall {
            id: "call_2".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "bash".into(),
                arguments: r#"{"command":"echo hi"}"#.into(),
            },
            extra_content: None,
        }]);
        write_checkpoint(out_dir.path(), &checkpoint).unwrap();
        let loaded = read_checkpoint(&checkpoint_file_path(out_dir.path())).unwrap();
        let pending = loaded.pending_tool_calls.expect("pending_tool_calls survives round-trip");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "call_2");
        assert_eq!(pending[0].function.name, "bash");
    }

    #[test]
    fn pending_hand_back_round_trips() {
        let ws = tempfile::tempdir().unwrap();
        let mut checkpoint = sample();
        checkpoint.pending_hand_back = Some(PendingHandBack {
            thought: "still thinking".into(),
            answer: String::new(),
            think_closed: false,
            is_reasoning: true,
            carries_own_opener: false,
            unmarked: String::new(),
        });
        write_checkpoint(ws.path(), &checkpoint).unwrap();
        let loaded = read_checkpoint(&checkpoint_file_path(ws.path())).unwrap();
        assert_eq!(
            loaded.pending_hand_back,
            Some(PendingHandBack {
                thought: "still thinking".into(),
                answer: String::new(),
                think_closed: false,
                is_reasoning: true,
                carries_own_opener: false,
                unmarked: String::new(),
            })
        );
    }


    use crate::lmstudio::FunctionCall;

    fn tool_call(name: &str) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall { name: name.into(), arguments: "{}".into() },
            extra_content: None,
        }
    }

    #[test]
    fn validate_for_resume_refuses_a_pending_tool_call_outside_the_allowlist() {
        let mut checkpoint = sample();
        checkpoint.pending_tool_calls = Some(vec![tool_call("bash")]);
        // Same system message, so only the tool allowlist is under test.
        let err = validate_for_resume(&checkpoint, &["read", "edit"], "sys").unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME CHECKPOINT REFUSED"),
            "expected a named RESUME CHECKPOINT REFUSED error, got: {err:#}"
        );
        assert!(format!("{err:#}").contains("bash"), "error should name the offending tool");
    }

    #[test]
    fn validate_for_resume_refuses_when_the_system_message_differs_by_one_byte() {
        let checkpoint = sample(); // system message is "sys"
        let err = validate_for_resume(&checkpoint, &["read", "edit"], "sys!").unwrap_err();
        assert!(
            format!("{err:#}").contains("RESUME CHECKPOINT REFUSED"),
            "expected a named RESUME CHECKPOINT REFUSED error, got: {err:#}"
        );
    }

    #[test]
    fn validate_for_resume_refuses_when_system_message_matches_but_tool_call_does_not() {
        // A matching system prompt alone is not enough.
        let mut checkpoint = sample();
        checkpoint.pending_tool_calls = Some(vec![tool_call("exec")]);
        let err = validate_for_resume(&checkpoint, &["read"], "sys").unwrap_err();
        assert!(format!("{err:#}").contains("RESUME CHECKPOINT REFUSED"));
    }

    #[test]
    fn validate_for_resume_allows_the_happy_path_same_role_same_prompt_allowed_tools() {
        let mut checkpoint = sample();
        checkpoint.pending_tool_calls = Some(vec![tool_call("read")]);
        validate_for_resume(&checkpoint, &["read", "edit", "bash"], "sys")
            .expect("a same-role, same-prompt, allowed-tool checkpoint must resume cleanly");
    }

    #[test]
    fn validate_for_resume_allows_a_clean_turn_boundary_with_no_pending_tool_calls() {
        // No pending calls: the allowlist check has nothing to refuse.
        let checkpoint = sample();
        validate_for_resume(&checkpoint, &[], "sys")
            .expect("no pending tool calls means the allowlist check is a no-op");
    }


    fn tool_start<'a>(out_dir: &'a Path, messages: &'a [Message], pending: &'a [ToolCall]) -> ToolStart<'a> {
        ToolStart {
            out_dir,
            role_id: "coder",
            messages,
            turns: 2,
            total_completion_tokens: 9,
            compactions: 1,
            pending,
            seq_base: 3,
        }
    }

    #[test]
    fn a_checkpoint_without_the_started_marker_reads_as_not_started() {
        let mut v = serde_json::to_value(sample()).unwrap();
        v.as_object_mut().unwrap().remove("pending_head_started");
        let loaded: RunCheckpoint = serde_json::from_value(v).expect("an older checkpoint still resumes");
        assert!(!loaded.pending_head_started);
    }

    #[test]
    fn tool_start_marks_a_workspace_changing_call_as_started() {
        let out_dir = tempfile::tempdir().unwrap();
        let pending = [tool_call("bash"), tool_call("read")];
        tool_start(out_dir.path(), &[Message::system("sys")], &pending).write();
        let loaded = read_checkpoint(&checkpoint_file_path(out_dir.path())).unwrap();
        assert!(loaded.pending_head_started);
        assert_eq!(loaded.pending_tool_calls.unwrap().len(), 2, "the started call stays pending");
        assert_eq!(loaded.pending_tool_calls_seq_base, 3);
        assert_eq!((loaded.turns, loaded.total_completion_tokens, loaded.compactions), (2, 9, 1));
    }

    #[test]
    fn tool_start_writes_nothing_for_a_read_only_call() {
        let out_dir = tempfile::tempdir().unwrap();
        tool_start(out_dir.path(), &[Message::system("sys")], &[tool_call("read")]).write();
        assert!(!checkpoint_file_path(out_dir.path()).exists(), "a replayed read is harmless");
    }

    #[test]
    fn interrupted_call_notice_is_worded_per_tool_kind() {
        let mut checkpoint = sample();
        checkpoint.pending_head_started = true;
        for name in ["bash", "write", "edit"] {
            let notice = interrupted_call_notice(&checkpoint, 0, &tool_call(name)).unwrap();
            assert!(notice.contains("Inspect the workspace"), "{name}: {notice}");
        }
        for name in ["create_finding", "create_mod"] {
            let notice = interrupted_call_notice(&checkpoint, 0, &tool_call(name)).unwrap();
            assert!(!notice.contains("workspace"), "{name}: {notice}");
            assert!(notice.contains("NOT re-run") && notice.contains(name), "{name}: {notice}");
            assert!(notice.contains("recorded twice"), "{name}: {notice}");
        }
    }

    #[test]
    fn interrupted_call_notice_names_only_the_started_head() {
        let mut checkpoint = sample();
        checkpoint.pending_tool_calls = Some(vec![tool_call("bash"), tool_call("bash")]);
        assert!(interrupted_call_notice(&checkpoint, 0, &tool_call("bash")).is_none(), "not started");
        checkpoint.pending_head_started = true;
        let notice = interrupted_call_notice(&checkpoint, 0, &tool_call("bash")).expect("started head");
        assert!(notice.contains("bash") && notice.contains("NOT re-run"), "{notice}");
        assert!(interrupted_call_notice(&checkpoint, 1, &tool_call("bash")).is_none(), "only the head");
    }
}
