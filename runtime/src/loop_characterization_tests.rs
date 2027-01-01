//! Golden traces of the loop, in `runtime/testdata/loop-characterization/`: #3136.
//! Bless a deliberate change with `DARKMUX_BLESS_LOOP_TRACES=1` and review the diff.
#![allow(clippy::too_many_arguments)]

use super::tests::chat_response_json;
use super::*;
use crate::lmstudio::{LmStudioClient, Message};
use crate::tools::Tool;
use crate::trajectory::Trajectory;

const JSON: &str = "application/json";

type Reply = (std::time::Duration, &'static str, String);
const NOW: std::time::Duration = std::time::Duration::ZERO;
const SSE: &str = "text/event-stream";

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
    /// Why: #3833.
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

/// Lifts any pace pause on every rest, so a paused scenario resumes on the next poll.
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

fn sse(field: &str, pieces: &[&str], finish: &str, completion: u32) -> Reply {
    let deltas: Vec<serde_json::Value> = pieces.iter().map(|p| serde_json::json!({ field: p })).collect();
    sse_deltas(&deltas, finish, completion)
}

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
            // Why one key order: #3112.
            crate::key_order::sorted(v).to_string()
        })
        .collect()
}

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

struct Ran {
    name: &'static str,
    result: Result<LoopOutcome>,
    sleeps: Vec<u64>,
    requests: Vec<String>,
    out_dir: tempfile::TempDir,
}

fn run_scenario(s: Scenario) -> Ran {
    run_scenario_with(s, || {})
}

fn run_scenario_with(mut s: Scenario, set_env: impl Fn()) -> Ran {
    let server = crate::test_support::json_server_sequenced(std::mem::take(&mut s.replies));
    run_against(server, s, set_env)
}

fn run_against((base, requests): (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>), s: Scenario, set_env: impl Fn()) -> Ran {
    clear_env();
    set_env();
    if let Some(ms) = s.turn_delay_ms {
        std::env::set_var("DARKMUX_TURN_DELAY_MS", ms);
    }
    if let Some(secs) = s.inactivity_secs {
        std::env::set_var("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", secs);
    }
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

/// Masks the per-run generated id of a promoted plain-text call, keeping its shape.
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

/// The one scenario that spends real time: the inactivity warning reads a real clock.
#[test]
#[serial_test::serial]
fn a_call_past_the_soft_inactivity_threshold_queues_the_warning() {
    let mut slow = reply(None, Some(read_x()), "tool_calls", 100, 20);
    slow.0 = std::time::Duration::from_millis(1_100);
    let mut s = Scenario::new("inactivity_soft_warning", vec![slow, reply(Some("done"), None, "stop", 120, 5)]);
    s.inactivity_secs = Some("1");
    assert_golden(s);
}


#[test]
#[serial_test::serial]
fn repeated_failing_calls_fire_the_cycle_and_cascade_nudges() {
    let mut replies: Vec<_> = (0..4).map(|i| reply(None, Some(read_x()), "tool_calls", 100 + i, 20)).collect();
    replies.push(reply(Some("done"), None, "stop", 200, 5));
    assert_golden(Scenario::new("cycle_and_cascade", replies));
}

/// Why: #3707.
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

/// Why: #3707.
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


const UNOFFERED_CALL: &str = "The model called 'read_file' which is not among the offered tools";
const MALFORMED_CALL: &str = "The model produced a malformed tool call: parameter 'offset' appears more than once";

fn sse_error_event(message: &str, pieces: &[&str]) -> Reply {
    let deltas: Vec<serde_json::Value> = pieces.iter().map(|p| serde_json::json!({ "content": p })).collect();
    sse_error_after(&deltas, message)
}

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

/// Why: #3839.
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

/// Why: #3839.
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

/// Why: #3839.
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

/// Why: #3839.
#[test]
#[serial_test::serial]
fn a_refused_tool_call_ends_the_turn_and_the_next_turn_is_retried_with_the_servers_message() {
    assert_golden(streaming(
        "endpoint_refused_tool_call",
        vec![sse_error_event(UNOFFERED_CALL, &["Let me read."]), sse("content", &["done"], "stop", 5)],
    ));
}

/// Why: #3839.
#[test]
#[serial_test::serial]
fn an_unrelated_error_event_still_ends_the_dispatch() {
    assert_golden(streaming("endpoint_error_event_fatal", vec![sse_error_event("model not loaded", &[])]));
}

/// Why: #3839.
#[test]
#[serial_test::serial]
fn refusals_on_consecutive_turns_escalate_at_the_malformed_turn_bound() {
    let replies = (0..MAX_CONSECUTIVE_MALFORMED_TURNS).map(|_| sse_error_event(MALFORMED_CALL, &[])).collect();
    assert_golden(streaming("endpoint_refusals_escalate", replies));
}

/// Why: #3839.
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

/// Why: #3839.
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

fn last_texts(body: &str, n: usize) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    let all = v["messages"].as_array().unwrap();
    all[all.len().saturating_sub(n)..].iter().map(|m| m["content"].as_str().unwrap_or_default().to_string()).collect()
}

