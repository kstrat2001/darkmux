//! (#3136) Characterization tests for the agent loop: what `run_with_sleeper`
//! DOES, end to end, on each path that matters, pinned as a golden trace.
//!
//! These were written against the loop BEFORE it was split into deciders and
//! committed alone, so the split is checked against the behavior it started
//! from rather than against a reading of it. A trace is everything the loop
//! makes observable: the terminal outcome, the final message thread, every
//! rest it took, every request it sent (how many tokens it allowed and which
//! roles it carried), the checkpoint it left on disk, and every trajectory
//! record it wrote. Only timestamps are dropped, because they are the one
//! thing that differs between two runs of the same script.
//!
//! The goldens live in `runtime/testdata/loop-characterization/`. To accept a
//! deliberate behavior change, rerun with `DARKMUX_BLESS_LOOP_TRACES=1` and
//! review the diff of the golden files: a changed trace is a changed behavior.
//!
//! Rules that are only about one decision (when to rest, which bound a call
//! carries, when a budget escalates) are tested in `loop_deciders_tests.rs`;
//! what stays here is the loop wiring that connects them. Six traces written
//! with this file were about one rule each and moved to that rule's table
//! once the split landed: `max_turns` and the cumulative cap
//! (`budget_stop_table`), the context-overflow error (`length_effect_table`),
//! malformed names (`tally_dispatch_table`), the generation budget
//! (`draw_generation_budget_table`, `checkpoint_remedy_table`) and the
//! compaction bound (`compaction_bounds_table`). Their wiring is still
//! exercised end to end by the older loop tests in `loop_runner.rs`, each
//! red-proven by a mutation of its effect when they moved.
#![allow(clippy::too_many_arguments)]

use super::tests::chat_response_json;
use super::*;
use crate::lmstudio::{LmStudioClient, Message};
use crate::tools::Tool;
use crate::trajectory::Trajectory;

const JSON: &str = "application/json";

/// `(delay before answering, content type, body)`.
type Reply = (std::time::Duration, &'static str, String);
const NOW: std::time::Duration = std::time::Duration::ZERO;
const SSE: &str = "text/event-stream";

/// One scripted run of the loop. Every field defaults to the plainest run
/// (`Scenario::new`), so each test names only what its path needs.
struct Scenario {
    name: &'static str,
    replies: Vec<Reply>,
    initial: Vec<Message>,
    tools: Vec<Tool>,
    cfg: compaction::CompactionConfig,
    streaming: bool,
    max_turns: Option<u32>,
    max_cumulative_tokens: Option<u32>,
    max_tokens_per_call: Option<u32>,
    reasoning_interval: Option<u32>,
    generation_interval: Option<u32>,
    max_stall_recoveries: Option<u32>,
    resume_from: Option<checkpoint::RunCheckpoint>,
    turn_delay_ms: Option<&'static str>,
    inactivity_secs: Option<&'static str>,
    pace: Option<&'static str>,
    /// (#3833) What the endpoint does with a trailing assistant message.
    assistant_prefill: crate::cut_turn::AssistantPrefill,
}

impl Scenario {
    fn new(name: &'static str, replies: Vec<Reply>) -> Self {
        Self {
            name,
            replies,
            initial: vec![Message::system("test system"), Message::user("do the task")],
            tools: vec![Tool::Read, Tool::Edit],
            cfg: compaction::CompactionConfig::never_compact(),
            streaming: false,
            max_turns: Some(20),
            max_cumulative_tokens: None,
            max_tokens_per_call: None,
            reasoning_interval: None,
            generation_interval: Some(u32::MAX),
            max_stall_recoveries: None,
            resume_from: None,
            turn_delay_ms: None,
            inactivity_secs: None,
            pace: None,
            assistant_prefill: Default::default(),
        }
    }
}

/// Records each rest, and lifts any pace pause on every rest so a paused
/// scenario resumes on the next poll instead of waiting out the ceiling.
struct ScriptSleeper {
    calls: std::cell::RefCell<Vec<u64>>,
    out_dir: std::path::PathBuf,
}

impl TurnSleeper for ScriptSleeper {
    fn sleep(&self, ms: u64) {
        self.calls.borrow_mut().push(ms);
        let pace = pace::pace_file_path(&self.out_dir);
        if pace.exists() {
            std::fs::write(pace, r#"{"pause": false}"#).unwrap();
        }
    }
}

fn reply(
    content: Option<&str>,
    tool_calls: Option<serde_json::Value>,
    finish: &str,
    prompt: u32,
    completion: u32,
) -> Reply {
    (NOW, JSON, chat_response_json(content, tool_calls, finish, prompt, completion).to_string())
}

fn calls(names_and_args: &[(&str, &str)]) -> serde_json::Value {
    serde_json::Value::Array(
        names_and_args
            .iter()
            .enumerate()
            .map(|(i, (name, args))| {
                serde_json::json!({
                    "id": format!("call_{i}"),
                    "type": "function",
                    "function": { "name": name, "arguments": args },
                })
            })
            .collect(),
    )
}

const READ_X: &str = r#"{"path":"/workspace/x.txt","offset":1,"limit":1}"#;

fn read_x() -> serde_json::Value {
    calls(&[("read", READ_X)])
}

/// An SSE body whose text arrives on `field` (`content` or
/// `reasoning_content`), then a terminal chunk with `finish` and usage.
fn sse(field: &str, pieces: &[&str], finish: &str, completion: u32) -> Reply {
    let deltas: Vec<serde_json::Value> = pieces.iter().map(|p| serde_json::json!({ field: p })).collect();
    sse_deltas(&deltas, finish, completion)
}

/// An SSE body that sends each of `deltas` as one chunk's `delta`, then a
/// terminal chunk with `finish` and usage.
fn sse_deltas(deltas: &[serde_json::Value], finish: &str, completion: u32) -> Reply {
    let mut out = String::new();
    for d in deltas {
        out.push_str(&format!("data: {}\n\n", serde_json::json!({"id":"c","choices":[{"index":0,"delta":d}]})));
    }
    out.push_str(&format!(
        "data: {}\n\n",
        serde_json::json!({
            "id":"c",
            "choices":[{"index":0,"delta":{},"finish_reason":finish}],
            "usage":{"prompt_tokens":100,"completion_tokens":completion,
                     "total_tokens":100+completion}
        })
    ));
    out.push_str("data: [DONE]\n\n");
    (NOW, SSE, out)
}

fn clear_env() {
    for var in [
        "DARKMUX_INACTIVITY_TIMEOUT_SECONDS",
        "DARKMUX_INACTIVITY_TIMEOUT_SECONDS_SOURCE",
        "DARKMUX_TURN_DELAY_MS",
        "DARKMUX_FEEDBACK_INJECTION",
        "DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY",
        "DARKMUX_MAX_PAUSE_MS",
    ] {
        std::env::remove_var(var);
    }
}

fn short(s: &str) -> String {
    let flat: String = s.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
    let head: String = flat.chars().take(48).collect();
    if flat.chars().count() > 48 {
        format!("{head}…")
    } else {
        head
    }
}

fn render_message(m: &Message) -> String {
    let content = m.content.as_deref().unwrap_or("");
    let calls = m.tool_calls.as_ref().map(|t| t.len()).unwrap_or(0);
    format!("{} chars={} calls={} {:?}", m.role, content.chars().count(), calls, short(content))
}

fn render_request(i: usize, body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let roles: Vec<&str> = v["messages"]
        .as_array()
        .map(|a| a.iter().map(|m| m["role"].as_str().unwrap_or("?")).collect())
        .unwrap_or_default();
    format!(
        "#{i} model={} max_tokens={} stream={} roles=[{}]",
        v["model"], v["max_tokens"], v["stream"], roles.join(",")
    )
}

fn render_events(out_dir: &std::path::Path) -> Vec<String> {
    let path = out_dir.join(".darkmux-runtime").join("trajectory.jsonl");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let mut v: serde_json::Value = serde_json::from_str(line).unwrap();
            if let Some(obj) = v.as_object_mut() {
                obj.remove("ts");
            }
            // (#3112) Rendered in one key order, so the goldens read the same
            // under the darkmux build's `preserve_order` (the bytes the file
            // holds are pinned by the repo root's `tests/runtime_parity.rs`).
            crate::key_order::sorted(v).to_string()
        })
        .collect()
}

/// The last checkpoint the run left on disk, without its timestamp: what a
/// resume after a kill at the end of the run would start from.
fn render_checkpoint(out_dir: &std::path::Path) -> String {
    let Ok(body) = std::fs::read_to_string(checkpoint::checkpoint_file_path(out_dir)) else {
        return "none".into();
    };
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let roles: Vec<&str> = v["messages"]
        .as_array()
        .map(|a| a.iter().map(|m| m["role"].as_str().unwrap_or("?")).collect())
        .unwrap_or_default();
    format!(
        "turns={} tokens={} compactions={} hand_back={} pending={} seq_base={} head_started={} roles=[{}]",
        v["turns"],
        v["total_completion_tokens"],
        v["compactions"],
        !v["pending_hand_back"].is_null(),
        v["pending_tool_calls"].as_array().map(|a| a.len()).unwrap_or(0),
        v["pending_tool_calls_seq_base"],
        v["pending_head_started"],
        roles.join(","),
    )
}

