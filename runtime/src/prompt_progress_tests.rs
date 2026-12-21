//! Prefill progress from the stream (`: keepalive <processed>/<total>`) reaches the
//! trajectory: #3210.

use super::*;
use crate::lmstudio::{ChatRequest, LmStudioClient, Message};
use crate::test_support::sse_server_scripted;
use crate::trajectory::Trajectory;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(100);

fn chunk(content: &str, finish: Option<&str>) -> String {
    serde_json::json!({
        "id": "c",
        "choices": [{ "index": 0, "delta": { "content": content }, "finish_reason": finish }],
    })
    .to_string()
}

fn events(ws: &std::path::Path) -> Vec<serde_json::Value> {
    let path = ws.join(".darkmux-runtime").join("trajectory.jsonl");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The proof-of-work clock starts `aged` in the past; returns it after the turn.
fn run(script: Vec<(Duration, String)>, ws: &std::path::Path, aged: Duration) -> Instant {
    run_with_warning(script, ws, aged).0
}

/// The soft-warning flag starts `true`: a warning already fired in this window.
fn run_with_warning(
    script: Vec<(Duration, String)>,
    ws: &std::path::Path,
    aged: Duration,
) -> (Instant, bool) {
    let client = LmStudioClient::with_base_url_and_read_timeout(
        sse_server_scripted(script),
        Duration::from_secs(10),
    );
    let request = ChatRequest {
        model: "m".into(),
        messages: vec![Message::user("hi")],
        tools: Vec::new(),
        tool_choice: None,
        temperature: 0.0,
        max_tokens: None,
        response_format: None,
    };
    let mut trajectory = Trajectory::open(ws);
    let mut proof = Instant::now() - aged;
    let mut warned = true;
    run_streaming_turn(
        &client,
        &request,
        1,
        &mut trajectory,
        &mut proof,
        &mut warned,
        Watch {
            interval: 1000,
            carried: "",
            tick: TICK,
        },
    )
    .expect("the stream completes");
    (proof, warned)
}

fn mlx_capture() -> Vec<(Duration, String)> {
    let mut script: Vec<(Duration, String)> = [512, 1024, 1536, 2048, 2512, 2516]
        .iter()
        .map(|n| (Duration::from_millis(10), format!(": keepalive {n}/2516")))
        .collect();
    script.push((Duration::ZERO, chunk("Hi", None)));
    script.push((Duration::ZERO, chunk("", Some("stop"))));
    script
}

#[test]
#[serial_test::serial]
fn each_mlx_keepalive_line_is_written_as_prompt_progress_before_the_first_chunk() {
    let ws = tempfile::Builder::new()
        .prefix("prompt-progress")
        .tempdir()
        .unwrap();
    run(mlx_capture(), ws.path(), Duration::ZERO);
    let evs = events(ws.path());
    let progress: Vec<(u64, u64)> = evs
        .iter()
        .filter(|e| e["type"] == "model.prompt.progress")
        .map(|e| {
            (
                e["processed"].as_u64().unwrap(),
                e["total"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        progress,
        vec![
            (512, 2516),
            (1024, 2516),
            (1536, 2516),
            (2048, 2516),
            (2512, 2516),
            (2516, 2516)
        ]
    );
    assert!(evs
        .iter()
        .filter(|e| e["type"] == "model.prompt.progress")
        .all(|e| e["seq"] == 1));
    let last_progress = evs
        .iter()
        .rposition(|e| e["type"] == "model.prompt.progress")
        .unwrap();
    let first_partial = evs
        .iter()
        .position(|e| e["type"] == "model.partial")
        .expect("the chunk was read");
    assert!(
        last_progress < first_partial,
        "progress comes before the first chunk: {evs:?}"
    );
}

/// The stream carries no chunk, so only the progress line can reset the clock.
#[test]
#[serial_test::serial]
fn an_advancing_prefill_resets_the_runtimes_inactivity_clock() {
    let ws = tempfile::Builder::new()
        .prefix("prompt-progress")
        .tempdir()
        .unwrap();
    let hour = Duration::from_secs(3600);
    let proof = run(
        vec![(Duration::ZERO, ": keepalive 5/10".to_string())],
        ws.path(),
        hour,
    );
    assert!(
        proof.elapsed() < hour / 2,
        "the progress line did not count as proof of work"
    );
}

#[test]
#[serial_test::serial]
fn a_progress_report_that_did_not_advance_is_not_proof_of_work() {
    let ws = tempfile::Builder::new()
        .prefix("prompt-progress")
        .tempdir()
        .unwrap();
    let hour = Duration::from_secs(3600);
    let proof = run(
        vec![(Duration::ZERO, ": keepalive 0/10".to_string())],
        ws.path(),
        hour,
    );
    assert!(
        proof.elapsed() >= hour,
        "a zero report reset the inactivity clock"
    );
}

#[test]
#[serial_test::serial]
fn an_unknown_comment_line_writes_no_progress() {
    let ws = tempfile::Builder::new()
        .prefix("prompt-progress")
        .tempdir()
        .unwrap();
    run(
        vec![
            (Duration::ZERO, ": OPENROUTER PROCESSING".to_string()),
            (Duration::ZERO, chunk("ok", Some("stop"))),
        ],
        ws.path(),
        Duration::ZERO,
    );
    assert!(!events(ws.path())
        .iter()
        .any(|e| e["type"] == "model.prompt.progress"));
}

/// Why: #3286.
#[test]
#[serial_test::serial]
fn a_repeated_count_does_not_reset_the_inactivity_clock() {
    let ws = tempfile::Builder::new()
        .prefix("prompt-progress")
        .tempdir()
        .unwrap();
    let hour = Duration::from_secs(3600);
    let gap = Duration::from_millis(300);
    let proof = run(
        vec![
            (Duration::ZERO, ": keepalive 512/2516".to_string()),
            (gap, ": keepalive 512/2516".to_string()),
        ],
        ws.path(),
        hour,
    );
    assert!(
        proof.elapsed() < hour / 2,
        "the first report advanced and must reset the clock"
    );
    assert!(
        proof.elapsed() >= gap - Duration::from_millis(50),
        "the repeat 300 ms later reset the clock: {:?}",
        proof.elapsed()
    );
}

/// Why: #3286.
#[test]
#[serial_test::serial]
fn an_advancing_report_re_arms_the_soft_warning_and_a_repeat_does_not() {
    let ws = tempfile::Builder::new()
        .prefix("prompt-progress")
        .tempdir()
        .unwrap();
    let (_, warned) = run_with_warning(
        vec![(Duration::ZERO, ": keepalive 5/10".to_string())],
        ws.path(),
        Duration::ZERO,
    );
    assert!(
        !warned,
        "an advancing report must clear the fired soft warning"
    );
    let ws = tempfile::Builder::new()
        .prefix("prompt-progress")
        .tempdir()
        .unwrap();
    let (_, warned) = run_with_warning(
        vec![(Duration::ZERO, ": keepalive 0/10".to_string())],
        ws.path(),
        Duration::ZERO,
    );
    assert!(
        warned,
        "a report that did not advance cleared the soft warning"
    );
}
