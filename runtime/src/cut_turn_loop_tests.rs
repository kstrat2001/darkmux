//! A cut-off turn through the whole loop, on an endpoint that restarts it: #3856, #3866.

use super::*;

fn reasoning_reply(reasoning: &str, content: Option<&str>, finish: &str, completion: u32) -> Reply {
    let mut v = chat_response_json(content, None, finish, 100, completion);
    v["choices"][0]["message"]["reasoning_content"] = serde_json::json!(reasoning);
    (NOW, JSON, v.to_string())
}

fn fresh_reasoning(call: usize) -> String {
    (0..60)
        .map(|j| format!("step{call}x{j} weighs fact{call}a{j} against item{call}b{j}; "))
        .collect()
}

fn thinking_with(cap: u32, name: &'static str, replies: Vec<Reply>) -> Scenario {
    let mut s = restarting(name, replies);
    s.max_tokens_per_call = Some(cap);
    s.reasoning_interval = Some(cap);
    s
}

fn stalled(o: &LoopOutcome) -> bool {
    matches!(o.terminal_reason, TerminalReason::EscalationTriggered(EscalationReason::IntraTurnStallExhausted))
}

fn last_text(body: &str) -> String {
    last_texts(body, 1).remove(0)
}

#[test]
#[serial_test::serial]
fn answer_text_with_no_think_markup_after_a_separate_thought_is_all_delivered() {
    let parts = ["Part one of it. ", "Part two of it. ", "Part three of it. ", "The end."];
    let mut replies = vec![reasoning_reply(&fresh_reasoning(1), None, "length", 500)];
    replies.extend(parts[..3].iter().map(|p| reply(Some(p), None, "length", 100, 500)));
    replies.push(reply(Some(parts[3]), None, "stop", 100, 5));
    let ran = run_scenario(thinking_with(500, "unmarked_answer", replies));
    assert_eq!(delivered(ran), parts.concat());
}

#[test]
#[serial_test::serial]
fn a_thought_that_keeps_moving_is_never_cut_and_its_cut_answer_finishes() {
    for inline in [true, false] {
        let mut replies: Vec<Reply> = (1..=5)
            .map(|k| match inline {
                true => reply(Some(&format!("<think>\n{}", fresh_reasoning(k))), None, "length", 100, 500),
                false => reasoning_reply(&fresh_reasoning(k), None, "length", 500),
            })
            .collect();
        replies.push(match inline {
            true => reply(Some("<think>\nready\n</think>\nThe answer starts "), None, "length", 100, 500),
            false => reasoning_reply("ready", Some("The answer starts "), "length", 500),
        });
        replies.push(reply(Some("and ends."), None, "stop", 100, 5));
        let ran = run_scenario(thinking_with(500, "moving_thought", replies));
        for (i, body) in ran.requests.iter().enumerate().take(6).skip(1) {
            let sent = last_text(body);
            assert!(!sent.contains(crate::cut_turn::CUT_TURN_NOTE_CONCLUDE), "request {i}: {sent}");
            assert!(!sent.contains(STALL_NUDGE_MESSAGE), "request {i}: {sent}");
        }
        assert_eq!(delivered(ran), "The answer starts and ends.", "inline={inline}");
    }
}

/// The first 14 of 64 calls recorded live on 2026-12-21: #3866.
#[test]
#[serial_test::serial]
fn the_recorded_spin_is_closed_then_escalated_in_a_few_calls() {
    let calls: Vec<String> =
        serde_json::from_str(include_str!("../testdata/cut-turn/restart_spin.json")).unwrap();
    let replies = calls.iter().map(|c| reasoning_reply(c, None, "length", 300)).collect();
    let ran = run_scenario(thinking_with(300, "recorded_spin", replies));
    let sent: Vec<String> = ran.requests.iter().skip(1).map(|b| last_text(b)).collect();
    assert_eq!(ran.requests.len(), 10);
    assert!(sent.last().unwrap().contains(crate::cut_turn::CUT_TURN_NOTE_CONCLUDE), "{sent:?}");
    assert!(sent.iter().all(|t| !t.contains(STALL_NUDGE_MESSAGE)), "{sent:?}");
    assert!(sent.iter().all(|t| t.len() < 2_000), "{:?}", sent.iter().map(String::len).collect::<Vec<_>>());
    assert!(stalled(&ran.result.unwrap()));
}

#[test]
#[serial_test::serial]
fn a_separate_field_thought_stays_out_of_the_final_answer() {
    let ran = run_scenario(thinking_with(500, "separate_final", vec![
        reasoning_reply("a private line of thought ", None, "length", 500),
        reasoning_reply("still thinking", Some("The answer."), "stop", 5),
    ]));
    assert_eq!(delivered(ran), "The answer.");
}