/// What one scripted run left behind.
struct Ran {
    name: &'static str,
    result: Result<LoopOutcome>,
    sleeps: Vec<u64>,
    /// Every request body the server received, in order.
    requests: Vec<String>,
    out_dir: tempfile::TempDir,
}

/// Run `s` against its script.
fn run_scenario(s: Scenario) -> Ran {
    clear_env();
    if let Some(ms) = s.turn_delay_ms {
        std::env::set_var("DARKMUX_TURN_DELAY_MS", ms);
    }
    if let Some(secs) = s.inactivity_secs {
        std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", secs);
    }
    let (base, requests) = crate::test_support::json_server_sequenced(s.replies);
    let client = LmStudioClient::with_base_url(base).with_assistant_prefill(s.assistant_prefill);
    let tmp = tempfile::Builder::new().prefix("loop-char").tempdir().unwrap();
    if let Some(body) = s.pace {
        std::fs::write(pace::pace_file_path(tmp.path()), body).unwrap();
    }
    let sleeper = ScriptSleeper { calls: Default::default(), out_dir: tmp.path().to_path_buf() };
    let mut traj = Trajectory::open(tmp.path());
    let result = run_with_sleeper(
        &client,
        &client,
        "test-model",
        s.initial,
        &s.tools,
        &mut traj,
        s.streaming,
        &s.cfg,
        s.max_turns,
        s.max_cumulative_tokens,
        s.max_tokens_per_call,
        s.reasoning_interval,
        s.generation_interval,
        s.max_stall_recoveries,
        std::collections::BTreeMap::new(),
        None,
        tmp.path(),
        "test-role",
        s.resume_from,
        &sleeper,
    );
    drop(traj);
    clear_env();
    let sleeps = sleeper.calls.borrow().clone();
    let requests = requests.lock().unwrap().clone();
    Ran { name: s.name, result, sleeps, requests, out_dir: tmp }
}

/// Run `s` and render everything it made observable.
fn trace(s: Scenario) -> String {
    let Ran { name, result, sleeps, requests: sent, out_dir: tmp } = run_scenario(s);
    let mut out = vec![format!("scenario: {name}")];
    match &result {
        Ok(o) => {
            out.push(format!("outcome: {:?}", o.terminal_reason));
            out.push(format!("final_answer: {:?}", o.final_answer.as_deref().map(short)));
            out.push(format!("turn_delay_effective_ms: {}", o.turn_delay_effective_ms));
            out.push(format!("failed_to_run: {}", o.failed_to_run.len()));
            out.push("messages:".into());
            out.extend(o.messages.iter().map(|m| format!("  {}", render_message(m))));
        }
        Err(e) => out.push(format!("outcome: Err({})", short(&e.to_string()))),
    }
    out.push(format!("sleeps: {sleeps:?}"));
    out.push("requests:".into());
    out.extend(sent.iter().enumerate().map(|(i, b)| format!("  {}", render_request(i + 1, b))));
    out.push(format!("checkpoint: {}", render_checkpoint(tmp.path())));
    out.push("events:".into());
    out.extend(render_events(tmp.path()).into_iter().map(|e| format!("  {e}")));
    mask_generated_call_ids(&(out.join("\n") + "\n"))
}

/// A promoted plain-text call gets a generated id (`call_<16 hex>_<n>`) that
/// differs on every run; it is masked so the trace keeps the shape of the id.
fn mask_generated_call_ids(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("call_") {
        out.push_str(&rest[..at + 5]);
        rest = &rest[at + 5..];
        let hex = rest.as_bytes().iter().take(16).filter(|b| b.is_ascii_hexdigit()).count();
        if hex == 16 && rest.as_bytes().get(16) == Some(&b'_') {
            out.push_str("<generated>");
            rest = &rest[16..];
        }
    }
    out.push_str(rest);
    out
}

/// Compare against the golden, or write it when blessing.
fn assert_golden(s: Scenario) {
    let name = s.name;
    let actual = trace(s);
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/loop-characterization")
        .join(format!("{name}.trace"));
    if std::env::var("DARKMUX_BLESS_LOOP_TRACES").is_ok() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("no golden at {}; bless it first", path.display()));
    if actual != expected {
        let first = actual
            .lines()
            .zip(expected.lines())
            .position(|(a, e)| a != e)
            .unwrap_or_else(|| actual.lines().count().min(expected.lines().count()));
        panic!(
            "trace of `{name}` changed at line {}:\n  expected: {}\n  actual:   {}\n\nfull actual trace:\n{actual}",
            first + 1,
            expected.lines().nth(first).unwrap_or("<end>"),
            actual.lines().nth(first).unwrap_or("<end>"),
        );
    }
}

fn compaction_cfg(bail: Option<u32>) -> compaction::CompactionConfig {
    compaction::CompactionConfig {
        compactor_context_window: None,
        threshold_tokens: 1000,
        compactor_model: Some("test-compactor".to_string()),
        threshold_ratio: None,
        context_window: None,
        strategy: compaction::CompactionStrategy::Narrative,
        bail_after_compactions: bail,
        custom_instructions: None,
    }
}

fn padded_thread() -> Vec<Message> {
    let mut initial = vec![Message::system("test system"), Message::user("seed")];
    let pad = "context detail that occupies transcript space ".repeat(6);
    for i in 0..3 {
        initial.push(Message::user(format!("padding user {i}: {pad}")));
        initial.push(Message::assistant(format!("padding assistant {i}: {pad}")));
    }
    initial
}

const SUMMARY: &str = "Summary: the assistant repeatedly issued a read tool call against the \
     workspace file and inspected the returned contents. No decisions were \
     finalized and no files were modified. The next concrete action is to \
     continue reading and then act on what the file contains.";

// ─── terminal paths ──────────────────────────────────────────────────────

#[test]
#[serial_test::serial]
fn stop_on_the_first_turn() {
    assert_golden(Scenario::new("stop_first_turn", vec![reply(Some("done"), None, "stop", 100, 5)]));
}

#[test]
#[serial_test::serial]
fn tool_turns_then_stop_rest_between_turns() {
    let mut s = Scenario::new(
        "tools_then_stop_with_rest",
        vec![
            reply(None, Some(read_x()), "tool_calls", 100, 20),
            reply(None, Some(read_x()), "tool_calls", 120, 20),
            reply(Some("done"), None, "stop", 140, 5),
        ],
    );
    s.turn_delay_ms = Some("500");
    assert_golden(s);
}

#[test]
#[serial_test::serial]
fn an_unexpected_finish_reason_is_an_error() {
    assert_golden(Scenario::new(
        "unexpected_finish_reason",
        vec![reply(Some("filtered"), None, "content_filter", 100, 5)],
    ));
}

// ─── pacing ──────────────────────────────────────────────────────────────

#[test]
#[serial_test::serial]
fn a_pace_pause_parks_then_resumes() {
    let mut s = Scenario::new(
        "pace_pause",
        vec![
            reply(None, Some(read_x()), "tool_calls", 100, 20),
            reply(Some("done"), None, "stop", 120, 5),
        ],
    );
    s.pace = Some(r#"{"pause": true, "reason": "thermal", "state": "serious"}"#);
    assert_golden(s);
}

/// The one scenario that spends real time: the soft inactivity warning is
/// read off a real clock, at a one-second budget, so the first model call
/// takes just over a second and its failed tool call proves no work.
#[test]
#[serial_test::serial]
fn a_call_past_the_soft_inactivity_threshold_queues_the_warning() {
    let mut slow = reply(None, Some(read_x()), "tool_calls", 100, 20);
    slow.0 = std::time::Duration::from_millis(1_100);
    let mut s = Scenario::new("inactivity_soft_warning", vec![slow, reply(Some("done"), None, "stop", 120, 5)]);
    s.inactivity_secs = Some("1");
    assert_golden(s);
}

// ─── tool calls and their detectors ──────────────────────────────────────

#[test]
#[serial_test::serial]
fn repeated_failing_calls_fire_the_cycle_and_cascade_nudges() {
    let mut replies: Vec<_> = (0..4).map(|i| reply(None, Some(read_x()), "tool_calls", 100 + i, 20)).collect();
    replies.push(reply(Some("done"), None, "stop", 200, 5));
    assert_golden(Scenario::new("cycle_and_cascade", replies));
}

/// (#3707) A model that repeats one call and gets one result, with nothing
/// else in between, is ended with `escalation_cycle_unbroken` on the call
/// that reaches [`crate::cycle_detector::UNBROKEN_REPEAT_LIMIT`], not left to
/// run to `max_turns`. Measured live before this: 298 and 3,604 identical
/// calls in a row, each run stopped by hand.
#[test]
#[serial_test::serial]
fn an_unbroken_repeat_of_one_call_escalates() {
    let limit = crate::cycle_detector::UNBROKEN_REPEAT_LIMIT as u32;
    let replies: Vec<_> = (0..limit + 5).map(|i| reply(None, Some(read_x()), "tool_calls", 100 + i, 20)).collect();
    let mut s = Scenario::new("unbroken_repeat", replies);
    s.max_turns = Some(limit + 3);
    let ran = run_scenario(s);
    let outcome = ran.result.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outcome.terminal_reason, TerminalReason::EscalationTriggered(EscalationReason::CycleUnbroken));
    assert_eq!(ran.requests.len(), limit as usize, "the run ends after the call that reaches the limit, with no further model call");
    let escalations =
        render_events(ran.out_dir.path()).iter().filter(|e| e.contains("\"dispatch.escalation.triggered\"")).count();
    assert_eq!(escalations, 1, "the escalation is recorded once");
}

