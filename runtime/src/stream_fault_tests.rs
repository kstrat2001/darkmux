//! Replies the server broke off: recorded, and never counted as the model's own stall. Why: #3999.

use super::*;
use std::io::{BufRead, Read, Write};
use std::time::Duration;

const SILENCE: Duration = Duration::from_millis(1_500);
const READ_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone)]
enum Served {
    /// A close-delimited stream: these bytes, then the connection ends.
    Closed(String),
    /// These bytes, then nothing, with the connection held open.
    Silent(String),
    Json(serde_json::Value),
}

fn delta(content: &str, finish: Option<&str>) -> String {
    let choice = serde_json::json!({"index": 0, "delta": {"content": content}, "finish_reason": finish});
    format!("data: {}\n\n", serde_json::json!({"id": "c", "choices": [choice]}))
}

fn read_request(sock: &std::net::TcpStream) -> String {
    let mut head = std::io::BufReader::new(sock.try_clone().unwrap());
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if head.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    let _ = head.read_exact(&mut body);
    String::from_utf8_lossy(&body).into_owned()
}

fn answer(mut sock: std::net::TcpStream, served: Served) {
    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
    let body = match &served {
        Served::Closed(body) | Served::Silent(body) => body.clone(),
        Served::Json(reply) => reply.to_string(),
    };
    let _ = sock.write_all(body.as_bytes());
    let _ = sock.flush();
    if matches!(served, Served::Silent(_)) {
        std::thread::sleep(SILENCE);
    }
}

/// The last reply repeats.
fn server(replies: Vec<Served>) -> String {
    server_with_compactor(replies, None)
}

/// A request naming the compactor gets its summary, and uses up none of the replies.
fn server_with_compactor(replies: Vec<Served>, summary: Option<serde_json::Value>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut next = 0;
        for conn in listener.incoming() {
            let Ok(sock) = conn else { return };
            let compacts = read_request(&sock).contains("test-compactor");
            let served = match summary.clone().filter(|_| compacts) {
                Some(s) => Served::Json(s),
                None => replies.get(next).or(replies.last()).unwrap().clone(),
            };
            next += usize::from(!compacts);
            std::thread::spawn(move || answer(sock, served));
        }
    });
    format!("http://{addr}/v1")
}

struct Ran {
    outcome: LoopOutcome,
    events: Vec<serde_json::Value>,
}

impl Ran {
    fn faults(&self) -> Vec<serde_json::Value> {
        let completed = self.events.iter().filter(|v| v["type"] == "model.completed");
        completed.map(|v| v["stream_fault"].clone()).collect()
    }

    fn escalated(&self) -> Option<EscalationReason> {
        match self.outcome.terminal_reason {
            TerminalReason::EscalationTriggered(r) => Some(r),
            _ => None,
        }
    }
}

fn ran(replies: Vec<Served>, stalls: u32) -> Ran {
    ran_for(replies, stalls, 8)
}

fn ran_for(replies: Vec<Served>, stalls: u32, turns: u32) -> Ran {
    ran_at(server(replies), vec![Message::system("s"), Message::user("go")], &compaction::CompactionConfig::never_compact(), stalls, turns)
}

fn ran_at(url: String, thread: Vec<Message>, cfg: &compaction::CompactionConfig, stalls: u32, turns: u32) -> Ran {
    let client = LmStudioClient::with_base_url_and_read_timeout(url, READ_TIMEOUT);
    let tmp = tempfile::Builder::new().prefix("stream-fault").tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let outcome = run_with_sleeper(
        &client, &client, "m", thread, &[Tool::Read], &mut traj, true,
        cfg, Some(turns), None, Some(4_000), Some(1_000), Some(1_000),
        Some(stalls), std::collections::BTreeMap::new(), None, tmp.path(), "test-role", None, &RealSleeper,
    )
    .expect("the run ends with a word, not an error");
    drop(traj);
    let raw = std::fs::read_to_string(tmp.path().join(".darkmux-runtime").join("trajectory.jsonl")).unwrap();
    Ran { outcome, events: raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect() }
}

/// The loop reads it as a clean stop, as decided in #3746; only the record says more.
#[test]
#[serial_test::serial]
fn a_reply_the_server_closed_without_any_end_is_recorded_and_still_stops_the_run() {
    let r = ran(vec![Served::Closed(delta("half an ans", None))], 3);
    assert_eq!(r.outcome.terminal_reason, TerminalReason::Stop);
    assert_eq!(r.outcome.messages.last().unwrap().content.as_deref(), Some("half an ans"));
    assert_eq!(r.faults(), vec![serde_json::json!("closed_early")]);
}

