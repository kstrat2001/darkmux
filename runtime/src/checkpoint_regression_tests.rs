//! Checkpoint regressions, each a proven defect from a live dispatch or review: #1221.
//! `.mock` takes an `FnOnce` run once at registration; key mocks on the body instead.
#![allow(clippy::too_many_arguments)]

use super::tests::chat_response_json;
use super::*;
use crate::lmstudio::LmStudioClient;
use crate::test_support::GuardedMockServer;
use crate::trajectory::Trajectory;
use httpmock::prelude::*;

fn body_of(r: &HttpMockRequest) -> String {
    String::from_utf8_lossy(r.body.as_deref().unwrap_or(&[])).to_string()
}

/// No `usage` object, as some hosted endpoints and proxies send.
fn response_without_usage(content: &str, finish_reason: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "created": 1700000000,
        "model": "ignored-by-test",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": finish_reason,
        }],
    })
}

fn deliverable(o: &LoopOutcome) -> String {
    o.final_answer
        .clone()
        .filter(|a| !a.trim().is_empty())
        .or_else(|| {
            o.messages
                .iter()
                .rev()
                .find(|m| m.role == "assistant")
                .and_then(|m| m.content.clone())
        })
        .unwrap_or_else(|| "<empty>".into())
}

fn go(server: &GuardedMockServer, prefix: &str, max_turns: Option<u32>) -> Result<LoopOutcome> {
    let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
    let tmp = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let initial = vec![Message::system("test"), Message::user("go")];
    let tools: [Tool; 0] = [];
    let cfg = compaction::CompactionConfig::never_compact();
    run(
        &client,
        &client,
        "test-model",
        initial,
        &tools,
        &mut traj,
        false,
        &cfg,
        max_turns,
        None,
        Some(200),
        Some(200),
        std::collections::BTreeMap::new(),
        None,
    )
}

/// WORK LOST: a long repetitive answer with no thought is ruled degenerate: #1221.
#[test]
#[serial_test::serial]
fn a_repetitive_but_legitimate_answer_is_never_deleted() {
    let server = GuardedMockServer::start();
    let part_one = format!(
        "SECTION-ONE the audit of module alpha found the following items.\n{}",
        "- [ ] verify the handler returns the right status code\n".repeat(200)
    );
    let _m2 = server.mock_expect_zero(
        "the degeneracy verdict escalates before a second call is ever made on this \
         script, so the 'model converges after a nudge' continuation this mock scripts \
         is never reached — recorded, not fixed",
        move |when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|r: &HttpMockRequest| {
                    body_of(r).contains("repeated itself without converging")
                });
            then.status(200)
                .json_body(chat_response_json(Some("Done."), None, "stop", 100, 3));
        },
    );
    let _m1 = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| {
                !body_of(r).contains("repeated itself without converging")
            });
        then.status(200)
            .json_body(chat_response_json(Some(&part_one), None, "length", 100, 200));
    });

    let o = go(&server, "degen2", Some(6)).expect("Ok");
    let d = deliverable(&o);
    eprintln!("terminal={:?} deliverable={:?}", o.terminal_reason, d);
    assert!(
        d.contains("SECTION-ONE"),
        "regression: the whole first answer chunk was deleted by the \
         degeneracy verdict; the operator receives {d:?}"
    );
}