/// (#3707 review) Identical calls inside ONE turn are not a stuck run: the
/// warning has not reached the model yet. A turn of ten identical reads,
/// then a stop, ends as `Stop`.
#[test]
#[serial_test::serial]
fn identical_calls_in_one_turn_do_not_end_the_run() {
    let ten = calls(&[("read", READ_X); crate::cycle_detector::UNBROKEN_REPEAT_LIMIT]);
    let replies = vec![reply(None, Some(ten), "tool_calls", 100, 20), reply(Some("done"), None, "stop", 200, 5)];
    let ran = run_scenario(Scenario::new("one_turn_duplicates", replies));
    let outcome = ran.result.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    assert_eq!(ran.requests.len(), 2);
}

#[test]
#[serial_test::serial]
fn three_edits_to_one_file_fire_the_cadence_nudge() {
    let edit = r#"{"path":"/workspace/a.rs","old_string":"a","new_string":"b"}"#;
    let mut replies: Vec<_> =
        (0..3).map(|i| reply(None, Some(calls(&[("edit", edit)])), "tool_calls", 100 + i, 20)).collect();
    replies.push(reply(Some("done"), None, "stop", 200, 5));
    assert_golden(Scenario::new("cadence_drift", replies));
}

#[test]
#[serial_test::serial]
fn empty_tool_calls_recover_then_escalate() {
    let replies = (0..3).map(|i| reply(None, Some(serde_json::json!([])), "tool_calls", 100 + i, 20)).collect();
    assert_golden(Scenario::new("empty_tool_calls", replies));
}

// ─── an endpoint that refuses the model's tool call (#3839) ─────────────

/// What Genie 0.4.0 sent for a call naming a tool the request did not offer.
const UNOFFERED_CALL: &str = "The model called 'read_file' which is not among the offered tools";
/// What it sent for a call it could not parse.
const MALFORMED_CALL: &str = "The model produced a malformed tool call: parameter 'offset' appears more than once";

/// An SSE body that streams `pieces` as content, then ends with the server's
/// error event and no `[DONE]`, as Genie does when it refuses a tool call.
fn sse_error_event(message: &str, pieces: &[&str]) -> Reply {
    let deltas: Vec<serde_json::Value> = pieces.iter().map(|p| serde_json::json!({ "content": p })).collect();
    sse_error_after(&deltas, message)
}

/// An SSE body that sends each of `deltas` as one chunk's `delta`, then the
/// server's error event and no `[DONE]`.
fn sse_error_after(deltas: &[serde_json::Value], message: &str) -> Reply {
    let mut out = String::new();
    for d in deltas {
        out.push_str(&format!("data: {}\n\n", serde_json::json!({"id":"c","choices":[{"index":0,"delta":d}]})));
    }
    out.push_str(&format!("data: {}\n\n", serde_json::json!({ "error": { "message": message } })));
    (NOW, SSE, out)
}

fn streaming(name: &'static str, replies: Vec<Reply>) -> Scenario {
    let mut s = Scenario::new(name, replies);
    s.streaming = true;
    s
}

/// (#3839 review) A run that hit `max_turns` on refused turns folds to those
/// turns, and their calls are counted as calls that never ran, in the bucket
/// LM Studio's shape of the same output (a structured call naming
/// `read_file`, not a darkmux tool) takes, or in the unparsed one.
#[test]
#[serial_test::serial]
fn refused_turns_fold_as_turns_with_calls_that_never_ran() {
    let mut s = streaming(
        "refused_turns_fold",
        vec![sse_error_event(UNOFFERED_CALL, &[]), sse_error_event(MALFORMED_CALL, &[])],
    );
    s.max_turns = Some(2);
    let ran = run_scenario(s);
    let outcome = ran.result.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outcome.terminal_reason, TerminalReason::MaxTurns);
    let fold = crate::trajectory::recorded(ran.out_dir.path());
    assert_eq!(fold.turns(), 2, "both refused turns counted against max_turns, so both are turns");
    assert_eq!((fold.tool_calls_invalid_name, fold.tool_calls_ungranted, fold.tool_calls_unparsed), (1, 0, 1));
}

/// (#3839 review) A refused call's own reasoning is recorded as any call's
/// is (the separate field, and closed inline blocks), so the trajectory
/// shows what the model was thinking when it wrote the call.
#[test]
#[serial_test::serial]
fn a_refused_calls_reasoning_is_recorded() {
    assert_golden(streaming(
        "endpoint_refusal_reasoning",
        vec![
            sse_error_after(
                &[
                    serde_json::json!({ "reasoning_content": "I need the file, so I will read it." }),
                    serde_json::json!({ "content": "<think>call read_file on x.txt</think>Reading." }),
                ],
                UNOFFERED_CALL,
            ),
            sse("content", &["done"], "stop", 5),
        ],
    ));
}

/// (#3839 review) The refused call opens a new turn, so whatever a salvaged
/// turn before it had banked is that earlier turn's and is not handed over
/// when the refusals escalate: as on an endpoint that returns the calls, where
/// the next call's `turn.begin` drops it the same way.
#[test]
#[serial_test::serial]
fn refusals_after_a_salvage_do_not_hand_over_the_earlier_turns_banked_text() {
    let read = serde_json::json!({"tool_calls":[{"index":0,"id":"call_0","type":"function",
        "function":{"name":"read","arguments":READ_X}}]});
    let mut replies = vec![
        sse("content", &[BANKED], "length", 500),
        sse_deltas(&[serde_json::json!({ "content": "cut while calling" }), read], "length", 500),
    ];
    replies.extend((0..MAX_CONSECUTIVE_MALFORMED_TURNS).map(|_| sse_error_event(UNOFFERED_CALL, &[])));
    let mut s = streaming("refusals_after_salvage", replies);
    s.tools = vec![Tool::Read];
    s.max_tokens_per_call = Some(500);
    let ran = run_scenario(s);
    let outcome = ran.result.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        outcome.terminal_reason,
        TerminalReason::EscalationTriggered(EscalationReason::MalformedToolCallsExhausted)
    );
    assert_eq!(ran.requests.len(), 5, "checkpoint, salvage, then three refusals");
    assert_eq!(outcome.final_answer, None, "the salvaged turn's banked text belongs to that turn");
}

/// The refused turn ends; the next request carries the note quoting the
/// server, and the dispatch goes on to finish.
#[test]
#[serial_test::serial]
fn a_refused_tool_call_ends_the_turn_and_the_next_turn_is_retried_with_the_servers_message() {
    assert_golden(streaming(
        "endpoint_refused_tool_call",
        vec![sse_error_event(UNOFFERED_CALL, &["Let me read."]), sse("content", &["done"], "stop", 5)],
    ));
}

/// Any other error event mid-stream ends the dispatch, as it always has.
#[test]
#[serial_test::serial]
fn an_unrelated_error_event_still_ends_the_dispatch() {
    assert_golden(streaming("endpoint_error_event_fatal", vec![sse_error_event("model not loaded", &[])]));
}

/// A refusal on every turn reaches the malformed-turn bound and escalates,
/// naming that bound, after exactly that many requests.
#[test]
#[serial_test::serial]
fn refusals_on_consecutive_turns_escalate_at_the_malformed_turn_bound() {
    let replies = (0..MAX_CONSECUTIVE_MALFORMED_TURNS).map(|_| sse_error_event(MALFORMED_CALL, &[])).collect();
    assert_golden(streaming("endpoint_refusals_escalate", replies));
}

/// A refusal mid-checkpoint keeps the turn's banked work: the prefill stays
/// in place with the note after it, the next call continues the same turn,
/// and the deliverable is the banked text plus the conclusion.
#[test]
#[serial_test::serial]
fn a_refusal_mid_checkpoint_keeps_the_banked_turn() {
    let mut s = streaming(
        "endpoint_refusal_mid_checkpoint",
        vec![
            sse("content", &[BANKED], "length", 500),
            sse_error_event(MALFORMED_CALL, &[]),
            sse("content", &["ends here."], "stop", 5),
        ],
    );
    s.max_tokens_per_call = Some(500);
    assert_golden(s);
}