fn restarting(name: &'static str, replies: Vec<Reply>) -> Scenario {
    let mut s = Scenario::new(name, replies);
    s.max_tokens_per_call = Some(500);
    s.assistant_prefill = crate::cut_turn::AssistantPrefill::Restarts;
    s
}

fn delivered(ran: Ran) -> String {
    let o = ran.result.unwrap();
    let last = o.messages.last().unwrap();
    assert_eq!(last.role, "assistant");
    last.content.clone().unwrap_or_default()
}

/// Why: #3833.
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

/// Why: #3833.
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

/// Why: #3856.
#[test]
#[serial_test::serial]
fn an_inline_think_reply_banks_its_reasoning_once_at_a_checkpoint() {
    let replies = || {
        vec![
            reply(Some("<think>\nfirst reasoning\n</think>\n\nThe answer begins "), None, "length", 100, 500),
            reply(Some("and finishes here."), None, "stop", 120, 5),
        ]
    };
    let mut s = Scenario::new("inline_think_continues", replies());
    s.max_tokens_per_call = Some(500);
    let ran = run_scenario(s);
    let prefill = &last_texts(&ran.requests[1], 1)[0];
    assert_eq!(prefill, "<think>\nfirst reasoning\n</think>\nThe answer begins ", "{prefill}");
    assert_eq!(prefill.matches("first reasoning").count(), 1, "{prefill}");
    assert_eq!(delivered(ran), "The answer begins and finishes here.");

    let ran = run_scenario(restarting("inline_think_restarts", replies()));
    let expected = "<think>\nfirst reasoning\n</think>\nThe answer begins ";
    assert_eq!(
        last_texts(&ran.requests[1], 1)[0],
        format!("do the task\n\n{}", crate::cut_turn::note(expected, true))
    );
    assert_eq!(delivered(ran), "The answer begins and finishes here.");
}

/// Why: #3866.
#[test]
#[serial_test::serial]
fn a_restarted_inline_think_that_repeats_then_closes_routes_the_answer_out_of_thought() {
    let thought = "we should inspect the config file carefully before answering ";
    let mut s = restarting(
        "restart_inline_repeat_close",
        vec![
            reply(Some(&format!("<think>\n{thought}")), None, "length", 100, 500),
            reply(
                Some(&format!("<think>\n{thought}\n</think>\nThe answer starts ")),
                None,
                "length",
                120,
                500,
            ),
            reply(Some("and ends here."), None, "stop", 140, 5),
        ],
    );
    s.reasoning_interval = Some(500);
    let ran = run_scenario(s);
    let sent = &last_texts(&ran.requests[2], 1)[0];
    assert!(sent.contains(crate::cut_turn::CUT_TURN_NOTE_CONCLUDE), "{sent}");
    assert_eq!(delivered(ran), "The answer starts and ends here.");
}

/// Why: #3833, #3824, #3858.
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
    let ran = run_scenario(restarting("stall_after_checkpoint_restarts", replies()));
    let last = &last_texts(&ran.requests[2], 1)[0];
    assert_eq!(*last, format!("do the task\n\n{}", crate::cut_turn::note("the first part of a long answer that ", false)));
    assert_eq!(delivered(ran), "the first part of a long answer that ends here.");
}

/// Why: #3833.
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

/// Why: #3833.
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

/// Why: #3833.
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
    assert_eq!(texts(turn(true, false, Some(3)).as_sent(&thread)), as_is);
    assert_eq!(texts(turn(true, false, Some(9)).as_sent(&thread)), as_is);
    let mut empty = thread.clone();
    empty[2] = Message::assistant_prefill("  ");
    assert_eq!(texts(turn(true, false, Some(2)).as_sent(&empty)).len(), 3, "an empty prefill carries nothing");
}

/// Why: #3833.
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

/// Why: #3833.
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