/// WORK LOST: `tool_calls` with an empty array mid-accumulation: #1221, #1123.
#[test]
#[serial_test::serial]
fn an_empty_tool_calls_turn_does_not_delete_the_accumulation() {
    let server = GuardedMockServer::start();
    let part_one = format!(
        "PART-ONE here are the first results.\n{}",
        (0..200).map(|j| format!("item{j} ")).collect::<String>()
    );
    let _m3 = server.mock_expect_zero(
        "the empty-tool-calls recovery budget is exhausted before this turn's nudge \
         earns a clean recovery on this script, so the 'recovered after the nudge' \
         continuation this mock scripts is never reached — recorded, not fixed",
        move |when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|r: &HttpMockRequest| {
                    let b = body_of(r);
                    !b.contains("PART-ONE") && b.contains("emitted reasoning tokens")
                });
            then.status(200)
                .json_body(chat_response_json(Some("Done."), None, "stop", 100, 3));
        },
    );
    let _m1 = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| {
                let b = body_of(r);
                !b.contains("PART-ONE") && !b.contains("emitted reasoning tokens")
            });
        then.status(200)
            .json_body(chat_response_json(Some(&part_one), None, "length", 100, 200));
    });
    let _m2 = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| body_of(r).contains("PART-ONE"));
        then.status(200).json_body(chat_response_json(
            None,
            Some(serde_json::json!([])),
            "tool_calls",
            100,
            5,
        ));
    });

    let o = go(&server, "emptytc2", Some(6)).expect("Ok");
    let d = deliverable(&o);
    eprintln!("terminal={:?} deliverable={:?}", o.terminal_reason, d);
    assert!(
        d.contains("PART-ONE"),
        "regression: the folded accumulation was pushed and then popped \
         by the empty-tool_calls recovery; the operator receives {d:?}"
    );
}

/// UNBOUNDED: after the forced conclude nothing judges the answer region: #1221.
/// A hang here is the finding.
#[test]
#[serial_test::serial]
fn a_repeating_answer_region_terminates_instead_of_running_forever() {
    let server = GuardedMockServer::start();
    let open_reasoning = format!(
        "<think>\n{}",
        "I should re-read the file again. ".repeat(200)
    );
    let _m_open = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| !body_of(r).contains("</think>"));
        then.status(200)
            .json_body(chat_response_json(Some(&open_reasoning), None, "length", 100, 200));
    });
    let repeating_answer = "The conclusion is that the handler is wrong. ".repeat(60);
    let _m_closed = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| body_of(r).contains("</think>"));
        then.status(200)
            .json_body(chat_response_json(Some(&repeating_answer), None, "length", 100, 200));
    });

    let o = go(&server, "unbounded", None);
    eprintln!("returned: {:?}", o.map(|x| x.terminal_reason));
}

/// SCRATCH LEAKED: an inline-think model closes its own block on a terminal turn: #1221.
#[test]
#[serial_test::serial]
fn the_models_own_think_close_on_a_terminal_turn_is_not_the_answer() {
    let server = GuardedMockServer::start();
    let opening = format!("<think>\nSCRATCH-A {}", (0..300).map(|j| format!("distinct reasoning step {j} about module alpha. ")).collect::<String>());
    let _m1 = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| !body_of(r).contains("SCRATCH-A"));
        then.status(200)
            .json_body(chat_response_json(Some(&opening), None, "length", 100, 200));
    });
    let concluding = "SCRATCH-B one last check before I answer.\n</think>\n\nThe handler is missing a status check.";
    let _m2 = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| body_of(r).contains("SCRATCH-A"));
        then.status(200)
            .json_body(chat_response_json(Some(concluding), None, "stop", 100, 30));
    });

    let o = go(&server, "ownclose", Some(6)).expect("Ok");
    let d = deliverable(&o);
    eprintln!("terminal={:?}\nDELIVERABLE={d:?}", o.terminal_reason);
    assert!(
        !d.contains("SCRATCH-B") && !d.contains("</think>"),
        "regression: the model's own trailing reasoning and its \
         `</think>` delimiter are handed over as the answer"
    );
}