/// Each of the two alone is an end, so an engine that never sends `[DONE]` is not caught.
#[test]
#[serial_test::serial]
fn a_finish_reason_or_an_end_mark_alone_is_a_whole_reply() {
    for body in [delta("done", Some("stop")), format!("{}data: [DONE]\n\n", delta("done", None))] {
        let r = ran(vec![Served::Closed(body.clone())], 3);
        assert_eq!(r.outcome.terminal_reason, TerminalReason::Stop, "{body}");
        assert_eq!(r.faults(), vec![serde_json::Value::Null], "{body}");
    }
}

#[test]
#[serial_test::serial]
fn a_server_that_answers_and_then_says_nothing_ends_the_run_with_its_own_reason() {
    let r = ran(vec![Served::Silent(String::new())], 2);
    assert_eq!(r.escalated(), Some(EscalationReason::EndpointBrokeOff));
    assert!(r.faults().iter().all(|f| f == "went_silent"), "{:?}", r.faults());
    let said = r.events.iter().find(|v| v["type"] == "dispatch.escalation.triggered").expect("recorded");
    assert_eq!(said["reason"], "escalation_endpoint_broke_off");
}

/// The model's own stalls keep their reason.
#[test]
#[serial_test::serial]
fn empty_cut_replies_are_still_the_models_stall() {
    let r = ran(vec![Served::Closed(format!("{}data: [DONE]\n\n", delta("", Some("length"))))], 2);
    assert_eq!(r.escalated(), Some(EscalationReason::IntraTurnStallExhausted));
}

#[test]
#[serial_test::serial]
fn one_silent_stream_in_the_budget_is_enough_to_not_blame_the_model() {
    let empty = Served::Closed(format!("{}data: [DONE]\n\n", delta("", Some("length"))));
    let r = ran(vec![Served::Silent(String::new()), empty], 2);
    assert_eq!(r.escalated(), Some(EscalationReason::EndpointBrokeOff));
}

fn stall() -> Served {
    Served::Closed(format!("{}data: [DONE]\n\n", delta("", Some("length"))))
}

fn calls(names: &[&str]) -> Served {
    let calls: Vec<_> = names
        .iter()
        .map(|n| serde_json::json!({"index": 0, "id": "a", "type": "function", "function": {"name": n, "arguments": "{\"path\":\"/none\"}"}}))
        .collect();
    let choice = serde_json::json!({"index": 0, "delta": {"tool_calls": calls}, "finish_reason": "tool_calls"});
    Served::Closed(format!("data: {}\n\ndata: [DONE]\n\n", serde_json::json!({"id": "c", "choices": [choice]})))
}

/// A call cut off while the server wrote it: its arguments, or its name, end early.
fn cut_call(name: &str) -> Served {
    let call = serde_json::json!({"index": 0, "id": "a", "type": "function", "function": {"name": name, "arguments": "{\"path\":\"/no"}});
    let choice = serde_json::json!({"index": 0, "delta": {"tool_calls": [call]}, "finish_reason": null});
    Served::Closed(format!("data: {}\n\n", serde_json::json!({"id": "c", "choices": [choice]})))
}

/// Why: #3999. The run stops where it did; only who is blamed changes.
#[test]
#[serial_test::serial]
fn a_broken_reply_among_invalid_calls_is_the_servers() {
    let (cut, invalid) = (|| cut_call("rea"), || calls(&["no_such_tool"]));
    for replies in [vec![cut(), cut(), invalid()], vec![cut(), invalid(), invalid()], vec![invalid(), invalid(), cut()]] {
        let r = ran(replies, 3);
        assert_eq!((r.escalated(), r.faults().len()), (Some(EscalationReason::EndpointBrokeOff), 3));
    }
    let models = ran(vec![cut(), calls(&["read"]), invalid(), invalid(), invalid()], 3);
    assert_eq!(models.escalated(), Some(EscalationReason::MalformedToolCallsExhausted), "a call that ran ends the streak");
}

/// Why: #3999, #3707.
#[test]
#[serial_test::serial]
fn a_broken_reply_in_a_repeat_is_the_servers() {
    let repeat = crate::cycle_detector::UNBROKEN_REPEAT_LIMIT;
    let same = || cut_call("read");
    let whole = |n: usize| std::iter::repeat_with(|| calls(&["read"])).take(n);
    let all_cut = ran_for(std::iter::repeat_with(same).take(repeat).collect(), 3, 40);
    assert_eq!(all_cut.escalated(), Some(EscalationReason::EndpointBrokeOff));
    let models = ran_for(std::iter::once(same()).chain(whole(repeat)).collect(), 3, 40);
    assert_eq!(models.escalated(), Some(EscalationReason::CycleUnbroken), "the cut call was another one");
}