/// A refusal counts against the SAME bound as a turn of only invalid names
/// (LM Studio's shape of the same model output), and a turn that ran a real
/// call resets it for both.
#[test]
#[serial_test::serial]
fn refusals_and_invalid_names_share_one_bound_that_a_real_call_resets() {
    let call = |name: &str| {
        sse_deltas(
            &[serde_json::json!({"tool_calls":[{"index":0,"id":"call_0","type":"function",
                "function":{"name":name,"arguments":READ_X}}]})],
            "tool_calls",
            20,
        )
    };
    let refusal = || sse_error_event(UNOFFERED_CALL, &[]);
    let s = streaming(
        "shared_malformed_bound",
        vec![refusal(), refusal(), call("read"), refusal(), refusal(), call("not_a_tool")],
    );
    let ran = run_scenario(s);
    let outcome = ran.result.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        outcome.terminal_reason,
        TerminalReason::EscalationTriggered(EscalationReason::MalformedToolCallsExhausted)
    );
    assert_eq!(ran.requests.len(), 6, "the real call on turn 3 reset the count, so turn 6 is the third in a row");
    let counts: Vec<u64> = render_events(ran.out_dir.path())
        .into_iter()
        .filter(|e| e.contains("\"dispatch.endpoint.tool_call_refused\""))
        .map(|e| serde_json::from_str::<serde_json::Value>(&e).unwrap()["consecutive_malformed_turns"].as_u64().unwrap())
        .collect();
    assert_eq!(counts, [1, 2, 1, 2]);
}

#[test]
#[serial_test::serial]
fn a_well_formed_call_cut_at_the_cap_is_salvaged() {
    let mut s = Scenario::new(
        "per_turn_cap_salvage",
        vec![
            reply(Some("thinking about it"), Some(read_x()), "length", 100, 500),
            reply(Some("done"), None, "stop", 120, 5),
        ],
    );
    s.max_tokens_per_call = Some(500);
    assert_golden(s);
}

#[test]
#[serial_test::serial]
fn a_plain_text_tool_call_is_promoted_and_dispatched() {
    let markup = "Let me read the file:\n<tool_call><function=read>\
                  <parameter=path>/workspace/x.txt</parameter>\
                  <parameter=offset>1</parameter><parameter=limit>1</parameter>\
                  </function></tool_call>";
    assert_golden(Scenario::new(
        "plain_text_promotion",
        vec![
            reply(Some(markup), None, "stop", 100, 20),
            reply(Some("done"), None, "stop", 120, 5),
        ],
    ));
}

// ─── the length arm: stalls and checkpoints ──────────────────────────────

#[test]
#[serial_test::serial]
fn an_empty_completion_at_the_cap_recovers_then_escalates() {
    let mut s = Scenario::new(
        "intra_turn_stall",
        (0..3).map(|i| reply(None, None, "length", 100 + i, 500)).collect(),
    );
    s.max_tokens_per_call = Some(500);
    assert_golden(s);
}

/// The texts of the last `n` messages of a request body, in order.
fn last_texts(body: &str, n: usize) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    let all = v["messages"].as_array().unwrap();
    all[all.len().saturating_sub(n)..].iter().map(|m| m["content"].as_str().unwrap_or_default().to_string()).collect()
}

/// A scenario on an endpoint that restarts a trailing assistant message.
fn restarting(name: &'static str, replies: Vec<Reply>) -> Scenario {
    let mut s = Scenario::new(name, replies);
    s.max_tokens_per_call = Some(500);
    s.assistant_prefill = crate::cut_turn::AssistantPrefill::Restarts;
    s
}

/// The deliverable a run handed over: its last message, an assistant one.
fn delivered(ran: Ran) -> String {
    let o = ran.result.unwrap();
    let last = o.messages.last().unwrap();
    assert_eq!(last.role, "assistant");
    last.content.clone().unwrap_or_default()
}

/// (#3833) On an endpoint that restarts, the reply to the note opens a new
/// turn and often repeats the clause it was cut in. The repeat is dropped
/// (`cut_turn::trim_overlap`), so the deliverable reads as one answer.
#[test]
#[serial_test::serial]
fn a_restarted_reply_that_repeats_the_banked_tail_is_stitched_without_the_repeat() {
    let ran = run_scenario(restarting(
        "restart_repeats_tail",
        vec![
            reply(Some("the first part of a long answer that "), None, "length", 100, 500),
            reply(Some("a long answer that ends here."), None, "stop", 120, 5),
        ],
    ));
    assert_eq!(delivered(ran), "the first part of a long answer that ends here.");
    // A repeat in a reply that is itself cut again is dropped the same way.
    let ran = run_scenario(restarting(
        "restart_repeats_tail_at_a_checkpoint",
        vec![
            reply(Some("the first part of a long answer that "), None, "length", 100, 500),
            reply(Some("a long answer that keeps going "), None, "length", 110, 500),
            reply(Some("and ends here."), None, "stop", 120, 5),
        ],
    ));
    assert_eq!(delivered(ran), "the first part of a long answer that keeps going and ends here.");
}

/// (#3833) A turn whose reasoning is closed is carried forward with the
/// conclude-now note, and a reply that opens a new think block before its
/// answer has that block routed as reasoning, never glued into the answer.
#[test]
#[serial_test::serial]
fn a_restarted_reply_that_opens_a_new_think_block_keeps_it_out_of_the_answer() {
    let mut s = restarting(
        "restart_reopens_think",
        vec![
            sse_deltas(
                &[serde_json::json!({"reasoning_content": "I reason."}), serde_json::json!({"content": "The answer begins "})],
                "length",
                500,
            ),
            sse("content", &["<think>\nmore reasoning\n</think>\n\n", "and then it ends."], "stop", 5),
        ],
    );
    s.streaming = true;
    let ran = run_scenario(s);
    let banked = "<think>\nI reason.\n</think>\nThe answer begins ";
    assert_eq!(last_texts(&ran.requests[1], 1)[0], format!("do the task\n\n{}", crate::cut_turn::note(banked, true)));
    assert_eq!(delivered(ran), "The answer begins and then it ends.");
}

/// (#3833) An empty call after a checkpoint is a stall: its nudge goes in
/// AHEAD of the live prefill, so on LM Studio the prefill is still the last
/// message and the turn continues. Appended after it, the nudge (a user
/// message on the wire since #3824) ended the assistant turn.
#[test]
#[serial_test::serial]
fn a_stall_after_a_checkpoint_nudges_ahead_of_the_prefill() {
    let replies = || {
        vec![
            reply(Some("the first part of a long answer that "), None, "length", 100, 500),
            reply(None, None, "length", 110, 500),
            reply(Some("ends here."), None, "stop", 120, 5),
        ]
    };
    let mut s = Scenario::new("stall_after_checkpoint", replies());
    s.max_tokens_per_call = Some(500);
    let ran = run_scenario(s);
    assert_eq!(ran.requests.len(), 3);
    assert_eq!(roles_of(&ran.requests[2]), ["system", "user", "assistant"]);
    assert!(last_texts(&ran.requests[2], 2)[0].ends_with(STALL_NUDGE_MESSAGE), "{}", ran.requests[2]);
    assert_eq!(delivered(ran), "the first part of a long answer that ends here.");
    // On an endpoint that restarts, the note carrying the turn is the last
    // thing sent, after the nudge.
    let ran = run_scenario(restarting("stall_after_checkpoint_restarts", replies()));
    let last = &last_texts(&ran.requests[2], 1)[0];
    assert!(last.ends_with(&crate::cut_turn::note("the first part of a long answer that ", false)), "{last}");
    assert!(last.contains(STALL_NUDGE_MESSAGE), "{last}");
    assert_eq!(delivered(ran), "the first part of a long answer that ends here.");
}

/// (#3833) A note drained while a cut-off turn is live, on an endpoint that
/// restarts: the drained note, then the note carrying the turn, last.
#[test]
#[serial_test::serial]
fn a_note_drained_under_restarts_goes_ahead_of_the_note_carrying_the_turn() {
    let mut slow = reply(Some("the first part of a long answer that "), None, "length", 100, 500);
    slow.0 = std::time::Duration::from_millis(1_100);
    let mut s = restarting("note_ahead_of_note", vec![slow, reply(Some("ends here."), None, "stop", 120, 5)]);
    s.inactivity_secs = Some("1");
    let ran = run_scenario(s);
    assert_eq!(roles_of(&ran.requests[1]), ["system", "user"]);
    let sent = &last_texts(&ran.requests[1], 1)[0];
    let warning = sent.find("[darkmux-runtime] ").unwrap();
    let carried = sent.find(&crate::cut_turn::note("the first part of a long answer that ", false)).unwrap();
    assert!(warning < carried && sent.ends_with(&crate::cut_turn::note("the first part of a long answer that ", false)), "{sent}");
    assert_eq!(delivered(ran), "the first part of a long answer that ends here.");
}