/// WORK LOST + SCRATCH LEAKED: the same self-close at a checkpoint: #1221.
#[test]
#[serial_test::serial]
fn an_answer_after_the_models_own_think_close_is_delivered() {
    let server = GuardedMockServer::start();
    let opening = format!("<think>\nSCRATCH-A {}", (0..300).map(|j| format!("distinct reasoning step {j} about module alpha. ")).collect::<String>());
    let closing_then_answer = format!(
        "done deliberating.\n</think>\n\nANSWER-PART-ONE the handler is missing a status check. {}",
        "Detail sentence. ".repeat(40)
    );
    let _m3 = server.mock_expect_zero(
        "checkpoint 2 escalates before a third call is ever made on this script, so the \
         'delivers a further ANSWER-PART-TWO' continuation this mock scripts is never \
         reached — recorded, not fixed",
        move |when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(|r: &HttpMockRequest| body_of(r).contains("ANSWER-PART-ONE"));
            then.status(200)
                .json_body(chat_response_json(Some(" ANSWER-PART-TWO and that is all."), None, "stop", 100, 10));
        },
    );
    let _m1 = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| !body_of(r).contains("SCRATCH-A"));
        then.status(200)
            .json_body(chat_response_json(Some(&opening), None, "length", 100, 200));
    });
    let _m2 = server.mock(move |when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .matches(|r: &HttpMockRequest| {
                let b = body_of(r);
                b.contains("SCRATCH-A") && !b.contains("ANSWER-PART-ONE")
            });
        then.status(200)
            .json_body(chat_response_json(Some(&closing_then_answer), None, "length", 100, 200));
    });

    let o = go(&server, "strand", Some(6)).expect("Ok");
    let d = deliverable(&o);
    eprintln!("terminal={:?}\nDELIVERABLE={d:?}", o.terminal_reason);
    assert!(
        d.contains("ANSWER-PART-ONE"),
        "regression: committed answer text emitted after the model's own \
         `</think>` was filed as THOUGHT and never delivered — operator gets {d:?}"
    );
}

/// WORK LOST: a `length` finish with no usage object took the overflow error: #1221.
#[test]
#[serial_test::serial]
fn an_absent_usage_object_does_not_make_every_boundary_fatal() {
    // Why bounded: #3833.
    crate::test_support::within(std::time::Duration::from_secs(30), || {
    let server = GuardedMockServer::start();
    let answer: String = (0..200).map(|j| format!("word{j} ")).collect();
    let _m = server.mock(move |when, then| {
        when.method(POST).path("/v1/chat/completions");
        then.status(200)
            .json_body(response_without_usage(&answer, "length"));
    });

    let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
    let tmp = tempfile::Builder::new().prefix("nousage").tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let initial = vec![Message::system("test"), Message::user("go")];
    let tools: [Tool; 0] = [];
    let cfg = compaction::CompactionConfig::never_compact();

    let r = run(
        &client,
        &client,
        "test-model",
        initial,
        &tools,
        &mut traj,
        false,
        &cfg,
        Some(5),
        None,
        Some(200),
        Some(200),
        std::collections::BTreeMap::new(),
        None,
    );
    match r {
        Ok(o) => eprintln!("Ok: {:?} final={:?}", o.terminal_reason, o.final_answer),
        Err(e) => panic!("PROVEN: usage-absent boundary is a hard Err — {e}"),
    }
    });
}

/// A per-turn-cap salvage is not a terminal finish: #1959.
#[test]
#[serial_test::serial]
fn a_salvaged_mid_turn_does_not_fold_and_does_not_restore_cleared_content() {
    const MARKER: &str = "ACCUMULATED-THOUGHT-THAT-MUST-NOT-RETURN";
    let server = GuardedMockServer::start();

    // Novel text: a repeated phrase closes the thought and the test passes against the bug.
    let opening = format!(
        "<think>\n{MARKER} {}",
        (0..60)
            .map(|i| format!("examining module {i} for discarded results in path {i}. "))
            .collect::<String>()
    );
    let _m1 = server.mock(move |when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|r: &HttpMockRequest| {
            !body_of(r).contains(MARKER)
        });
        then.status(200)
            .json_body(chat_response_json(Some(&opening), None, "length", 100, 200));
    });

    let _m2 = server.mock(move |when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|r: &HttpMockRequest| {
            body_of(r).contains(MARKER)
        });
        then.status(200).json_body(chat_response_json(
            Some("truncated reasoning that ran past the cap"),
            Some(serde_json::json!([{
                "id": "call_1",
                "type": "function",
                "function": { "name": "echo", "arguments": "{\"text\":\"hi\"}" }
            }])),
            "length",
            100,
            200,
        ));
    });

    let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
    let tmp = tempfile::Builder::new().prefix("salvagefold").tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let initial = vec![Message::system("t"), Message::user("crawl")];
    let tools = [Tool::Echo];
    let cfg = compaction::CompactionConfig::never_compact();

    let o = run(
        &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
        Some(4), None, Some(200), Some(200), std::collections::BTreeMap::new(), None,
    )
    .expect("a salvaged mid-turn must not kill the dispatch");

    for m in o.messages.iter().filter(|m| m.role == "assistant") {
        let has_tools = m.tool_calls.as_ref().is_some_and(|t| !t.is_empty());
        if has_tools {
            let content = m.content.as_deref().unwrap_or("");
            assert!(
                !content.contains(MARKER),
                "the fold restored content that salvage deliberately cleared — \
                 a tool-call message must not also carry the accumulated body: {content:?}"
            );
        }
    }
}

