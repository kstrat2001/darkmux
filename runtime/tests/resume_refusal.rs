//! Pins `main.rs`'s `validate_for_resume` call site through the real binary, before
//! any network call: #2153.

use std::process::Command;

const SYSTEM_PROMPT: &str = "You are the coder role. Do the task.";

fn write_checkpoint(dir: &std::path::Path, system_message: &str) -> std::path::PathBuf {
    let body = serde_json::json!({
        "schema_version": 3,
        "role_id": "coder",
        "messages": [
            {
                "role": "system",
                "content": system_message,
                "tool_calls": null,
                "tool_call_id": null,
                "name": null,
                "reasoning_content": null,
            },
            {
                "role": "user",
                "content": "do the thing",
                "tool_calls": null,
                "tool_call_id": null,
                "name": null,
                "reasoning_content": null,
            }
        ],
        "turns": 1,
        "total_prompt_tokens": 10,
        "total_completion_tokens": 5,
        "compactions": 0,
        "rest_ms": 0,
        "rests": 0,
        "pending_hand_back": null,
        "pending_tool_calls": null,
        "pending_tool_calls_seq_base": 0,
        "written_at_unix_ms": 0,
    });
    let path = dir.join("checkpoint.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap()).unwrap();
    path
}

#[test]
fn resume_is_refused_when_the_system_message_differs_by_one_trailing_space() {
    let tmp = tempfile::tempdir().unwrap();
    // Only `--system` is compared runtime-side; it differs by one trailing space.
    let checkpoint_path = write_checkpoint(tmp.path(), &format!("{SYSTEM_PROMPT} "));

    let bin = env!("CARGO_BIN_EXE_darkmux-runtime");
    let output = Command::new(bin)
        .args([
            "run",
            "--model",
            "darkmux:does-not-need-to-exist",
            "--system",
            SYSTEM_PROMPT, // no trailing space — one byte different
            "--prompt",
            "do the thing",
            "--resume",
        ])
        .arg(&checkpoint_path)
        .output()
        .expect("spawning darkmux-runtime");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit code 2 on a refused resume; stderr was: {stderr}"
    );
    assert!(
        stderr.contains("RESUME CHECKPOINT REFUSED"),
        "expected stderr to contain the named refusal, got: {stderr}"
    );
    assert!(
        !stderr.contains("connection") && !stderr.contains("host.docker.internal"),
        "the refusal must happen BEFORE any network attempt — stderr suggests a network call \
         was made instead: {stderr}"
    );
}

#[test]
fn resume_succeeds_past_validation_when_the_system_message_matches_exactly() {
    // A matching checkpoint fails on the network, never with the refusal.
    let tmp = tempfile::tempdir().unwrap();
    let checkpoint_path = write_checkpoint(tmp.path(), SYSTEM_PROMPT);

    let bin = env!("CARGO_BIN_EXE_darkmux-runtime");
    let output = Command::new(bin)
        .args([
            "run",
            "--model",
            "darkmux:does-not-need-to-exist",
            "--system",
            SYSTEM_PROMPT,
            "--prompt",
            "do the thing",
            "--resume",
        ])
        .arg(&checkpoint_path)
        .output()
        .expect("spawning darkmux-runtime");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("RESUME CHECKPOINT REFUSED"),
        "a byte-identical system message must pass validate_for_resume; stderr was: {stderr}"
    );
}