/// Why: #3833.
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
            unmarked: String::new(),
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

/// Why: #3833.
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
            unmarked: String::new(),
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

/// Why: #3833.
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

fn roles_of(body: &str) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    v["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap_or("?").to_string()).collect()
}

/// Why: #3833.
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
    assert_eq!(roles_of(&ran.requests[1]), ["system", "user", "assistant"]);
    assert!(last_texts(&ran.requests[1], 2)[0].contains("[darkmux-runtime]"), "{}", ran.requests[1]);
    let o = ran.result.unwrap();
    let roles: Vec<&str> = o.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["system", "user", "system", "assistant"]);
    let last = o.messages.last().unwrap();
    assert_eq!((last.role.as_str(), last.content.as_deref()), ("assistant", Some("the first part of a long answer that ends here.")));
}

/// Why: #3833.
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

/// Why: #1389.
#[test]
#[serial_test::serial]
fn a_compactor_that_always_cuts_its_summary_costs_one_retry_and_the_dispatch_finishes() {
    let mut s = Scenario::new(
        "compaction_always_cut",
        vec![
            reply(None, Some(read_x()), "tool_calls", 5000, 50),
            reply(Some(SUMMARY), None, "length", 500, 4096),
            reply(Some(SUMMARY), None, "length", 500, 4096),
            reply(None, Some(read_x()), "tool_calls", 300, 50),
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.initial = padded_thread();
    s.cfg = compaction_cfg(None);
    s.tools = vec![Tool::Read];
    let ran = run_scenario(s);
    let outcome = ran.result.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    assert_eq!(ran.requests.len(), 5, "the installed summary leaves nothing to compact on the next turn");
    let next = last_texts(&ran.requests[3], 10);
    let summary = next.iter().find(|text| text.contains("[compacted:1] ")).expect("installed");
    assert!(summary.contains(SUMMARY) && summary.contains("cut off"), "the model is told: {summary}");
}

/// Why: #2915, #363.
#[test]
#[serial_test::serial]
fn a_structured_retry_is_announced_like_the_first_call() {
    let mut s = Scenario::new(
        "structured_refused",
        vec![
            reply(None, Some(read_x()), "tool_calls", 5000, 50),
            reply(Some("not json"), None, "stop", 500, 30),
            reply(Some("not json"), None, "stop", 500, 30),
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.initial = padded_thread();
    s.cfg = structured_cfg();
    s.tools = vec![Tool::Read];
    let ran = run_scenario(s);
    let kinds: Vec<String> = render_events(ran.out_dir.path())
        .iter()
        .map(|e| serde_json::from_str::<serde_json::Value>(e).unwrap()["type"].as_str().unwrap().to_string())
        .filter(|kind| kind.starts_with("compaction"))
        .collect();
    assert_eq!(kinds, ["compaction.start", "compaction.call", "compaction.start", "compaction.call", "compaction.skipped"]);
}

/// Why: #363.
#[test]
#[serial_test::serial]
fn a_structured_retry_that_hangs_is_skipped_inside_the_inactivity_budget() {
    let mut hung = reply(Some("not json"), None, "stop", 500, 30);
    hung.0 = std::time::Duration::from_secs(4);
    let mut s = Scenario::new(
        "structured_retry_hangs",
        vec![
            reply(None, Some(read_x()), "tool_calls", 5000, 50),
            reply(Some("not json"), None, "stop", 500, 30),
            hung,
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.initial = padded_thread();
    s.cfg = structured_cfg();
    s.tools = vec![Tool::Read];
    s.inactivity_secs = Some("3");
    let ran = run_scenario(s);
    let outcome = ran.result.as_ref().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    let raw = std::fs::read_to_string(darkmux_trajectory::trajectory_path(ran.out_dir.path())).unwrap();
    let events: Vec<(String, u64)> = raw
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["type"].as_str().is_some_and(|t| t.starts_with("compaction")))
        .map(|e| (e["type"].as_str().unwrap().to_string(), e["ts"].as_u64().unwrap()))
        .collect();
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(kinds, ["compaction.start", "compaction.call", "compaction.start", "compaction.skipped"]);
    let waited = events[3].1 - events[1].1;
    assert!((1_500..3_000).contains(&waited), "the retry ends within the budget: {waited} ms");
}

/// Why: #1389, #363.
#[test]
#[serial_test::serial]
fn a_summary_retry_that_hangs_falls_back_to_the_cut_one_inside_the_inactivity_budget() {
    let mut hung = reply(Some(SUMMARY), None, "stop", 500, 30);
    hung.0 = std::time::Duration::from_secs(4);
    let mut s = Scenario::new(
        "compaction_retry_hangs",
        vec![
            reply(None, Some(read_x()), "tool_calls", 5000, 50),
            reply(Some(SUMMARY), None, "length", 500, 4096),
            hung,
            reply(Some("done"), None, "stop", 300, 5),
        ],
    );
    s.initial = padded_thread();
    s.cfg = compaction_cfg(None);
    s.tools = vec![Tool::Read];
    s.inactivity_secs = Some("3");
    let ran = run_scenario(s);
    let outcome = ran.result.as_ref().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outcome.terminal_reason, TerminalReason::Stop);
    let sent = last_texts(&ran.requests[3], 10);
    assert!(sent.iter().any(|text| text.contains("[compacted:1] ") && text.contains("cut off")), "{sent:?}");
    let path = darkmux_trajectory::trajectory_path(ran.out_dir.path());
    let raw = std::fs::read_to_string(path).unwrap();
    let events: Vec<(String, u64)> = raw
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["type"].as_str().is_some_and(|t| t.starts_with("compaction")))
        .map(|e| (e["type"].as_str().unwrap().to_string(), e["ts"].as_u64().unwrap()))
        .collect();
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(kinds, ["compaction.start", "compaction.call", "compaction.start", "compaction"]);
    let silence = events[3].1 - events[1].1;
    assert!((1_500..3_000).contains(&silence), "the host sees the first call end, then hears again within the budget: {silence} ms");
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

// An escalation on a salvaged tool turn hands over the turn's banked answer: #3610.

const BANKED: &str = "the first part of a long answer that ";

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
    let cfg = compaction::CompactionConfig { threshold_tokens: 1, ..compaction_cfg(None) };
    assert_escalates_with_the_banked_answer(
        banked_turn_scenario("banked_unproductive", UNPRODUCTIVE_COMPACTION_TURNS - 1, SUMMARY, cfg),
        EscalationReason::CompactionUnproductive,
    );
}

#[test]
#[serial_test::serial]
fn a_reread_loop_escalation_carries_a_salvaged_turns_banked_answer() {
    let cfg = compaction::CompactionConfig { threshold_tokens: 5_000, ..compaction_cfg(None) };
    assert_escalates_with_the_banked_answer(
        banked_turn_scenario("banked_reread", 5, SUMMARY, cfg),
        EscalationReason::CompactionRereadLoop,
    );
}

/// `max_turns` cannot reach this point; it is checked while the prefill is live.
#[test]
#[serial_test::serial]
fn a_budget_stop_after_a_salvage_carries_the_banked_answer() {
    let mut s = banked_turn_scenario("banked_budget_stop", 0, SUMMARY, compaction::CompactionConfig::never_compact());
    s.replies.pop(); // no compaction, so no compactor reply
    s.max_cumulative_tokens = Some(1_000);
    assert_escalates_with_the_banked_answer(s, EscalationReason::CumulativeTokensExceeded);
}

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

// A salvaged turn does not steer the next one's bound or stream gate: #3614.

const FRESH_REASONING_INTERVAL: u32 = 25;
const FRESH_GENERATION_INTERVAL: u32 = 50;
const FRESH_ANSWER_BOUND: u32 = 2_000;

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
    assert_eq!(
        first_gate_observation(ran.out_dir.path(), 2),
        Some((u64::from(FRESH_REASONING_INTERVAL), 100)),
        "turn 2's first call must be bounded and gated as a fresh turn"
    );
}

// The structured compactor's per-call budget line is the answer ceiling: #3142.

const STRUCTURED_SUMMARY: &str = r#"{"objective": "finish", "current_truth": {}, "compaction_metadata": {"schema_version": "0.1", "generation": 1, "source_message_count": 3}, "completed_decisions": "decision one"}"#;

fn structured_cfg() -> compaction::CompactionConfig {
    compaction::CompactionConfig { strategy: compaction::CompactionStrategy::StructuredSlot, ..compaction_cfg(None) }
}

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

/// Why: #3745.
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

// A compaction never takes a tool result the model has not been sent: #3013.

struct Files {
    dir: tempfile::TempDir,
    chars: usize,
}

impl Files {
    fn new(count: usize, chars: usize) -> Self {
        let dir = tempfile::Builder::new().prefix("unanswered-turn").tempdir().unwrap();
        for i in 0..count {
            std::fs::write(dir.path().join(format!("f{i}.txt")), Self::text(i, chars)).unwrap();
        }
        std::env::set_var(crate::tools::workspace::WORKSPACE_ENV, dir.path());
        Self { dir, chars }
    }

    fn text(i: usize, chars: usize) -> String {
        format!("f{i}:{}", "x".repeat(chars))
    }

    fn body(&self, i: usize) -> String {
        Self::text(i, self.chars)
    }

    fn read(&self, files: std::ops::Range<usize>) -> serde_json::Value {
        let args: Vec<String> = files
            .map(|i| {
                let path = self.dir.path().join(format!("f{i}.txt"));
                serde_json::json!({"path": path, "offset": 1, "limit": 0}).to_string()
            })
            .collect();
        calls(&args.iter().map(|a| ("read", a.as_str())).collect::<Vec<_>>())
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        std::env::remove_var(crate::tools::workspace::WORKSPACE_ENV);
    }
}

fn is_compactor(request: &str) -> bool {
    request.contains("\"model\":\"test-compactor\"")
}

fn events_of(ran: &Ran, kind: &str) -> usize {
    render_events(ran.out_dir.path())
        .iter()
        .filter(|e| serde_json::from_str::<serde_json::Value>(e).unwrap()["type"] == kind)
        .count()
}

fn assert_carries(request: &str, files: &Files, sent: std::ops::Range<usize>, when: &str) {
    for i in sent {
        assert!(request.contains(&files.body(i)), "{when}: the model must be sent all of file {i}");
    }
}

fn compactor_reply(strategy: compaction::CompactionStrategy) -> Reply {
    let text = match strategy {
        compaction::CompactionStrategy::Narrative => SUMMARY,
        compaction::CompactionStrategy::StructuredSlot => STRUCTURED_SUMMARY,
    };
    reply(Some(text), None, "stop", 500, 30)
}

/// More turns than either escalation counter allows, each alone over the trigger: #2805.
#[test]
#[serial_test::serial]
fn a_run_of_large_turns_is_sent_every_result_and_is_not_escalated() {
    const TURNS: usize = 8;
    for strategy in [compaction::CompactionStrategy::Narrative, compaction::CompactionStrategy::StructuredSlot] {
        let files = Files::new(TURNS * 4, 2_000);
        let mut replies = Vec::new();
        for turn in 0..TURNS {
            replies.push(reply(None, Some(files.read(turn * 4..turn * 4 + 4)), "tool_calls", 2_500, 50));
            if turn > 0 {
                replies.push(compactor_reply(strategy));
            }
        }
        replies.push(reply(Some("done"), None, "stop", 2_500, 5));
        let mut s = Scenario::new("large_turns", replies);
        s.cfg = compaction::CompactionConfig { strategy, ..compaction_cfg(None) };
        let ran = run_scenario(s);
        let turns: Vec<&String> = ran.requests.iter().filter(|r| !is_compactor(r)).collect();
        for (turn, request) in turns.iter().skip(1).enumerate() {
            assert_carries(request, &files, turn * 4..turn * 4 + 4, &format!("{strategy:?}, after turn {turn}"));
        }
        assert_eq!(turns.len(), TURNS + 1, "{strategy:?}");
        let outcome = ran.result.as_ref().unwrap_or_else(|e| panic!("{strategy:?}: {e}"));
        assert_eq!(outcome.terminal_reason, TerminalReason::Stop, "{strategy:?}: every turn read something new");
        assert_eq!(events_of(&ran, "compaction"), TURNS - 1, "{strategy:?}: each later turn compacts the one before");
        assert_eq!(events_of(&ran, "compaction.skipped"), 0, "{strategy:?}");
    }
}

#[test]
#[serial_test::serial]
fn a_large_first_turn_is_sent_whole_and_announces_no_compaction() {
    let files = Files::new(4, 2_000);
    let mut s = Scenario::new(
        "large_first_turn",
        vec![
            reply(None, Some(files.read(0..4)), "tool_calls", 5_000, 50),
            reply(Some("done"), None, "stop", 5_000, 5),
        ],
    );
    s.cfg = compaction_cfg(None);
    let ran = run_scenario(s);
    assert_eq!(ran.requests.len(), 2, "no compactor call");
    assert_carries(&ran.requests[1], &files, 0..4, "after the first turn");
    for kind in ["compaction.start", "compaction.skipped", "compaction"] {
        assert_eq!(events_of(&ran, kind), 0, "{kind}");
    }
}

#[test]
#[serial_test::serial]
fn a_resume_sends_the_whole_caught_up_turn() {
    let files = Files::new(8, 2_000);
    let read = |range| serde_json::from_value::<Vec<ToolCall>>(files.read(range)).unwrap();
    let turn = |calls: &[ToolCall]| {
        let mut assistant = Message::assistant("");
        assistant.content = None;
        assistant.tool_calls = Some(calls.to_vec());
        assistant
    };
    for earlier_turn in [false, true] {
        let pending = read(4..8);
        let mut messages = vec![Message::system("test system"), Message::user("do the task")];
        if earlier_turn {
            messages.push(turn(&read(0..4)));
            messages.extend((0..4).map(|i| Message::tool_result(format!("call_{i}"), "read", files.body(i))));
        }
        messages.push(turn(&pending));
        messages.push(Message::tool_result("call_0", "read", files.body(4)));
        let mut replies = vec![reply(Some("done"), None, "stop", 100, 5)];
        if earlier_turn {
            replies.insert(0, compactor_reply(compaction::CompactionStrategy::Narrative));
        }
        let mut s = Scenario::new("resume_large_turn", replies);
        s.cfg = compaction_cfg(None);
        s.resume_from = Some(checkpoint::RunCheckpoint {
            schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
            role_id: "test-role".into(),
            messages,
            turns: 1,
            total_completion_tokens: 20,
            compactions: 0,
            pending_hand_back: None,
            pending_tool_calls: Some(pending[1..].to_vec()),
            pending_tool_calls_seq_base: 1,
            pending_head_started: false,
            written_at_unix_ms: 0,
        });
        let ran = run_scenario(s);
        assert_carries(ran.requests.last().unwrap(), &files, 4..8, "after the resume");
        let compacted = usize::from(earlier_turn);
        assert_eq!(ran.requests.len(), 1 + compacted, "earlier turn: {earlier_turn}");
        assert_eq!(events_of(&ran, "compaction.start"), compacted, "earlier turn: {earlier_turn}");
        assert_eq!(events_of(&ran, "compaction.skipped"), 0, "earlier turn: {earlier_turn}");
    }
}

#[test]
#[serial_test::serial]
fn an_unanswered_turn_over_the_window_is_trimmed_to_fit_before_it_is_sent() {
    let files = Files::new(8, 6_000);
    let mut s = Scenario::new(
        "turn_over_the_window",
        vec![
            reply(None, Some(files.read(0..4)), "tool_calls", 500, 50),
            reply(None, Some(files.read(4..8)), "tool_calls", 4_000, 50),
            compactor_reply(compaction::CompactionStrategy::Narrative),
            reply(Some("done"), None, "stop", 4_000, 5),
        ],
    );
    s.cfg = compaction::CompactionConfig { context_window: Some(6_000), threshold_tokens: 3_000, ..compaction_cfg(None) };
    let ran = run_scenario(s);
    assert_eq!(ran.result.as_ref().unwrap().terminal_reason, TerminalReason::Stop);
    let bounds: Vec<serde_json::Value> = render_events(ran.out_dir.path())
        .iter()
        .map(|e| serde_json::from_str(e).unwrap())
        .filter(|e: &serde_json::Value| e["type"] == "dispatch.pre_send_bound")
        .collect();
    assert_eq!(bounds.len(), 2, "both large turns were over the window: {bounds:?}");
    let last = ran.requests.last().unwrap();
    for (i, bound) in bounds.iter().enumerate() {
        assert!(bound["tokens_after"].as_u64().unwrap() <= 6_000, "bound {i} fits: {bound}");
    }
    assert_carries(last, &files, 4..5, "after the second turn");
    assert!(last.contains(crate::tool_result_prune::TOOL_RESULT_TRIM_MARKER_SENTINEL), "the cut names itself");
    for i in 4..8 {
        assert!(last.contains(&format!("f{i}:")), "every result is still there, whole or cut: {i}");
    }
}

const ONE_EACH: [char; 5] = [',', '.', '-', ':', '\n'];

/// A digit or a mark is a token, and so is every four other characters: #3764.
fn tokens_of(text: &str) -> usize {
    let dense = text.chars().filter(|c| c.is_ascii_digit() || ONE_EACH.contains(c)).count();
    dense + (text.chars().count() - dense) / 4
}

/// What an endpoint counts for `request`, whose chat template adds `template` tokens.
fn honest_count(request: &str, template: usize) -> u32 {
    let request: serde_json::Value = serde_json::from_str(request).unwrap();
    let of_message = |m: &serde_json::Value| {
        let args = m["tool_calls"].as_array().into_iter().flatten().map(|c| tokens_of(c["function"]["arguments"].as_str().unwrap()));
        tokens_of(m["content"].as_str().unwrap_or("")) + args.sum::<usize>()
    };
    let messages: usize = request["messages"].as_array().unwrap().iter().map(of_message).sum();
    (template + request["tools"].to_string().len() / 4 + messages) as u32
}

fn csv_rows(rows: usize) -> String {
    (0..rows).map(|r| format!("{},{}.{:02},{}\n", 1000 + r * 7, r * 13 % 977, r % 100, 20_261_200 + r % 28)).collect()
}

fn word_rows(rows: usize) -> String {
    (0..rows).map(|r| format!("the row {r} of the file holds words\n")).collect()
}

fn after_two_turns(result: &str) -> checkpoint::RunCheckpoint {
    let mut messages = vec![Message::system("test system"), Message::user("do the task")];
    for _ in 0..2 {
        let mut assistant = Message::assistant("");
        assistant.tool_calls = Some(serde_json::from_value(read_x()).unwrap());
        messages.extend([assistant, Message::tool_result("call_0", "read", result)]);
    }
    checkpoint::RunCheckpoint {
        schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
        role_id: "test-role".into(),
        messages,
        turns: 2,
        total_completion_tokens: 100,
        compactions: 0,
        pending_hand_back: None,
        pending_tool_calls: None,
        pending_tool_calls_seq_base: 0,
        pending_head_started: false,
        written_at_unix_ms: 0,
    }
}

/// The endpoint's own count decides, with the tool schemas the estimate never sees, and only a
/// compaction that frees too little counts against the run: #3764.
#[test]
#[serial_test::serial]
fn a_compaction_is_judged_by_the_count_the_next_trigger_uses() {
    const TURNS: usize = 12;
    struct Row {
        name: &'static str,
        file: fn(usize) -> String,
        rows: usize,
        trigger: u32,
        template: usize,
        /// The count of every call from this one on, whatever it was sent.
        frozen: Option<(usize, u32)>,
        /// Every file the same size, so every request is too.
        level: bool,
        resumed: bool,
        escalates: bool,
    }
    let row = |name, file, rows, trigger, template| Row { name, file, rows, trigger, template, frozen: None, level: false, resumed: false, escalates: false };
    let rows = [
        row("digits, trigger 16k", csv_rows, 950, 16_000, 0),
        row("digits, trigger 11.2k", csv_rows, 600, 11_200, 0),
        row("words, over only with the new turn", word_rows, 600, 11_200, 1_000),
        row("the schemas and the template leave room", word_rows, 200, 11_200, 6_000),
        Row { escalates: true, ..row("over without the new turn", word_rows, 200, 11_200, 9_500) },
        Row { level: true, escalates: true, ..row("over, and every turn the same size", word_rows, 200, 11_200, 9_500) },
        Row { resumed: true, escalates: true, ..row("over after a resume", word_rows, 150, 2_100, 0) },
        Row { resumed: true, ..row("digits after a resume", csv_rows, 600, 11_200, 0) },
        Row { frozen: Some((2, 9_000)), ..row("frozen after two turns", word_rows, 200, 5_000, 0) },
        Row { frozen: Some((0, 9_000)), ..row("frozen from the start", word_rows, 200, 5_000, 0) },
    ];
    for Row { name, file, rows, trigger, template, frozen, level, resumed, escalates } in rows {
        let files = Files::new(TURNS, 0);
        for i in 0..TURNS {
            std::fs::write(files.dir.path().join(format!("f{i}.txt")), file(if level { rows } else { rows + i })).unwrap();
        }
        let reads: Vec<serde_json::Value> = (0..TURNS).map(|i| files.read(i..i + 1)).collect();
        let mut turn = 0;
        let server = crate::test_support::json_server(move |request| {
            if is_compactor(request) {
                return Some(compactor_reply(compaction::CompactionStrategy::Narrative));
            }
            let counted = frozen.filter(|(from, _)| turn >= *from).map_or_else(|| honest_count(request, template), |(_, count)| count);
            turn += 1;
            Some(match reads.get(turn - 1) {
                Some(read) => reply(None, Some(read.clone()), "tool_calls", counted, 50),
                None => reply(Some("done"), None, "stop", counted, 5),
            })
        });
        let mut s = Scenario::new("counted_above_the_estimate", vec![]);
        s.cfg = compaction::CompactionConfig { threshold_tokens: trigger, context_window: Some(trigger * 2), ..compaction_cfg(None) };
        s.tools = vec![Tool::Bash, Tool::Read, Tool::Edit, Tool::Write, Tool::Search];
        s.resume_from = resumed.then(|| after_two_turns(&file(rows)));
        let ran = run_against(server, s, || {});
        let outcome = ran.result.as_ref().unwrap_or_else(|e| panic!("{name}: {e}"));
        let compactions = events_of(&ran, "compaction");
        assert!(compactions >= UNPRODUCTIVE_COMPACTION_TURNS as usize, "{name}: {compactions} compactions show nothing");
        let expected = if escalates {
            TerminalReason::EscalationTriggered(EscalationReason::CompactionUnproductive)
        } else {
            TerminalReason::Stop
        };
        assert_eq!(outcome.terminal_reason, expected, "{name}, after {compactions} compactions");
        assert_eq!(events_of(&ran, "compaction.unproductive"), usize::from(escalates), "{name}");
        if escalates {
            assert_eq!(compactions, UNPRODUCTIVE_COMPACTION_TURNS as usize, "{name}: it stops before a sixth");
        }
    }
}

/// Why: #3013.
#[test]
#[serial_test::serial]
fn rereading_a_kept_turn_after_every_compaction_still_escalates() {
    let files = Files::new(4, 2_000);
    let mut replies = Vec::new();
    for turn in 0..12 {
        replies.push(reply(None, Some(files.read(0..4)), "tool_calls", 2_500, 50));
        if turn > 0 {
            replies.push(compactor_reply(compaction::CompactionStrategy::Narrative));
        }
    }
    let mut s = Scenario::new("reread_kept_turn", replies);
    s.cfg = compaction_cfg(None);
    let ran = run_scenario(s);
    assert_eq!(
        ran.result.as_ref().unwrap().terminal_reason,
        TerminalReason::EscalationTriggered(EscalationReason::CompactionRereadLoop)
    );
}

fn with_bash(reads: serde_json::Value) -> serde_json::Value {
    let mut batch = reads.as_array().unwrap().clone();
    let mut bash = calls(&[("bash", r#"{"command":"echo hi"}"#)])[0].clone();
    bash["id"] = "call_bash".into();
    batch.push(bash);
    batch.into()
}

/// Each turn alone is over the trigger, and the reread detector sees none of these shapes: #2805.
#[test]
#[serial_test::serial]
fn a_run_that_only_repeats_large_turns_still_escalates() {
    const TURNS: usize = 16;
    let files = Files::new(8, 6_000);
    // The shape, its first turn with a middle to compact, and its turns.
    let shapes: [(&str, usize, Vec<serde_json::Value>); 4] = [
        ("two alternating batches of four", 1, vec![files.read(0..4), files.read(4..8)]),
        ("two alternating batches of two", 1, vec![files.read(0..2), files.read(2..4)]),
        ("three alternating reads", 2, vec![files.read(0..1), files.read(1..2), files.read(2..3)]),
        ("one batch with a command in it", 1, vec![with_bash(files.read(0..2))]),
    ];
    for (shape, first_compacted, turns) in shapes {
        let mut replies = Vec::new();
        for turn in 0..TURNS {
            replies.push(reply(None, Some(turns[turn % turns.len()].clone()), "tool_calls", 2_500, 50));
            if turn >= first_compacted {
                replies.push(compactor_reply(compaction::CompactionStrategy::Narrative));
            }
        }
        let mut s = Scenario::new("repeated_large_turns", replies);
        s.tools = vec![Tool::Read, Tool::Bash];
        s.max_turns = Some(TURNS as u32);
        s.cfg = compaction_cfg(None);
        let ran = run_scenario(s);
        assert_eq!(
            ran.result.as_ref().unwrap_or_else(|e| panic!("{shape}: {e}")).terminal_reason,
            TerminalReason::EscalationTriggered(EscalationReason::CompactionUnproductive),
            "{shape}"
        );
        let compactions = events_of(&ran, "compaction");
        let limit = turns.len() + UNPRODUCTIVE_COMPACTION_TURNS as usize;
        assert!(compactions <= limit, "{shape}: {compactions} compactions, at most five after the last new call");
    }
}

#[path = "cut_turn_loop_tests.rs"]
mod cut_turn_loop;