/// A routine reasoning check-in must not tell the model to think less: #1959, #1221.
#[test]
#[serial_test::serial]
fn a_reasoning_checkpoint_dispatches_tools_without_nudging_the_model_to_think_less() {
    let server = GuardedMockServer::start();
    // Why a priming turn: #2164.
    let _priming = server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|req| {
            let b = body_of(req);
            b.matches("\"role\":\"tool\"").count() == 0
        });
        then.status(200).json_body(chat_response_json(
            Some("<think>brief</think>"),
            Some(serde_json::json!([{
                "id": "c0",
                "type": "function",
                "function": { "name": "echo", "arguments": "{\"text\":\"priming\"}" }
            }])),
            "tool_calls",
            100,
            20,
        ));
    });
    let _m = server.mock(|when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|req| {
            let b = body_of(req);
            b.matches("\"role\":\"tool\"").count() >= 1
        });
        then.status(200).json_body(chat_response_json(
            Some("<think>\nstill working through the call graph"),
            Some(serde_json::json!([{
                "id": "c1",
                "type": "function",
                "function": { "name": "echo", "arguments": "{\"text\":\"x\"}" }
            }])),
            "length",
            100,
            199,
        ));
    });

    let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
    let tmp = tempfile::Builder::new().prefix("nonudge").tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let initial = vec![Message::system("t"), Message::user("crawl")];
    let tools = [Tool::Echo];
    let cfg = compaction::CompactionConfig::never_compact();

    let o = run(
        &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
        Some(3), None, Some(5000), Some(200), std::collections::BTreeMap::new(), None,
    )
    .expect("a reasoning checkpoint carrying tool calls returns Ok");

    // By id: the priming turn's own call would satisfy a bare count: #2164.
    let has_c1_result = o
        .messages
        .iter()
        .any(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some("c1"));
    assert!(
        has_c1_result,
        "the well-formed tool call cut at the check-in interval must still be dispatched"
    );

    // A verbatim template phrase: a case-sensitive keyword filter could not fail.
    let nudged = o.messages.iter().any(|m| {
        m.role == "system"
            && m.content
                .as_deref()
                .map(|c| c.contains("Reduce reasoning length"))
                .unwrap_or(false)
    });
    assert!(
        !nudged,
        "a routine reasoning check-in must not inject a 'reduce your reasoning' \
         nudge — that is the one instruction measured to cost real findings"
    );
}