#[test]
#[serial_test::serial]
fn the_window_is_measured_on_what_is_sent_not_on_the_banked_thought() {
    let mut s = thinking_with(500, "window", vec![
        reasoning_reply(&(1..=14).map(fresh_reasoning).collect::<String>(), None, "length", 500),
        reasoning_reply("ready", Some("Done."), "stop", 5),
    ]);
    s.cfg.context_window = Some(12_000);
    s.initial.push(tool_result("one line of a tool result\n".repeat(400)));
    let ran = run_scenario(s);
    assert_eq!(ran.requests[1].matches("one line of a tool result").count(), 400);
    assert_eq!(trims(&ran), []);
}

fn tool_result(content: String) -> Message {
    Message {
        role: "tool".into(),
        content: Some(content),
        tool_calls: None,
        tool_call_id: Some("c".into()),
        name: Some("read".into()),
        reasoning_content: None,
    }
}

fn trims(ran: &Ran) -> Vec<(u64, u64)> {
    render_events(ran.out_dir.path())
        .iter()
        .map(|e| serde_json::from_str::<serde_json::Value>(e).unwrap())
        .filter(|e| e["type"] == "dispatch.pre_send_bound")
        .map(|e| (e["tokens_before"].as_u64().unwrap(), e["tokens_after"].as_u64().unwrap()))
        .collect()
}

/// Why: #3866.
#[test]
#[serial_test::serial]
fn a_needed_trim_takes_only_what_the_note_needs() {
    let window = 12_000;
    let mut long = chat_response_json(None, None, "length", 10_000, 2_000);
    long["choices"][0]["message"]["reasoning_content"] = (1..=14).map(fresh_reasoning).collect::<String>().into();
    let mut s = thinking_with(2_000, "needed_trim", vec![
        (NOW, JSON, long.to_string()),
        reasoning_reply("ready", Some("Done."), "stop", 5),
    ]);
    s.cfg.context_window = Some(window);
    s.initial.push(tool_result("one line of a tool result\n".repeat(1_000)));
    let ran = run_scenario(s);
    let trims = trims(&ran);
    assert_eq!(trims.len(), 1, "{trims:?}");
    let (before, after) = trims[0];
    assert!(before < 2 * u64::from(window), "{trims:?}");
    assert!(after <= window.into() && after > u64::from(window) * 9 / 10, "{trims:?}");
}

/// Why: #2792, #3866.
#[test]
#[serial_test::serial]
fn the_endpoints_count_is_anchored_on_what_was_sent() {
    let long = |from: usize| (from..from + 8).map(fresh_reasoning).collect::<String>();
    let mut s = thinking_with(3_000, "anchor", vec![
        reasoning_reply(&long(1), None, "length", 3_000),
        reasoning_reply(&long(20), None, "length", 3_000),
        reasoning_reply("ready", Some("Done."), "stop", 5),
    ]);
    s.cfg.context_window = Some(9_000);
    s.initial.push(tool_result("a line that is not trimmed\n".repeat(500)));
    let ran = run_scenario(s);
    assert_eq!(trims(&ran), []);
    assert_eq!(delivered(ran), "Done.");
}

/// Why: #1221.
#[test]
#[serial_test::serial]
fn a_blank_reply_changes_nothing_a_continuing_endpoint_is_handed_back() {
    let mut s = Scenario::new("blank_reply", vec![
        reply(Some("The answer starts "), None, "length", 100, 500),
        reply(Some("\n\n"), None, "length", 100, 500),
        reply(Some("and ends."), None, "stop", 100, 5),
    ]);
    s.max_tokens_per_call = Some(500);
    assert_eq!(last_text(&run_scenario(s).requests[2]), "The answer starts ");
}

#[test]
#[serial_test::serial]
fn a_stall_that_ends_the_dispatch_hands_over_the_answer_text_of_its_last_call() {
    let mut s = restarting("exhausted_mid_answer", vec![reply(Some("The answer so far"), None, "length", 100, 500)]);
    s.max_stall_recoveries = Some(0);
    let o = run_scenario(s).result.unwrap();
    assert!(stalled(&o));
    assert_eq!(o.final_answer.as_deref(), Some("The answer so far"));
}

