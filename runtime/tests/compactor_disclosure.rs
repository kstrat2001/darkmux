//! The runtime binary prints the unset-compactor disclosure before any network call:
//! #2604. `--base-url http://127.0.0.1:1` is a dead port.

use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_darkmux-runtime")
}

/// Threshold-only mode is the gap the widened gate closes: #2604.
#[test]
fn threshold_only_mode_discloses_the_unset_compactor() {
    let output = Command::new(bin())
        .args([
            "run",
            "--model",
            "darkmux:does-not-need-to-exist",
            "--system",
            "You are a test.",
            "--prompt",
            "hello",
            "--compact-threshold-tokens",
            "30000",
            "--base-url",
            "http://127.0.0.1:1",
            "--no-stream",
        ])
        .output()
        .expect("spawning darkmux-runtime");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no compactor is configured for this dispatch"),
        "threshold-only mode (no --context-window) must still disclose the unset compactor — \
         this is exactly the MUST FIX 1 (second review round) gap: stderr was: {stderr}"
    );
    assert!(
        stderr.to_ascii_lowercase().contains("compaction is off"),
        "disclosure must say plainly that compaction is off: {stderr}"
    );
    assert!(
        stderr.contains("30000"),
        "disclosure must name the actual threshold when no window is known: {stderr}"
    );
}

/// A window with no compactor: kept beside the threshold-only case: #2604.
#[test]
fn context_window_mode_discloses_the_unset_compactor() {
    let output = Command::new(bin())
        .args([
            "run",
            "--model",
            "darkmux:does-not-need-to-exist",
            "--system",
            "You are a test.",
            "--prompt",
            "hello",
            "--context-window",
            "101000",
            "--base-url",
            "http://127.0.0.1:1",
            "--no-stream",
        ])
        .output()
        .expect("spawning darkmux-runtime");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no compactor is configured for this dispatch"),
        "a real context window with no compactor bound must disclose: stderr was: {stderr}"
    );
    assert!(
        stderr.contains("101000"),
        "disclosure must name the actual context window: {stderr}"
    );
}

#[test]
fn bound_compactor_stays_silent() {
    let output = Command::new(bin())
        .args([
            "run",
            "--model",
            "darkmux:does-not-need-to-exist",
            "--system",
            "You are a test.",
            "--prompt",
            "hello",
            "--compact-threshold-tokens",
            "30000",
            "--compactor-model",
            "darkmux:qwen3-4b-instruct-2507",
            "--base-url",
            "http://127.0.0.1:1",
            "--no-stream",
        ])
        .output()
        .expect("spawning darkmux-runtime");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("no compactor is configured for this dispatch"),
        "a bound compactor must never trigger the unset-compactor disclosure: stderr was: \
         {stderr}"
    );
    // Reaching the transport (exit 1) proves the negative control did not pass on a
    // parse failure: #2604.
    assert_eq!(
        output.status.code(),
        Some(1),
        "the run must reach the transport (a dead-port connection failure) for the silence \
         above to mean anything — a non-1 exit means argument parsing itself failed before the \
         disclosure was ever reachable: stderr was: {stderr}"
    );
}