/// A non-reasoning model's first call is not capped by the reasoning interval: #2164.
/// Keyed on the request's own `max_tokens`, so the pre-fix code takes the truncated mock.
#[test]
#[serial_test::serial]
fn a_non_reasoning_models_first_call_is_not_capped_by_the_reasoning_interval() {
    let server = GuardedMockServer::start();

    let full_calls: Vec<serde_json::Value> = (0..15)
        .map(|i| {
            serde_json::json!({
                "id": format!("call_{i}"),
                "type": "function",
                "function": {
                    "name": "echo",
                    "arguments": format!("{{\"text\":\"payload-{i}-{}\"}}", "x".repeat(60)),
                },
            })
        })
        .collect();

    // The cap lands mid-serialization, so the last call is malformed: #1959.
    let mut truncated_calls = full_calls.clone();
    if let Some(last) = truncated_calls.last_mut() {
        last["function"]["arguments"] = serde_json::json!("{\"text\":\"cut off mid-j");
    }

    server.mock_expect_zero(
        "post-#2164, the first call always carries the large answer bound, so this \
         pre-#2164 (max_tokens<=1000) shape is never sent on current main",
        move |when, then| {
            when.method(POST).path("/v1/chat/completions").matches(|req| {
                let b = body_of(req);
                let v: serde_json::Value = serde_json::from_str(&b).unwrap_or_default();
                v.get("max_tokens").and_then(|m| m.as_u64()).map(|m| m <= 1000).unwrap_or(false)
                    && !b.contains("\"role\":\"tool\"")
            });
            then.status(200).json_body(chat_response_json(
                None,
                Some(serde_json::json!(truncated_calls.clone())),
                "length",
                100,
                999,
            ));
        },
    );
    server.mock(move |when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|req| {
            let b = body_of(req);
            let v: serde_json::Value = serde_json::from_str(&b).unwrap_or_default();
            v.get("max_tokens").and_then(|m| m.as_u64()).map(|m| m > 1000).unwrap_or(false)
                && !b.contains("\"role\":\"tool\"")
        });
        then.status(200).json_body(chat_response_json(
            None,
            Some(serde_json::json!(full_calls.clone())),
            "tool_calls",
            100,
            1200,
        ));
    });
    server.mock(move |when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|req| {
            body_of(req).contains("\"role\":\"tool\"")
        });
        then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 200, 5));
    });

    let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
    let tmp = tempfile::Builder::new().prefix("no-reasoning-first-call").tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let initial = vec![Message::system("t"), Message::user("do the batch")];
    let tools = [Tool::Echo];
    let cfg = compaction::CompactionConfig::never_compact();

    let outcome = run(
        &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
        Some(3), None, Some(50_000), Some(1000), std::collections::BTreeMap::new(), None,
    )
    .expect("turn 1's batch dispatches cleanly");

    let tool_msgs = outcome.messages.iter().filter(|m| m.role == "tool").count();
    assert_eq!(
        tool_msgs, 15,
        "all 15 tool calls must dispatch — a non-reasoning model's first call must not \
         be capped by the reasoning check-in interval (#2164)"
    );

    let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
    let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
    let events: Vec<serde_json::Value> =
        raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    assert!(
        !events
            .iter()
            .any(|v| v.get("type").and_then(|t| t.as_str()) == Some("dispatch.per_turn_cap.salvaged")),
        "no salvage should have been needed — the first call must have carried the answer \
         bound, not the reasoning check-in interval"
    );
    let not_applied_count = events
        .iter()
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("dispatch.reasoning_bound.not_applied"))
        .count();
    assert_eq!(
        not_applied_count, 1,
        "the detector is a ONE-SHOT latch: turn 1 shows real output with no reasoning and \
         fires it, but turn 2's conclude (also non-reasoning, also real output) must NOT \
         fire it again — got {not_applied_count} occurrences"
    );
}

/// `dispatch_has_reasoned` sees reasoning in `reasoning_content`, not only inline: #2164.
/// Turn 2's mock matches only the reasoning bound; a miss returns httpmock's 404.
#[test]
#[serial_test::serial]
fn a_separate_field_reasoning_turn_is_seen_even_when_it_also_dispatches_tools() {
    let server = GuardedMockServer::start();

    let mut turn1_body = chat_response_json(
        None,
        Some(serde_json::json!([{
            "id": "c1",
            "type": "function",
            "function": { "name": "echo", "arguments": "{\"text\":\"x\"}" }
        }])),
        "tool_calls",
        100,
        50,
    );
    turn1_body["choices"][0]["message"]["reasoning_content"] =
        serde_json::json!("working through it: check the file exists, then read it");
    server.mock(move |when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|req| {
            !body_of(req).contains("\"role\":\"tool\"")
        });
        then.status(200).json_body(turn1_body.clone());
    });

    let turn2 = server.mock(|when, then| {
        when.method(POST)
            .path("/v1/chat/completions")
            .body_contains("\"role\":\"tool\"")
            .body_contains("\"max_tokens\":100");
        then.status(200).json_body(chat_response_json(Some("done"), None, "stop", 150, 5));
    });

    let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
    let tmp = tempfile::Builder::new().prefix("separate-field-reasoning").tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let initial = vec![Message::system("t"), Message::user("go")];
    let tools = [Tool::Echo];
    let cfg = compaction::CompactionConfig::never_compact();

    let outcome = run(
        &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
        Some(3), None, Some(5000), Some(100), std::collections::BTreeMap::new(), None,
    )
    .expect(
        "turn 2 must carry the reasoning bound (max_tokens:100) — an Err here means it went \
         out under the answer bound instead, i.e. dispatch_has_reasoned missed turn 1's \
         separate-field reasoning (#2164 review)",
    );

    turn2.assert();
    assert_eq!(outcome.terminal_reason, TerminalReason::Stop);

    let traj_path = tmp.path().join(".darkmux-runtime/trajectory.jsonl");
    let raw = std::fs::read_to_string(&traj_path).expect("trajectory file exists");
    let events: Vec<serde_json::Value> =
        raw.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    assert!(
        !events
            .iter()
            .any(|v| v.get("type").and_then(|t| t.as_str()) == Some("dispatch.reasoning_bound.not_applied")),
        "the model DID reason (via reasoning_content) — the 'no reasoning region' detector \
         must not fire"
    );
}