/// (#3833) The stitching rules one at a time, on the turn itself: reasoning
/// that repeats the thought's tail, and content that continues an open
/// thought, are trimmed against the region they go into; an endpoint that
/// continues gets every slice as it arrived.
#[test]
fn a_restarted_reply_is_trimmed_against_the_region_it_continues() {
    let banked_turn = |continues_by_note: bool| {
        let mut turn = TurnAccum { continues_by_note, ..TurnAccum::default() };
        let mut messages = vec![Message::user("u")];
        turn.absorb("", "<think>\nwe should read the config file first ");
        turn.hand_back(&mut messages);
        (turn, messages)
    };
    let (mut turn, _) = banked_turn(true);
    turn.absorb_reply("read the config file first and then", "");
    assert_eq!(turn.thought, "<think>\nwe should read the config file first and then");
    let (mut turn, _) = banked_turn(true);
    turn.absorb_reply("", "read the config file first and then");
    assert_eq!(turn.thought, "<think>\nwe should read the config file first and then");
    let (mut turn, _) = banked_turn(false);
    turn.absorb_reply("", "read the config file first and then");
    assert_eq!(turn.thought, "<think>\nwe should read the config file first read the config file first and then");
}

/// (#3833) What a request carries for the live prefill: the note where the
/// endpoint restarts (the conclude-now one once the thought is closed),
/// nothing when it has no text, and the conversation as it is where the
/// endpoint continues or no prefill is live.
#[test]
fn a_request_carries_the_live_prefill_as_a_note_only_where_the_endpoint_restarts() {
    let thread = vec![Message::system("s"), Message::user("u"), Message::assistant_prefill("so I"), Message::system("n")];
    let turn = |continues_by_note: bool, think_closed: bool, prefill_at: Option<usize>| TurnAccum {
        continues_by_note,
        think_closed,
        prefill_at,
        ..TurnAccum::default()
    };
    let texts = |sent: Vec<Message>| sent.into_iter().map(|m| (m.role, m.content.unwrap_or_default())).collect::<Vec<_>>();
    let as_is = texts(thread.clone());
    assert_eq!(texts(turn(false, false, Some(2)).as_sent(&thread)), as_is);
    assert_eq!(texts(turn(true, false, None).as_sent(&thread)), as_is);
    let noted = texts(turn(true, false, Some(2)).as_sent(&thread));
    assert_eq!(noted[2], ("system".to_string(), crate::cut_turn::note("so I", false)));
    assert_eq!(noted[3], as_is[3], "only the prefill is replaced, in place");
    let concluded = texts(turn(true, true, Some(2)).as_sent(&thread));
    assert_eq!(concluded[2].1, crate::cut_turn::note("so I", true));
    // (#3833 re-review) An index that does not point at an assistant message
    // is not a prefill, and nothing is replaced.
    assert_eq!(texts(turn(true, false, Some(3)).as_sent(&thread)), as_is);
    assert_eq!(texts(turn(true, false, Some(9)).as_sent(&thread)), as_is);
    let mut empty = thread.clone();
    empty[2] = Message::assistant_prefill("  ");
    assert_eq!(texts(turn(true, false, Some(2)).as_sent(&empty)).len(), 3, "an empty prefill carries nothing");
}

/// (#3833 re-review) A restarted reply that repeats the banked tail and adds
/// only a few characters makes no real progress: each one spends the stall
/// budget, so the run escalates instead of creeping on.
#[test]
#[serial_test::serial]
fn a_restarted_reply_that_repeats_and_adds_almost_nothing_spends_the_stall_budget() {
    let mut replies = vec![reply(Some("the first part of a long answer that "), None, "length", 100, 500)];
    let mut tail = "a long answer that ".to_string();
    for k in 0..12 {
        let piece = format!("x{k} ");
        replies.push(reply(Some(&format!("{tail}{piece}")), None, "length", 110, 500));
        tail = format!("{}{piece}", tail.split_once(' ').unwrap().1);
    }
    let ran = run_scenario(restarting("restart_creeps", replies));
    let o = ran.result.expect("escalates, never runs the script out");
    assert!(
        matches!(o.terminal_reason, TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted)),
        "got {:?}",
        o.terminal_reason
    );
}

/// (#3833 re-review) A short cut-off slice that repeats nothing is progress,
/// not a stall: it is handed back, on LM Studio and after a note alike. Only
/// a repeat with little left over counts as nothing.
#[test]
#[serial_test::serial]
fn a_short_cut_off_slice_that_repeats_nothing_is_handed_back() {
    let mut s = Scenario::new(
        "short_slice",
        vec![reply(Some("tiny bit "), None, "length", 100, 500), reply(Some("and the rest."), None, "stop", 120, 5)],
    );
    s.max_tokens_per_call = Some(500);
    let ran = run_scenario(s);
    assert_eq!(last_texts(&ran.requests[1], 1)[0], "tiny bit ");
    let ran = run_scenario(restarting(
        "short_slice_restarts",
        vec![
            reply(Some("the first part of a long answer that "), None, "length", 100, 500),
            reply(Some("goes on "), None, "length", 110, 500),
            reply(Some("to end."), None, "stop", 120, 5),
        ],
    ));
    let sent = &last_texts(&ran.requests[2], 1)[0];
    assert!(sent.ends_with(&crate::cut_turn::note("the first part of a long answer that goes on ", false)), "{sent}");
    assert_eq!(delivered(ran), "the first part of a long answer that goes on to end.");
}

/// (#3833 re-review) A checkpoint written before notes went ahead of the
/// prefill can end `[.., prefill, note]`. A resume finds the prefill as the
/// trailing assistant message, not the last message, and moves the notes
/// ahead of it: on LM Studio the request ends on the prefill, and on an
/// endpoint that restarts the note that replaces it is the prefill's, never
/// the old note's.
#[test]
#[serial_test::serial]
fn a_resume_from_a_checkpoint_with_a_note_after_the_prefill_finds_the_prefill() {
    let banked = "the first part of a long answer that ";
    let checkpoint = || checkpoint::RunCheckpoint {
        schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
        role_id: "test-role".into(),
        messages: vec![
            Message::system("test system"),
            Message::user("do the task"),
            Message::assistant_prefill(banked),
            Message::system("[darkmux-runtime] an older note"),
        ],
        turns: 1,
        total_completion_tokens: 500,
        compactions: 0,
        pending_hand_back: Some(checkpoint::PendingHandBack {
            thought: String::new(),
            answer: banked.into(),
            think_closed: false,
            is_reasoning: false,
            carries_own_opener: false,
        }),
        pending_tool_calls: None,
        pending_tool_calls_seq_base: 0,
        pending_head_started: false,
        written_at_unix_ms: 0,
    };
    let replies = || vec![reply(Some("ends here."), None, "stop", 120, 5)];
    let mut s = Scenario::new("resume_note_after_prefill", replies());
    s.max_tokens_per_call = Some(500);
    s.resume_from = Some(checkpoint());
    let ran = run_scenario(s);
    assert_eq!(roles_of(&ran.requests[0]), ["system", "user", "assistant"]);
    assert!(last_texts(&ran.requests[0], 2)[0].ends_with("[darkmux-runtime] an older note"));
    assert_eq!(delivered(ran), "the first part of a long answer that ends here.");
    let mut s = restarting("resume_note_after_prefill_restarts", replies());
    s.resume_from = Some(checkpoint());
    let ran = run_scenario(s);
    let sent = &last_texts(&ran.requests[0], 1)[0];
    assert!(sent.ends_with(&crate::cut_turn::note(banked, false)), "{sent}");
    assert!(sent.contains("[darkmux-runtime] an older note"), "{sent}");
}

/// (#3833 third review) A hand-back checkpoint whose last assistant message
/// is an earlier plain answer with a user message after it has no prefill to
/// seat: only `system` notes may follow the prefill. The earlier answer stays
/// where it is, and the first request is the checkpoint's conversation.
#[test]
#[serial_test::serial]
fn a_resume_seats_no_prefill_when_a_user_message_follows_the_last_answer() {
    let messages = vec![
        Message::system("test system"),
        Message::user("do the task"),
        Message::assistant("an earlier plain answer"),
        Message::user("now the next task"),
    ];
    let mut s = Scenario::new("resume_no_prefill_to_seat", vec![reply(Some("done"), None, "stop", 120, 5)]);
    s.resume_from = Some(checkpoint::RunCheckpoint {
        schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
        role_id: "test-role".into(),
        messages,
        turns: 1,
        total_completion_tokens: 500,
        compactions: 0,
        pending_hand_back: Some(checkpoint::PendingHandBack {
            thought: String::new(),
            answer: "banked".into(),
            think_closed: false,
            is_reasoning: false,
            carries_own_opener: false,
        }),
        pending_tool_calls: None,
        pending_tool_calls_seq_base: 0,
        pending_head_started: false,
        written_at_unix_ms: 0,
    });
    let ran = run_scenario(s);
    assert_eq!(roles_of(&ran.requests[0]), ["system", "user", "assistant", "user"]);
    assert_eq!(last_texts(&ran.requests[0], 2), ["an earlier plain answer", "now the next task"]);
}