#[test]
#[serial_test::serial]
fn a_tool_call_cut_in_half_on_a_stalled_call_is_recorded_as_discarded() {
    let half = calls(&[("read", r#"{"path": "/wor"#)]);
    let mut s = Scenario::new("stalled_half_call", vec![
        reply(Some("The answer starts "), None, "length", 100, 500),
        reply(None, Some(half), "length", 100, 500),
        reply(Some("and ends."), None, "stop", 100, 5),
    ]);
    s.max_tokens_per_call = Some(500);
    let ran = run_scenario(s);
    let events = render_events(ran.out_dir.path());
    assert_eq!(events.iter().filter(|e| e.contains("discarded")).count(), 1, "{events:?}");
}

#[test]
#[serial_test::serial]
fn a_literal_think_pair_in_the_answer_never_enters_the_thought() {
    let mut s = Scenario::new("literal_pair", vec![
        reasoning_reply("a plan", Some("Write "), "length", 500),
        reply(Some("`<think>x</think>` around "), None, "length", 100, 500),
        reply(Some("it."), None, "stop", 100, 5),
    ]);
    s.max_tokens_per_call = Some(500);
    let ran = run_scenario(s);
    assert_eq!(last_text(&ran.requests[2]), "<think>\na plan\n</think>\nWrite `<think>x</think>` around ");
    assert_eq!(delivered(ran), "Write `<think>x</think>` around it.");
}

fn turn_after(continues_by_note: bool, slices: &[(&str, &str)]) -> TurnAccum {
    let mut turn = TurnAccum { continues_by_note, ..TurnAccum::default() };
    let mut messages = vec![Message::user("u")];
    for (reasoning, content) in slices {
        turn.absorb_reply(reasoning, content);
        turn.hand_back(&mut messages);
    }
    turn
}

#[test]
fn each_reply_shape_banks_its_reasoning_once_and_its_answer_whole() {
    // (restarts, slices, thought, answer): #3856.
    type Row = (bool, &'static [(&'static str, &'static str)], &'static str, &'static str);
    let both: &[Row] = &[
        (false, &[("R one ", ""), ("R two", "Ans")], "R one R two", "Ans"),
        (false, &[("", "<think>\nR\n</think>\n\nAns")], "R", "Ans"),
        (false, &[("R", "<think>\nR\n</think>\n\nAns")], "R", "Ans"),
        (false, &[("sep ", "<think>\ninl\n</think>\n\nAns")], "sep inl", "Ans"),
        (false, &[("sep ", "<think>\ninl")], "sep inl", ""),
        (false, &[("inl", "<think>\ninl")], "<think>\ninl", ""),
        (false, &[("", "<think>\nR one "), ("", "R two</think>\nAns")], "<think>\nR one R two", "\nAns"),
        (false, &[("", "<think>\nR\n</think>\n    return x\n")], "R", "    return x\n"),
        (false, &[("R", "Use `</think>` to ")], "R", "Use `</think>` to "),
        (false, &[("", "<think>\nré日本\n</think>\n日本 é")], "ré日本", "日本 é"),
        (false, &[("", "<think>\n\n</think>\n\nAns")], "", "Ans"),
    ];
    let restarts: &[Row] = &[
        (true, &[("R", ""), ("", "Use `</think>` to ")], "R", "Use `</think>` to "),
        (true, &[("R", "def f():\n"), ("", "<think>\nS\n</think>\n    return 1\n")], "RS", "def f():\n    return 1\n"),
        (true, &[("", "<think>\nR "), ("", "The answer")], "<think>\nR ", "The answer"),
        (true, &[("we should read the file ", ""), ("", "we should read the file now")], "we should read the file ", "we should read the file now"),
        (true, &[("", "<think>\nwe should read the file "), ("we should read the file ", "Use `</think>` ")], "<think>\nwe should read the file ", "Use `</think>` "),
        (true, &[("", "<think>\nR one "), ("", "R two</think>\nAns")], "<think>\nR one R two", "\nAns"),
    ];
    let shared = both.iter().flat_map(|r| [(false, r.1, r.2, r.3), (true, r.1, r.2, r.3)]);
    for (by_note, slices, thought, answer) in shared.chain(restarts.iter().copied()) {
        let turn = turn_after(by_note, slices);
        assert_eq!((turn.thought.as_str(), turn.answer.as_str()), (thought, answer), "{by_note} {slices:?}");
    }
}

#[test]
fn an_empty_think_block_is_still_handed_back_closed() {
    let turn = turn_after(false, &[("", "<think>\n\n</think>\n\nAns")]);
    assert_eq!(turn.prefill_body(), "<think>\n\n</think>\nAns");
}

#[test]
fn a_note_hands_back_one_calls_worth_of_thought_and_the_whole_answer() {
    let note_for = |own_opener: bool, closed: bool, thought: &str| {
        let turn = TurnAccum {
            thought: if own_opener { format!("<think>\n{thought}") } else { thought.into() },
            answer: if closed { "The whole answer so far".into() } else { String::new() },
            is_reasoning: true,
            think_closed: closed,
            carries_own_opener: own_opener,
            continues_by_note: true,
            note_tail_bytes: Some(10),
            ..TurnAccum::default()
        };
        turn.note_carrying(&turn.prefill_body())
    };
    for own_opener in [false, true] {
        assert_eq!(note_for(own_opener, false, "0123456789"), crate::cut_turn::note("<think>\n0123456789", false));
        assert_eq!(note_for(own_opener, false, "x0123456789"), crate::cut_turn::tail_note("<think>\n0123456789", false));
        assert_eq!(
            note_for(own_opener, true, "says </think> 0123456789"),
            crate::cut_turn::tail_note("<think>\n0123456789\n</think>\nThe whole answer so far", true)
        );
    }
}

#[test]
fn rereads_are_counted_in_a_row_and_start_over_with_progress_or_a_new_turn() {
    let thought = "we should inspect the config file before we answer the question at hand ";
    let reread = "once more: we should inspect the config file before we answer the question at hand";
    let mut turn = turn_after(true, &[(thought, "")]);
    let step = |turn: &mut TurnAccum, reasoning: &str, content: &str| {
        let slice = turn.slice_kind(reasoning, content);
        turn.count(slice);
        (slice, turn.rereads_in_a_row, turn.stalls(slice, 2))
    };
    assert_eq!(step(&mut turn, reread, ""), (SliceKind::Reread, 1, true), "the next one would reach the budget");
    assert_eq!(step(&mut turn, "", ""), (SliceKind::Nothing, 1, true));
    assert_eq!(step(&mut turn, "a different consideration comes to mind here", ""), (SliceKind::Progress, 0, false));
    assert_eq!(step(&mut turn, reread, "The answer"), (SliceKind::Progress, 0, false), "answer text is progress");
    assert_eq!(step(&mut turn, reread, ""), (SliceKind::Reread, 1, true));
    turn.abandon(&mut vec![]);
    assert_eq!(turn.rereads_in_a_row, 0, "a new turn");
    let mut continues = turn_after(false, &[(thought, "")]);
    assert_eq!(step(&mut continues, reread, "").0, SliceKind::Progress, "LM Studio reads no note");
}

#[test]
fn a_reread_stalls_only_once_as_many_in_a_row_as_the_stall_budget() {
    let after = |n: u32| TurnAccum { rereads_in_a_row: n, ..TurnAccum::default() };
    assert!(!after(0).stalls(SliceKind::Reread, 2));
    assert!(after(1).stalls(SliceKind::Reread, 2));
    assert!(!after(1).stalls(SliceKind::Reread, 3));
    assert!(after(0).stalls(SliceKind::Nothing, 9));
    assert!(!after(9).stalls(SliceKind::Progress, 0));
}

/// Why: #3858.
#[test]
#[serial_test::serial]
fn a_stalled_open_thought_is_handed_back_closed_with_no_nudge() {
    let ran = run_scenario(thinking_with(500, "empty_mid_thought", vec![
        reasoning_reply("a short plan", None, "length", 500),
        reply(None, None, "length", 100, 500),
        reply(Some("The answer."), None, "stop", 100, 5),
    ]));
    let note = crate::cut_turn::note("<think>\na short plan\n</think>\n", true);
    assert_eq!(last_text(&ran.requests[2]), format!("do the task\n\n{note}"));
    assert_eq!(delivered(ran), "The answer.");
}

#[test]
#[serial_test::serial]
fn a_finished_reply_is_read_by_how_its_thought_was_marked() {
    let finish = |first: Reply, last: &str| {
        delivered(run_scenario(thinking_with(500, "finish", vec![first, reply(Some(last), None, "stop", 100, 5)])))
    };
    let inline = || reply(Some("<think>\nwe should read the config file first "), None, "length", 100, 500);
    let separate = || reasoning_reply("we should read the config file first ", None, "length", 500);
    assert_eq!(finish(inline(), "read the config file first and say so."), "read the config file first and say so.");
    assert_eq!(finish(inline(), ""), "we should read the config file first");
    assert_eq!(finish(inline(), "then reply</think>The answer."), "The answer.");
    assert_eq!(finish(separate(), "Write `</think>` last."), "Write `</think>` last.");
    assert_eq!(finish(inline(), "<think>\nstill going"), "we should read the config file first still going");
}