/// A static because `.matches` takes a `fn` pointer; its one test is serial.
static ADJACENT_ASSISTANT_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn body_has_adjacent_assistants(r: &HttpMockRequest) -> bool {
    let b = body_of(r);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&b) else { return false };
    let Some(msgs) = v.get("messages").and_then(|m| m.as_array()) else { return false };
    let roles: Vec<&str> = msgs
        .iter()
        .filter_map(|m| m.get("role").and_then(|r| r.as_str()))
        .collect();
    if roles.windows(2).any(|w| w[0] == "assistant" && w[1] == "assistant") {
        ADJACENT_ASSISTANT_HITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    false
}

/// Never two consecutive assistant messages on the wire: #1959.
#[test]
#[serial_test::serial]
fn a_salvage_after_a_checkpoint_never_leaves_two_assistant_messages_adjacent() {
    const MARK: &str = "BANKED-REASONING";
    let server = GuardedMockServer::start();

    let opening = format!(
        "<think>\n{MARK} {}",
        (0..60).map(|i| format!("tracing call site {i} through module {i}. ")).collect::<String>()
    );

    // The detector registers first: httpmock serves the first-registered match: #2541, #2599.
    ADJACENT_ASSISTANT_HITS.store(0, std::sync::atomic::Ordering::SeqCst);
    let _detector = server.mock_expect_zero(
        "deliberately never meant to be served (see the doc comment above) — its real \
         job is the matcher closure's side-channel count, not its response",
        |when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .matches(body_has_adjacent_assistants);
            then.status(500).body("never served — this mock only observes");
        },
    );

    let _m1 = server.mock(move |when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|r: &HttpMockRequest| {
            !body_of(r).contains(MARK)
        });
        then.status(200)
            .json_body(chat_response_json(Some(&opening), None, "length", 100, 200));
    });
    let _m2 = server.mock(move |when, then| {
        when.method(POST).path("/v1/chat/completions").matches(|r: &HttpMockRequest| {
            body_of(r).contains(MARK)
        });
        then.status(200).json_body(chat_response_json(
            Some("cut mid-sentence but the call is well formed"),
            Some(serde_json::json!([{
                "id": "c1",
                "type": "function",
                "function": { "name": "echo", "arguments": "{\"text\":\"x\"}" }
            }])),
            "length",
            100,
            200,
        ));
    });

    let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
    let tmp = tempfile::Builder::new().prefix("adjacent").tempdir().unwrap();
    let mut traj = Trajectory::open(tmp.path());
    let initial = vec![Message::system("t"), Message::user("crawl")];
    let tools = [Tool::Echo];
    let cfg = compaction::CompactionConfig::never_compact();

    let o = run(
        &client, &client, "test-model", initial, &tools, &mut traj, false, &cfg,
        Some(4), None, Some(200), Some(200), std::collections::BTreeMap::new(), None,
    )
    .expect("Ok");

    // On the wire, not `o.messages`: later checkpoints clean the vector up.
    let malformed = ADJACENT_ASSISTANT_HITS.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        malformed, 0,
        "{malformed} outgoing request(s) carried two consecutive assistant \
         messages — an invalid conversation the provider answers with HTTP 500"
    );
    drop(o);
}