/// (#3833 third review) Only `system` notes may follow a seated prefill.
#[test]
fn a_prefill_is_seated_only_when_nothing_but_notes_follows_it() {
    let roles = |m: &[Message]| m.iter().map(|m| m.role.clone()).collect::<Vec<_>>();
    let mut notes_after = vec![Message::user("u"), Message::assistant_prefill("p"), Message::system("n")];
    assert_eq!(seat_resumed_prefill(&mut notes_after), Some(2));
    assert_eq!(roles(&notes_after), ["user", "system", "assistant"]);
    let mut last = vec![Message::user("u"), Message::assistant_prefill("p")];
    assert_eq!(seat_resumed_prefill(&mut last), Some(1));
    let mut user_after = vec![Message::user("u"), Message::assistant("a"), Message::user("v")];
    assert_eq!(seat_resumed_prefill(&mut user_after), None);
    assert_eq!(roles(&user_after), ["user", "assistant", "user"], "nothing moves");
    let mut tool_after = vec![Message::user("u"), Message::assistant("a"), Message::tool_result("c", "read", "r")];
    assert_eq!(seat_resumed_prefill(&mut tool_after), None);
    assert_eq!(seat_resumed_prefill(&mut [Message::user("u")]), None);
}

/// The roles of a request body as the endpoint received it.
fn roles_of(body: &str) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    v["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap_or("?").to_string()).collect()
}

/// (#3833) A runtime note queued while a cut-off turn is live goes in AHEAD
/// of the turn's prefill, so the prefill stays the last message and the
/// endpoint continues the turn. Here the cut-off call is slow enough to queue
/// the soft inactivity warning, which the next iteration drains before the
/// continuation is sent; appended after the prefill, it ended the assistant
/// turn and the model restarted.
#[test]
#[serial_test::serial]
fn a_note_queued_while_a_cut_off_turn_is_live_goes_ahead_of_its_prefill() {
    let mut slow = reply(Some("the first part of a long answer that "), None, "length", 100, 500);
    slow.0 = std::time::Duration::from_millis(1_100);
    let mut s = Scenario::new("note_ahead_of_prefill", vec![slow, reply(Some("ends here."), None, "stop", 120, 5)]);
    s.max_tokens_per_call = Some(500);
    s.inactivity_secs = Some("1");
    let ran = run_scenario(s);
    assert_eq!(ran.requests.len(), 2);
    // The warning goes in ahead of the prefill; on the wire it is a user
    // message, merged into the task before it (`adjacent_user_messages_as_one`).
    assert_eq!(roles_of(&ran.requests[1]), ["system", "user", "assistant"]);
    assert!(last_texts(&ran.requests[1], 2)[0].contains("[darkmux-runtime]"), "{}", ran.requests[1]);
    let o = ran.result.unwrap();
    // The note stays in the thread and the prefill is the one the turn's
    // fold replaced: no stale copy of the cut-off turn is left behind.
    let roles: Vec<&str> = o.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["system", "user", "system", "assistant"]);
    let last = o.messages.last().unwrap();
    assert_eq!((last.role.as_str(), last.content.as_deref()), ("assistant", Some("the first part of a long answer that ends here.")));
}

