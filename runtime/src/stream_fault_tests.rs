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
}

fn delta(content: &str, finish: Option<&str>) -> String {
    let choice = serde_json::json!({"index": 0, "delta": {"content": content}, "finish_reason": finish});
    format!("data: {}\n\n", serde_json::json!({"id": "c", "choices": [choice]}))
}

fn read_request(sock: &std::net::TcpStream) {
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
    let _ = head.read_exact(&mut vec![0u8; length]);
}

fn answer(mut sock: std::net::TcpStream, served: Served) {
    read_request(&sock);
    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
    let (Served::Closed(body) | Served::Silent(body)) = &served;
    let _ = sock.write_all(body.as_bytes());
    let _ = sock.flush();
    if matches!(served, Served::Silent(_)) {
        std::thread::sleep(SILENCE);
    }
}

/// The last reply repeats.
fn server(replies: Vec<Served>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for (n, conn) in listener.incoming().enumerate() {
            let Ok(sock) = conn else { return };
            let served = replies.get(n).or(replies.last()).unwrap().clone();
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
    let client = LmStudioClient::with_base_url_and_read_timeout(server(replies), READ_TIMEOUT);
    let tmp = tempfile::Builder::new().prefix("stream-fault").tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let outcome = run_with_sleeper(
        &client, &client, "m", vec![Message::system("s"), Message::user("go")], &[Tool::Read], &mut traj, true,
        &compaction::CompactionConfig::never_compact(), Some(8), None, Some(4_000), Some(1_000), Some(1_000),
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
    assert_eq!(r.escalated(), Some(EscalationReason::EndpointWentSilent));
    assert!(r.faults().iter().all(|f| f == "went_silent"), "{:?}", r.faults());
    let said = r.events.iter().find(|v| v["type"] == "dispatch.escalation.triggered").expect("recorded");
    assert_eq!(said["reason"], "escalation_endpoint_went_silent");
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
    assert_eq!(r.escalated(), Some(EscalationReason::EndpointWentSilent));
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

/// The silence that ends the run counts, even where no recovery was left to spend.
#[test]
#[serial_test::serial]
fn a_silence_that_finds_the_budget_spent_is_the_servers() {
    assert_eq!(ran(vec![Served::Silent(String::new())], 0).escalated(), Some(EscalationReason::EndpointWentSilent));
    assert_eq!(
        ran(vec![Served::Silent(String::new()), calls(&[])], 1).escalated(),
        Some(EscalationReason::EndpointWentSilent)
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
    assert_eq!(r.escalated(), Some(EscalationReason::EndpointWentSilent));
}