/// The same read after every compaction, once the first reply read `first`; `cut` are the replies the server broke off.
fn rereads(first: &str, cut: std::ops::Range<usize>) -> Ran {
    let reply = |n: usize| {
        let arguments = serde_json::json!({"path": if n == 0 { first } else { "/none" }}).to_string();
        let call = serde_json::json!({"index": 0, "id": "a", "type": "function", "function": {"name": "read", "arguments": arguments}});
        let finish = (!cut.contains(&n)).then_some("tool_calls");
        let choice = serde_json::json!({"index": 0, "delta": {"tool_calls": [call]}, "finish_reason": finish});
        let usage = serde_json::json!({"prompt_tokens": 9_000, "completion_tokens": 50, "total_tokens": 9_050});
        Served::Closed(format!("data: {}\n\n", serde_json::json!({"id": "c", "choices": [choice], "usage": usage})))
    };
    let summary = tests::chat_response_json(Some(tests::SHORT_SUMMARY), None, "stop", 500, 30);
    let url = server_with_compactor((0..40).map(reply).collect(), Some(summary));
    ran_at(url, tests::seeded_thread(), &tests::productive_compaction_cfg(), 3, 40)
}

/// Why: #3999, #3013.
#[test]
#[serial_test::serial]
fn a_broken_reply_in_a_reread_loop_is_the_servers() {
    assert_eq!(rereads("/none", 0..0).escalated(), Some(EscalationReason::CompactionRereadLoop));
    assert_eq!(rereads("/none", 2..3).escalated(), Some(EscalationReason::EndpointBrokeOff));
    assert_eq!(rereads("/other", 0..1).escalated(), Some(EscalationReason::CompactionRereadLoop), "it broke off before the loop began");
}

/// Why: #3999, #2633. An answer that repeats, in a reply that is cut at its cap or goes silent.
#[test]
#[serial_test::serial]
fn a_repeating_answer_that_went_silent_is_the_servers() {
    let text = "the same line again and again\n".repeat(12);
    let whole = Served::Closed(format!("{}data: [DONE]\n\n", delta(&text, Some("length"))));
    assert_eq!(ran(vec![whole], 3).escalated(), Some(EscalationReason::IntraTurnStallExhausted));
    assert_eq!(ran(vec![Served::Silent(delta(&text, None))], 3).escalated(), Some(EscalationReason::EndpointBrokeOff));
}

#[test]
fn a_reply_broken_off_before_the_streak_excuses_nothing() {
    let broke_on = |turn| loop_deciders::LoopState { turns: 9, broken_reply_turn: turn, ..Default::default() };
    for (turn, want) in [
        (None, EscalationReason::CycleUnbroken),
        (Some(4), EscalationReason::CycleUnbroken),
        (Some(5), EscalationReason::EndpointBrokeOff),
        (Some(9), EscalationReason::EndpointBrokeOff),
    ] {
        assert_eq!(broke_on(turn).blame_since(5, EscalationReason::CycleUnbroken), want, "{turn:?}");
    }
}

/// The silence that ends the run counts, even where no recovery was left to spend.
#[test]
#[serial_test::serial]
fn a_silence_that_finds_the_budget_spent_is_the_servers() {
    assert_eq!(ran(vec![Served::Silent(String::new())], 0).escalated(), Some(EscalationReason::EndpointBrokeOff));
    assert_eq!(
        ran(vec![Served::Silent(String::new()), calls(&[])], 1).escalated(),
        Some(EscalationReason::EndpointBrokeOff)
    );
}

#[test]
#[serial_test::serial]
fn a_silence_the_run_worked_off_no_longer_excuses_the_model() {
    let r = ran(vec![Served::Silent(String::new()), calls(&["read"]), stall()], 1);
    assert_eq!(r.escalated(), Some(EscalationReason::IntraTurnStallExhausted));
}

#[test]
#[serial_test::serial]
fn a_turn_cut_by_silence_to_its_continuation_limit_is_the_servers() {
    let parts = ["The river runs north. ", "A mill stands there. ", "Its wheel is oak. ", "Nobody grinds now. ", "Swallows nest inside. ", "Rain fills the race. "];
    let r = ran(parts.iter().map(|p| Served::Silent(delta(p, None))).collect(), 3);
    assert_eq!(r.escalated(), Some(EscalationReason::EndpointBrokeOff));
}