/// (#3833) On an endpoint that restarts a trailing assistant message, a turn
/// cut off twice, streamed, never sends one: each continuation request ends
/// on the note carrying everything the turn has written so far, and the
/// deliverable is assembled as on an endpoint that continues.
#[test]
#[serial_test::serial]
fn a_cut_off_turn_is_carried_forward_as_a_note_where_the_endpoint_restarts() {
    let mut s = Scenario::new(
        "note_not_prefill",
        vec![
            sse("content", &["the first part ", "of a long answer "], "length", 500),
            sse("content", &["that keeps going "], "length", 500),
            sse("content", &["and ends here."], "stop", 5),
        ],
    );
    s.streaming = true;
    s.max_tokens_per_call = Some(500);
    s.assistant_prefill = crate::cut_turn::AssistantPrefill::Restarts;
    let ran = run_scenario(s);
    assert_eq!(ran.requests.len(), 3);
    for (i, body) in ran.requests.iter().enumerate() {
        assert_ne!(roles_of(body).last().map(String::as_str), Some("assistant"), "request {}", i + 1);
    }
    let last_content = |body: &str| {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        v["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string()
    };
    // On the wire the note is a user message, merged into the task before it.
    assert!(last_content(&ran.requests[1]).ends_with(&crate::cut_turn::note("the first part of a long answer ", false)));
    assert!(last_content(&ran.requests[2])
        .ends_with(&crate::cut_turn::note("the first part of a long answer that keeps going ", false)));
    let o = ran.result.unwrap();
    let last = o.messages.last().unwrap();
    assert_eq!(
        (last.role.as_str(), last.content.as_deref()),
        ("assistant", Some("the first part of a long answer that keeps going and ends here."))
    );
}

#[test]
#[serial_test::serial]
fn content_at_the_cap_checkpoints_and_the_turn_concludes() {
    let mut s = Scenario::new(
        "checkpoint_then_stop",
        vec![
            reply(Some("the first part of a long answer that "), None, "length", 100, 500),
            reply(Some("ends here."), None, "stop", 120, 5),
        ],
    );
    s.max_tokens_per_call = Some(500);
    assert_golden(s);
}

#[test]
#[serial_test::serial]
fn a_reasoning_turn_checkpoints_on_the_reasoning_interval() {
    let mut s = Scenario::new(
        "reasoning_checkpoint",
        vec![
            reply(Some("<think>I should read the file first.</think>"), Some(read_x()), "tool_calls", 100, 40),
            reply(Some("<think>The file is missing, so I"), None, "length", 120, 300),
            reply(Some(" will say so.</think>The file is missing."), None, "stop", 140, 30),
        ],
    );
    s.reasoning_interval = Some(300);
    s.max_tokens_per_call = Some(5_000);
    assert_golden(s);
}

#[test]
#[serial_test::serial]
fn a_repeating_stream_is_concluded_then_handed_off() {
    let looped: String = "the same thing over and over ".repeat(400);
    let pieces: Vec<&str> = looped.split_inclusive(' ').collect();
    let mut s = Scenario::new(
        "degenerate_stream_handoff",
        vec![
            sse("reasoning_content", &pieces, "stop", 2_000),
            sse("reasoning_content", &pieces, "stop", 2_000),
        ],
    );
    s.streaming = true;
    s.max_tokens_per_call = Some(9_000);
    s.reasoning_interval = Some(1_000);
    s.generation_interval = Some(1_000);
    assert_golden(s);
}

#[test]
#[serial_test::serial]
fn a_streamed_stop() {
    let mut s = Scenario::new(
        "streamed_stop",
        vec![
            sse("content", &["Let me ", "look."], "stop", 10),
        ],
    );
    s.streaming = true;
    assert_golden(s);
}

// ─── context management ──────────────────────────────────────────────────

#[test]
#[serial_test::serial]
fn a_compaction_installs_and_the_dispatch_continues() {
    let mut s = Scenario::new(
        "compaction_installed",
        vec![
            reply(None, Some(read_x()), "tool_calls", 5000, 50),
            reply(Some(SUMMARY), None, "stop", 500, 30),
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.initial = padded_thread();
    s.cfg = compaction_cfg(None);
    s.tools = vec![Tool::Read];
    assert_golden(s);
}

#[test]
#[serial_test::serial]
fn a_refused_compaction_is_skipped_not_fatal() {
    let mut s = Scenario::new(
        "compaction_refused",
        vec![
            reply(None, Some(read_x()), "tool_calls", 5000, 50),
            reply(Some("too short"), None, "stop", 500, 30),
            reply(Some("too short"), None, "stop", 500, 30),
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.initial = padded_thread();
    s.cfg = compaction_cfg(None);
    s.tools = vec![Tool::Read];
    assert_golden(s);
}

#[test]
#[serial_test::serial]
fn an_oversized_request_is_hard_trimmed_before_it_is_sent() {
    let big = "x".repeat(40_000);
    let mut s = Scenario::new("pre_send_bound", vec![reply(Some("done"), None, "stop", 100, 5)]);
    let tc = serde_json::from_value::<Vec<ToolCall>>(read_x()).unwrap();
    let mut assistant = Message::assistant("");
    assistant.content = None;
    assistant.tool_calls = Some(tc);
    s.initial = vec![
        Message::system("test system"),
        Message::user("do the task"),
        assistant,
        Message::tool_result("call_0", "read", big),
        Message::user("continue"),
    ];
    s.cfg.context_window = Some(3_000);
    s.tools = vec![Tool::Read];
    assert_golden(s);
}

// ─── resume ──────────────────────────────────────────────────────────────

#[test]
#[serial_test::serial]
fn a_resume_dispatches_only_the_pending_calls_then_continues() {
    let two = serde_json::from_value::<Vec<ToolCall>>(calls(&[("read", READ_X), ("read", READ_X)])).unwrap();
    let mut assistant = Message::assistant("");
    assistant.content = None;
    assistant.tool_calls = Some(two.clone());
    let messages = vec![
        Message::system("test system"),
        Message::user("do the task"),
        assistant,
        Message::tool_result("call_0", "read", "first result"),
    ];
    let mut s = Scenario::new("resume_pending_calls", vec![reply(Some("done"), None, "stop", 100, 5)]);
    s.resume_from = Some(checkpoint::RunCheckpoint {
        schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
        role_id: "test-role".into(),
        messages,
        turns: 1,
        total_completion_tokens: 20,
        compactions: 0,
        pending_hand_back: None,
        pending_tool_calls: Some(two[1..].to_vec()),
        pending_tool_calls_seq_base: 1,
        pending_head_started: false,
        written_at_unix_ms: 0,
    });
    assert_golden(s);
}

// ─── escalations carry the turn's banked answer ──────────────────────────
//
// A turn that checkpoints banks its text in the turn's accumulation. When a
// later call of that turn is cut at the cap with a well-formed tool call, the
// salvage dispatches the call and removes the prefill message, but the
// accumulation is still the turn's work and is in no message. An escalation
// on that tool turn (every compaction escalation fires there) must hand it
// over, or the operator gets nothing for the turn.

/// The text the last turn banks at its checkpoint.
const BANKED: &str = "the first part of a long answer that ";

/// `lead` tool turns that each compact, then one turn that checkpoints and is
/// then salvaged; the compaction after the salvage is the run's last call.
fn banked_turn_after(lead: u32, summary: &str) -> Vec<Reply> {
    let mut replies = Vec::new();
    for i in 0..lead {
        replies.push(reply(None, Some(read_x()), "tool_calls", 9_000 + i, 50));
        replies.push(reply(Some(summary), None, "stop", 500, 30));
    }
    replies.push(reply(Some(BANKED), None, "length", 9_000, 500));
    replies.push(reply(Some("cut mid-sentence while calling"), Some(read_x()), "length", 9_000, 500));
    replies.push(reply(Some(summary), None, "stop", 500, 30));
    replies
}

fn banked_turn_scenario(name: &'static str, lead: u32, summary: &str, cfg: compaction::CompactionConfig) -> Scenario {
    let mut s = Scenario::new(name, banked_turn_after(lead, summary));
    let filler = "seed content ".repeat(80);
    s.initial = (0..10)
        .map(|i| if i == 0 { Message::system("test system") } else { Message::user(format!("turn {i}: {filler}")) })
        .collect();
    s.cfg = cfg;
    s.tools = vec![Tool::Read];
    s.max_tokens_per_call = Some(500);
    s
}

fn assert_escalates_with_the_banked_answer(s: Scenario, reason: EscalationReason) {
    let ran = run_scenario(s);
    let outcome = ran.result.unwrap_or_else(|e| panic!("{}: {e}; requests {}", ran.name, ran.requests.len()));
    assert_eq!(outcome.terminal_reason, TerminalReason::EscalationTriggered(reason), "{}", ran.name);
    let escalations =
        render_events(ran.out_dir.path()).iter().filter(|e| e.contains("\"dispatch.escalation.triggered\"")).count();
    assert_eq!(escalations, 1, "{}: the escalation is recorded once", ran.name);
    assert_eq!(
        outcome.final_answer.as_deref(),
        Some(BANKED),
        "{}: the escalation must carry the answer the salvaged turn had banked",
        ran.name
    );
}

#[test]
#[serial_test::serial]
fn the_compaction_bound_carries_a_salvaged_turns_banked_answer() {
    let cfg = compaction::CompactionConfig { threshold_tokens: 1, ..compaction_cfg(Some(1)) };
    assert_escalates_with_the_banked_answer(
        banked_turn_scenario("banked_compaction_bound", 0, SUMMARY, cfg),
        EscalationReason::CompactionLimitReached,
    );
}

#[test]
#[serial_test::serial]
fn an_unproductive_compaction_escalation_carries_a_salvaged_turns_banked_answer() {
    // A trigger of one token: every installed compaction leaves the thread
    // above it, so each one is unproductive and the fifth escalates.
    let cfg = compaction::CompactionConfig { threshold_tokens: 1, ..compaction_cfg(None) };
    assert_escalates_with_the_banked_answer(
        banked_turn_scenario("banked_unproductive", UNPRODUCTIVE_COMPACTION_TURNS - 1, SUMMARY, cfg),
        EscalationReason::CompactionUnproductive,
    );
}

#[test]
#[serial_test::serial]
fn a_reread_loop_escalation_carries_a_salvaged_turns_banked_answer() {
    // Every compaction is productive (far under a 5,000-token trigger), and
    // every turn reads the same file, so only the re-read detector ends it:
    // after the compaction that the fifth re-read follows.
    let cfg = compaction::CompactionConfig { threshold_tokens: 5_000, ..compaction_cfg(None) };
    assert_escalates_with_the_banked_answer(
        banked_turn_scenario("banked_reread", 5, SUMMARY, cfg),
        EscalationReason::CompactionRereadLoop,
    );
}

/// A budget stop runs before the next call, so the salvaged turn's banked
/// text is still pending when the cumulative cap ends the run. (`max_turns`
/// cannot reach this point: it is checked before the salvaged continuation,
/// while the prefill is still live.) The checkpoint and the salvage spend 500
/// tokens each, so a 1,000-token cap is reached after the salvage only.
#[test]
#[serial_test::serial]
fn a_budget_stop_after_a_salvage_carries_the_banked_answer() {
    let mut s = banked_turn_scenario("banked_budget_stop", 0, SUMMARY, compaction::CompactionConfig::never_compact());
    s.replies.pop(); // no compaction, so no compactor reply
    s.max_cumulative_tokens = Some(1_000);
    assert_escalates_with_the_banked_answer(s, EscalationReason::CumulativeTokensExceeded);
}

/// The malformed-call escalation fires on the salvaged call itself: two
/// turns of ungranted names, then a turn that checkpoints and whose salvaged
/// call is ungranted too.
#[test]
#[serial_test::serial]
fn a_malformed_call_escalation_after_a_salvage_carries_the_banked_answer() {
    let bogus = || calls(&[("not_a_tool", READ_X)]);
    let mut replies: Vec<Reply> =
        (0..MAX_CONSECUTIVE_MALFORMED_TURNS - 1).map(|i| reply(None, Some(bogus()), "tool_calls", 100 + i, 50)).collect();
    replies.push(reply(Some(BANKED), None, "length", 200, 500));
    replies.push(reply(Some("cut mid-sentence while calling"), Some(bogus()), "length", 200, 500));
    let mut s = Scenario::new("banked_malformed", replies);
    s.tools = vec![Tool::Read];
    s.max_tokens_per_call = Some(500);
    assert_escalates_with_the_banked_answer(s, EscalationReason::MalformedToolCallsExhausted);
}

// ─── a salvaged turn does not steer the next one ─────────────────────────
//
// A salvage keeps the turn's accumulation (for an escalation to hand over)
// until the next call opens a new turn, and that call's bound and stream gate
// are chosen before it does. The new turn must start as any fresh turn does.

/// Observation cadences far enough apart that the trajectory names which one
/// a call carried: the reasoning check-in is 100 characters, the generation
/// check-in 200.
const FRESH_REASONING_INTERVAL: u32 = 25;
const FRESH_GENERATION_INTERVAL: u32 = 50;
const FRESH_ANSWER_BOUND: u32 = 2_000;

/// Turn 1 reasons and closes its thought, checkpoints on the server's cut,
/// then its continuation is cut while calling `read` and salvaged. Turn 2
/// writes 320 characters of plain answer in 4-character pieces and stops.
fn salvage_then_fresh_turn() -> Vec<Reply> {
    let read = serde_json::json!({"tool_calls": [{"index": 0, "id": "call_0", "type": "function",
        "function": {"name": "read", "arguments": READ_X}}]});
    let fresh: Vec<String> = (0..80).map(|i| format!("w{i:02} ")).collect();
    let fresh: Vec<&str> = fresh.iter().map(String::as_str).collect();
    vec![
        sse_deltas(
            &[
                serde_json::json!({"reasoning_content": "I should read x first."}),
                serde_json::json!({"content": "The answer so far is "}),
            ],
            "length",
            FRESH_ANSWER_BOUND,
        ),
        sse_deltas(&[serde_json::json!({"content": "that x matters. "}), read], "length", FRESH_ANSWER_BOUND),
        sse("content", &fresh, "stop", 80),
    ]
}

/// `(interval_tokens, slice_chars)` of the first stream-gate observation on
/// the call with sequence `seq`.
fn first_gate_observation(out_dir: &std::path::Path, seq: u64) -> Option<(u64, u64)> {
    render_events(out_dir).iter().find_map(|line| {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        (v["type"] == "dispatch.gate.observation" && v["seq"] == seq)
            .then(|| (v["interval_tokens"].as_u64().unwrap(), v["slice_chars"].as_u64().unwrap()))
    })
}

#[test]
#[serial_test::serial]
fn a_salvaged_turn_does_not_steer_the_next_turns_first_call() {
    let mut s = Scenario::new("salvage_then_fresh_turn", salvage_then_fresh_turn());
    s.streaming = true;
    s.tools = vec![Tool::Read];
    s.max_tokens_per_call = Some(FRESH_ANSWER_BOUND);
    s.reasoning_interval = Some(FRESH_REASONING_INTERVAL);
    s.generation_interval = Some(FRESH_GENERATION_INTERVAL);
    let ran = run_scenario(s);
    let outcome = ran.result.unwrap_or_else(|e| panic!("{e}; requests {}", ran.requests.len()));
    assert_eq!(outcome.terminal_reason, TerminalReason::Stop, "the fresh turn stops");
    let salvages =
        render_events(ran.out_dir.path()).iter().filter(|e| e.contains("\"dispatch.per_turn_cap.salvaged\"")).count();
    assert_eq!(salvages, 1, "precondition: turn 1's continuation is salvaged");
    // The dispatch has reasoned, so a fresh turn's first call carries the
    // reasoning check-in, observed every 100 characters of THIS call's text.
    // The salvaged turn closed its thought and holds 20 characters of
    // answer: steered by it, the call carries the generation check-in and
    // the gate first observes that answer plus 200 new characters.
    assert_eq!(
        first_gate_observation(ran.out_dir.path(), 2),
        Some((u64::from(FRESH_REASONING_INTERVAL), 100)),
        "turn 2's first call must be bounded and gated as a fresh turn"
    );
}

// ─── the structured compactor's budget ───────────────────────────────────
//
// A structured-slot compaction renders a budget block into the SYSTEM
// message it installs, so the model paces itself against it. The block's
// per-call line comes from `BudgetSnapshot::max_tokens_per_call`, and both
// compaction sites, the main loop and the resume catch-up, fill it with the
// answer ceiling (#3142): the line names a per-turn emission ceiling, which a
// check-in interval is not (the turn continues past it), and what a
// non-streamed call carries on the wire is that interval. The numbers below
// keep the three candidate values apart (answer 10,000, generation check-in
// 4,000, and the 32,000 built-in) so a site passing the wrong one reads as a
// different line.

const STRUCTURED_SUMMARY: &str = r#"{"objective": "finish", "current_truth": {}, "compaction_metadata": {"schema_version": "0.1", "generation": 1, "source_message_count": 3}, "completed_decisions": "decision one"}"#;

fn structured_cfg() -> compaction::CompactionConfig {
    compaction::CompactionConfig { strategy: compaction::CompactionStrategy::StructuredSlot, ..compaction_cfg(None) }
}

/// The thread a structured compaction can shrink: one heavy message in the
/// middle, the preserved head and tail around it.
fn heavy_thread() -> Vec<Message> {
    vec![
        Message::system("test system"),
        Message::user("seed"),
        Message::user("y".repeat(40_000)),
        Message::assistant("ok"),
        Message::user("go"),
        Message::assistant("sure"),
        Message::user("one"),
        Message::assistant("two"),
    ]
}

/// The per-call line of the budget block the request carried, if any.
fn per_call_line(request: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(request).unwrap();
    v["messages"].as_array()?.iter().find_map(|m| {
        let content = m["content"].as_str()?;
        content.lines().find(|l| l.contains("Per-call token cap")).map(str::to_string)
    })
}

#[test]
#[serial_test::serial]
fn the_main_loop_tells_the_structured_compactor_the_answer_cap() {
    let mut s = Scenario::new(
        "structured_budget_main_loop",
        vec![
            reply(None, Some(read_x()), "tool_calls", 6_000, 50),
            reply(Some(STRUCTURED_SUMMARY), None, "stop", 500, 30),
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.initial = heavy_thread();
    s.cfg = structured_cfg();
    s.tools = vec![Tool::Read];
    s.max_tokens_per_call = Some(10_000);
    s.generation_interval = Some(4_000);
    let ran = run_scenario(s);
    assert!(ran.result.is_ok(), "{:?}", ran.result.err());
    assert_eq!(ran.requests.len(), 3, "turn, compactor, turn");
    assert_eq!(
        per_call_line(&ran.requests[2]).as_deref(),
        Some("- Per-call token cap: 10000 (per-turn emission ceiling)"),
        "a non-streamed call carries the generation check-in on the wire, but the turn \
         continues past it: the compacted thread reports the answer cap, as the resume \
         catch-up does"
    );
}

#[test]
#[serial_test::serial]
fn the_resume_catch_up_tells_the_structured_compactor_the_answer_cap() {
    let call = serde_json::from_value::<Vec<ToolCall>>(read_x()).unwrap();
    let mut assistant = Message::assistant("");
    assistant.content = None;
    assistant.tool_calls = Some(call.clone());
    let mut messages = heavy_thread();
    messages.push(assistant);
    let mut s = Scenario::new(
        "structured_budget_resume",
        vec![
            reply(Some(STRUCTURED_SUMMARY), None, "stop", 500, 30),
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.cfg = structured_cfg();
    s.tools = vec![Tool::Read];
    s.max_tokens_per_call = Some(10_000);
    s.generation_interval = Some(4_000);
    s.resume_from = Some(checkpoint::RunCheckpoint {
        schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
        role_id: "test-role".into(),
        messages,
        turns: 1,
        total_completion_tokens: 50,
        compactions: 0,
        pending_hand_back: None,
        pending_tool_calls: Some(call),
        pending_tool_calls_seq_base: 0,
        pending_head_started: false,
        written_at_unix_ms: 0,
    });
    let ran = run_scenario(s);
    assert!(ran.result.is_ok(), "{:?}", ran.result.err());
    assert_eq!(ran.requests.len(), 2, "compactor, then the first post-resume turn");
    assert_eq!(
        per_call_line(&ran.requests[1]).as_deref(),
        Some("- Per-call token cap: 10000 (per-turn emission ceiling)"),
        "before any call this process has made, the catch-up reports the answer ceiling"
    );
}

/// (#3745) A structured compactor reply that parses but says nothing must not
/// replace the middle of the thread. `body` is the compactor's reply to both
/// the first attempt and the one retry; the run then ends on "done".
fn assert_an_empty_structured_reply_is_skipped(name: &'static str, body: &str) {
    let mut s = Scenario::new(
        name,
        vec![
            reply(None, Some(read_x()), "tool_calls", 6_000, 50),
            reply(Some(body), None, "stop", 500, 30),
            reply(Some(body), None, "stop", 500, 30),
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.initial = heavy_thread();
    s.cfg = structured_cfg();
    s.tools = vec![Tool::Read];
    let ran = run_scenario(s);
    let events: Vec<serde_json::Value> = render_events(ran.out_dir.path())
        .iter()
        .map(|e| serde_json::from_str(e).unwrap())
        .collect();
    let of_type = |t: &str| events.iter().filter(|e| e["type"] == t).count();
    assert_eq!(
        of_type("compaction"),
        0,
        "{name}: a reply with no summary content must not be recorded as an installed compaction"
    );
    assert_eq!(of_type("compaction.skipped"), 1, "{name}: it is recorded as a skipped compaction");
    assert_eq!(of_type("compaction.call"), 2, "{name}: one attempt plus the one retry");
    let skipped = events.iter().find(|e| e["type"] == "compaction.skipped").unwrap();
    assert!(
        skipped["reason"].as_str().unwrap().contains("no summary content"),
        "{name}: the skip names why: {skipped}"
    );
    let outcome = ran.result.expect("a skipped compaction is not fatal");
    assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    assert_eq!(outcome.messages.last().and_then(|m| m.content.as_deref()), Some("done"));
    assert!(
        outcome.messages.iter().any(|m| m.content.as_deref() == Some(&"y".repeat(40_000))),
        "{name}: the middle of the thread is kept"
    );
    assert!(
        !outcome
            .messages
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|c| c.contains("Working memory state"))),
        "{name}: no summary is spliced in"
    );
    assert!(
        render_checkpoint(ran.out_dir.path()).contains("compactions=0"),
        "{name}: the skipped attempt does not count as a compaction"
    );
}

#[test]
#[serial_test::serial]
fn an_empty_structured_reply_is_skipped_not_installed() {
    assert_an_empty_structured_reply_is_skipped("structured_empty_object", "{}");
}

#[test]
#[serial_test::serial]
fn a_wrong_shape_structured_reply_is_skipped_not_installed() {
    assert_an_empty_structured_reply_is_skipped("structured_wrong_shape", r#"{"summary": "ok"}"#);
}

#[test]
#[serial_test::serial]
fn a_structured_reply_cut_after_its_first_key_is_skipped_not_installed() {
    assert_an_empty_structured_reply_is_skipped("structured_cut_at_first_key", r#"{"objective":""#);
}
