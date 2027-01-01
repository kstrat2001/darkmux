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
        (false, &[("", "The tag `</think>` closes a block and ")], "", "The tag `</think>` closes a block and "),
        (false, &[("", "<think>\nthe `</think>` tag ends it, so I go on\n</think>\n\nAns")], "the `</think>` tag ends it, so I go on", "Ans"),
        (false, &[("R", "Ans one "), ("", "<think>\nR2\n</think>\n\nand two ")], "RR2", "Ans one and two "),
        (false, &[("", "R\n</think>\nAns")], "R\n", "\nAns"),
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
        let slice = turn.slice_kind(reasoning, content, false);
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

const CUT_DRAFT: &str =
    "Let me draft it. \"A pepper mill cracks whole peppercorns. Freshly ground pepper is more fragrant than pre";
const REQUOTED: &str = "Freshly ground pepper is more fragrant than pre-ground pepper. The grinder has ";

#[test]
#[serial_test::serial]
fn an_answer_that_opens_by_requoting_the_cut_thought_is_all_delivered() {
    let inline = format!("<think>\n{CUT_DRAFT}");
    let run = |first: Reply, rest: &[&str]| {
        let mut replies = vec![first, reply(Some(REQUOTED), None, "length", 100, 500)];
        replies.extend(rest[1..].iter().map(|c| reply(Some(c), None, "length", 100, 500)));
        replies.push(reply(Some(rest[0]), None, "stop", 100, 5));
        delivered(run_scenario(thinking_with(500, "requoted_answer", replies)))
    };
    let first = || reply(Some(&inline), None, "length", 100, 500);
    assert_eq!(run(first(), &["two burrs."]), format!("{REQUOTED}two burrs."));
    assert_eq!(run(first(), &["burrs.", "two "]), format!("{REQUOTED}two burrs."));
    assert_eq!(run(first(), &["burrs.", "The grinder has two "]), format!("{REQUOTED}two burrs."));
    assert_eq!(run(first(), &["\n</think>\n\nTwo burrs."]).trim(), "Two burrs.", "a real close makes it thought");
    assert_eq!(run(first(), &["burrs.", "\n</think>\n\nTwo "]).trim(), "Two burrs.", "and so does one in a cut reply");
    let separate = reasoning_reply(CUT_DRAFT, None, "length", 500);
    assert_eq!(run(separate, &["two burrs."]), format!("{REQUOTED}two burrs."));
}

/// `stalls` are the unmarked cut replies between the cut inline thought and the finished one.
fn after_stalls(thought: &str, stalls: &[&str], last: &str) -> String {
    let mut replies = vec![reply(Some(&format!("<think>\n{thought}")), None, "length", 100, 500)];
    replies.extend(stalls.iter().map(|c| match c.is_empty() {
        true => reply(None, None, "length", 100, 500),
        false => reply(Some(c), None, "length", 100, 500),
    }));
    replies.push(reply(Some(last), None, "stop", 100, 5));
    delivered(run_scenario(thinking_with(500, "unmarked_stall", replies)))
}

#[test]
#[serial_test::serial]
fn a_thought_repeated_without_its_mark_never_reaches_the_answer() {
    let thought = fresh_reasoning(1);
    let reread = format!("{thought}{thought}");
    let again = format!("{thought}{thought}{thought}");
    let answer = "Here is the answer.";
    assert_eq!(after_stalls(&thought, &[&thought], answer), answer, "an exact repeat");
    assert_eq!(after_stalls(&thought, &[&reread, &again], answer), answer, "rereads up to the budget");
    assert_eq!(after_stalls(&thought, &[&reread, &thought], answer), answer, "a reread, then an exact repeat");
    assert_eq!(after_stalls(&thought, &[&again, &again], answer), answer, "three in the first reread");
    assert_eq!(after_stalls(&thought, &[&reread, &format!("{reread}{again}")], answer), answer, "two, then five");
    let half: String = thought.chars().take(thought.chars().count() / 2).collect();
    assert_eq!(after_stalls(&thought, &[&format!("{again}{half}")], answer), answer, "the last repeat cut off");
    assert_eq!(after_stalls(&thought, &[&format!("{thought}ok")], answer), answer, "a repeat and a stray word");
}

#[test]
fn only_repeats_of_the_whole_thought_are_left_out_of_the_unmarked_text() {
    let unmarked = |thought: &str, reply: &str| {
        turn_after(true, &[("", &format!("<think>\n{thought}")), ("", reply)]).unmarked
    };
    let thought = "We read the config file.";
    assert_eq!(unmarked(thought, &format!("{thought}\n{thought}\n{thought}\n")), "", "on lines of their own");
    assert_eq!(unmarked(thought, &format!("{thought} {thought} {thought} We read the con")), "", "the last one cut");
    for more in ["It names two burrs.", "42.", "We read the\nconfig file."] {
        let reply = format!("{thought} {thought} {thought} {more}");
        assert_eq!(unmarked(thought, &reply), reply, "{more}");
    }
    let code = "    assert_eq!(left, right);\n";
    assert_eq!(unmarked(code, &code.repeat(2)), code.repeat(2), "a code line can be meant twice");
}

#[test]
#[serial_test::serial]
fn a_stall_after_an_unmarked_answer_began_keeps_what_was_answered() {
    let full = format!("{REQUOTED}two burrs.");
    assert_eq!(after_stalls(CUT_DRAFT, &[REQUOTED, ""], "two burrs."), full, "an empty reply");
    assert_eq!(after_stalls(CUT_DRAFT, &[REQUOTED, REQUOTED], "two burrs."), full, "the opening repeated");
    let draft_again = CUT_DRAFT.split_once("whole").unwrap().1.trim_end_matches("pre");
    let from_the_draft = format!("whole{draft_again}pre-ground pepper. The grinder has ");
    assert_eq!(after_stalls(CUT_DRAFT, &[&from_the_draft, &from_the_draft], "two burrs."), format!("{from_the_draft}two burrs."), "a longer opening repeated");
    assert_eq!(after_stalls(CUT_DRAFT, &[REQUOTED, "The grinder has two "], "burrs."), full, "a short step on");
}

#[test]
fn a_continuing_endpoints_requote_stays_in_the_thought_when_it_closes() {
    let mut turn = turn_after(false, &[("", "<think>\nwe read the config file "), ("", "read the config file and")]);
    turn.close_thought();
    assert_eq!(turn.answer, "");
}

#[test]
fn a_new_turn_forgets_the_requote_of_the_one_before() {
    let mut turn = turn_after(true, &[("", "<think>\nwe read the config file "), ("", "read the config file and")]);
    turn.abandon(&mut vec![]);
    turn.close_thought();
    assert_eq!(turn.answer, "");
}

#[test]
#[serial_test::serial]
fn a_requote_that_reopens_the_think_block_stays_thought() {
    let first = "<think>\nwe should read the config file first ";
    let ran = run_scenario(thinking_with(500, "requote_reopened", vec![
        reply(Some(first), None, "length", 100, 500),
        reply(Some(&format!("{first}and then the tests ")), None, "length", 100, 500),
        reply(Some("The answer."), None, "stop", 100, 5),
    ]));
    assert_eq!(delivered(ran), "The answer.");
}

#[test]
#[serial_test::serial]
fn a_patterned_thought_about_new_items_is_not_closed() {
    type Line = fn(usize) -> String;
    let shapes: [Line; 3] = [
        |n| format!("- [x] src/file{n}.rs: read it, no unwrap on user input, no change needed here\n"),
        |n| format!("{{\"id\": {n}, \"kind\": \"invoice\", \"currency\": \"USD\", \"paid\": true, \"cents\": {}}},\n", n * 37),
        |n| format!("    if let Some(v) = args.get(\"key{n}\") {{ cfg.key{n} = v.parse().map_err(|e| bad(e))?; }}\n"),
    ];
    for line in shapes {
        let part = |c: usize| (c * 24..c * 24 + 24).map(line).collect::<String>();
        let mut replies: Vec<Reply> = (0..5).map(|c| reasoning_reply(&part(c), None, "length", 500)).collect();
        replies.push(reasoning_reply("that is all", Some("All checked."), "stop", 5));
        let ran = run_scenario(thinking_with(500, "patterned", replies));
        assert!(ran.requests.iter().all(|b| !b.contains("Do not reason further")), "{}", line(1));
        assert_eq!(delivered(ran), "All checked.");
    }
}

fn reread_again(times: usize) -> Reply {
    reasoning_reply(&format!("look {times} more: {}", fresh_reasoning(1)), None, "length", 500)
}

#[test]
#[serial_test::serial]
fn rereads_spend_none_of_the_budget_a_later_answer_needs() {
    for (budget, rereads) in [(1, 1), (2, 3)] {
        let mut replies = vec![reasoning_reply(&fresh_reasoning(1), None, "length", 500)];
        replies.extend((0..rereads).map(reread_again));
        replies.extend(["The answer starts ", "and goes on "].map(|c| reply(Some(c), None, "length", 100, 500)));
        replies.push(reply(Some("and ends."), None, "stop", 100, 5));
        let mut s = thinking_with(500, "rereads_then_answer", replies);
        s.max_stall_recoveries = Some(budget);
        assert_eq!(delivered(run_scenario(s)), "The answer starts and goes on and ends.", "budget {budget}");
    }
}

#[test]
#[serial_test::serial]
fn an_empty_reply_after_a_closed_thought_spends_the_budget_and_the_answer_finishes() {
    let ran = run_scenario(thinking_with(500, "empty_after_close", vec![
        reasoning_reply("a plan", Some("The answer starts "), "length", 500),
        reply(None, None, "length", 100, 500),
        reply(Some("and ends."), None, "stop", 100, 5),
    ]));
    assert_eq!(delivered(ran), "The answer starts and ends.");
}

#[test]
#[serial_test::serial]
fn a_closed_thought_reread_as_often_as_the_stall_budget_escalates() {
    let mut replies = vec![reasoning_reply(&fresh_reasoning(1), None, "length", 500)];
    replies.extend((0..9).map(reread_again));
    let ran = run_scenario(thinking_with(500, "rereads_after_close", replies));
    assert_eq!(ran.requests.len(), 5, "two close the thought, two more end the dispatch");
    assert!(stalled(&ran.result.unwrap()));
}

#[test]
#[serial_test::serial]
fn a_per_call_cap_of_zero_hands_back_the_whole_thought() {
    let ran = run_scenario(thinking_with(0, "cap_zero", vec![
        reasoning_reply("a plan in full", None, "length", 500),
        reply(Some("Done."), None, "stop", 100, 5),
    ]));
    let note = crate::cut_turn::note("<think>\na plan in full", false);
    assert_eq!(last_text(&ran.requests[1]), format!("do the task\n\n{note}"));
}

#[test]
#[serial_test::serial]
fn a_reply_cut_inside_a_tool_call_is_not_a_reread() {
    let cut_call = |lead: &str| {
        let half = calls(&[("edit", r#"{"path": "/w/a", "new_string": "fn a"#)]);
        let mut v = chat_response_json(None, Some(half), "length", 100, 500);
        v["choices"][0]["message"]["reasoning_content"] =
            format!("{lead}The parser drops the last row, so I will rewrite the file and then run the tests. ").into();
        (NOW, JSON, v.to_string())
    };
    let ran = run_scenario(thinking_with(500, "cut_call", vec![
        cut_call("I have what I need. "),
        cut_call("OK. "),
        cut_call("Right, again. "),
        reply(Some("Done."), None, "stop", 100, 5),
    ]));
    let note = last_text(&ran.requests[3]);
    assert!(note.contains(crate::cut_turn::CUT_TURN_NOTE_CONTINUE), "{note}");
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }

    fn words(&mut self, tag: &str) -> String {
        let letters = |n: u64| (0..6).map(|i| char::from(b'a' + (n >> (4 * i) & 15) as u8)).collect::<String>();
        (0..3 + self.roll(5)).map(|_| format!("{tag}{} ", letters(self.roll(u64::MAX)))).collect()
    }
}

/// One generated restarting turn: its `(reasoning, content)` replies and the answer they hold.
fn generated_turn(dice: &mut Dice) -> (Vec<(String, String)>, String) {
    let (calls, marks) = (2 + dice.roll(4), dice.roll(3));
    let first_answer = dice.roll(calls);
    let (mut slices, mut answer, mut last_thought) = (Vec::new(), String::new(), String::new());
    for call in 0..calls {
        let inline = marks == 1 || (marks == 2 && dice.roll(2) == 1);
        let answers = call >= first_answer;
        let thinks = call == 0 || !answers || dice.roll(2) == 0;
        let thought = if thinks { dice.words("t") } else { String::new() };
        let requoted = if dice.roll(3) == 0 { last_thought.clone() } else { String::new() };
        let (mut reasoning, mut content) = (String::new(), String::new());
        match (thinks, inline) {
            (true, true) => content = format!("<think>\n{requoted}{thought}{}", if answers { "\n</think>\n\n" } else { "" }),
            (true, false) => reasoning = format!("{requoted}{thought}"),
            (false, _) => {}
        }
        if answers {
            let lead = if thinks || call != first_answer { String::new() } else { requoted };
            let part = lead + &dice.words("a");
            content += &part;
            answer += &part;
        }
        if thinks {
            last_thought = thought;
        }
        slices.push((reasoning, content));
    }
    (slices, answer)
}

#[test]
fn generated_restarting_turns_deliver_their_answer_and_nothing_else() {
    let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
    for _ in 0..2_000 {
        let (slices, answer) = generated_turn(&mut dice);
        let mut turn = TurnAccum { continues_by_note: true, ..TurnAccum::default() };
        let mut messages = vec![Message::user("u")];
        let (last, cut) = slices.split_last().unwrap();
        for (reasoning, content) in cut {
            turn.absorb_reply(reasoning, content);
            turn.hand_back(&mut messages);
        }
        let mut done = Message::assistant_prefill(last.1.clone());
        turn.fold(&mut messages, &mut done);
        assert_eq!(done.content.unwrap(), answer, "{slices:?}");
    }
}

fn finish_turn(by_note: bool, cut: &[(&str, &str)], last: (&str, &str)) -> String {
    let as_reply = |(reasoning, content): (&str, &str), finish: &str| match reasoning.is_empty() {
        true => reply(Some(content), None, finish, 100, 500),
        false => reasoning_reply(reasoning, Some(content), finish, 500),
    };
    let mut replies: Vec<Reply> = cut.iter().map(|s| as_reply(*s, "length")).collect();
    replies.push(as_reply(last, "stop"));
    let mut s = thinking_with(500, "finish_turn", replies);
    if !by_note {
        s.assistant_prefill = crate::cut_turn::AssistantPrefill::Continues;
    }
    delivered(run_scenario(s))
}

/// Why: #3966.
#[test]
#[serial_test::serial]
fn a_cut_thought_is_not_delivered_with_the_answer() {
    for by_note in [false, true] {
        let run = |cut: &[(&str, &str)], last| finish_turn(by_note, cut, last);
        assert_eq!(run(&[("T1", "")], ("", "The answer.")), "The answer.", "{by_note}");
        assert_eq!(run(&[("T1", "")], ("T2", "The answer.")), "The answer.", "{by_note}");
        assert_eq!(run(&[("T1", "")], ("T2", "Write </think> last.")), "Write </think> last.", "{by_note}");
        assert_eq!(run(&[("T1", ""), ("", "Ans one ")], ("", "and two.")), "Ans one and two.", "{by_note}");
        assert_eq!(run(&[("T1", ""), ("", "Ans one ")], ("", "")), "Ans one ", "{by_note}");
        assert_eq!(run(&[("T1", ""), ("", "Ans one "), ("T2", "and two ")], ("", "end.")), "Ans one and two end.", "{by_note}");
        assert_eq!(run(&[("R", "Ans one ")], ("I think I am finished here", "")), "Ans one ", "{by_note}");
        assert_eq!(run(&[("T1", ""), ("", "Ans one ")], ("I am finished", "")), "Ans one ", "{by_note}");
    }
    let closes = finish_turn(false, &[("T1", ""), ("", "more thought ")], ("", "and more\n</think>\n\nThe answer."));
    assert_eq!(closes.trim(), "The answer.");
}

/// Why it is still handed over: #1221, #3966.
#[test]
#[serial_test::serial]
fn a_turn_that_never_answered_hands_over_its_open_thought() {
    for by_note in [false, true] {
        assert_eq!(finish_turn(by_note, &[("private thought ", "")], ("", "")), "private thought ");
    }
    assert_eq!(finish_turn(false, &[("T1 ", "")], ("T2", "")), "T1 T2");
    let mut s = thinking_with(500, "cap_mid_thought", vec![reasoning_reply("private thought ", None, "length", 500)]);
    s.max_cumulative_tokens = Some(500);
    let o = run_scenario(s).result.unwrap();
    assert_eq!(o.final_answer.as_deref(), Some("private thought "));
}

/// Why: #3966.
#[test]
fn only_a_turn_with_nothing_but_reasoning_is_reported_as_unanswered() {
    assert!(turn_after(false, &[("T1", "")]).holds_only_reasoning());
    assert!(!turn_after(false, &[("T1", "Ans")]).holds_only_reasoning());
    assert!(!turn_after(false, &[("", "Ans")]).holds_only_reasoning());
}

/// Why: #3966.
#[test]
#[serial_test::serial]
fn a_resumed_turn_keeps_the_unmarked_answer_text_it_had_banked() {
    let mut s = Scenario::new("resume_unmarked", vec![reply(Some("and two."), None, "stop", 120, 5)]);
    s.resume_from = Some(checkpoint::RunCheckpoint {
        schema_version: checkpoint::CHECKPOINT_SCHEMA_VERSION,
        role_id: "test-role".into(),
        messages: vec![
            Message::system("test system"),
            Message::user("do the task"),
            Message::assistant_prefill("<think>\nT1Ans one "),
        ],
        turns: 1,
        total_completion_tokens: 500,
        compactions: 0,
        pending_hand_back: Some(checkpoint::PendingHandBack {
            thought: "T1Ans one ".into(),
            is_reasoning: true,
            unmarked: "Ans one ".into(),
            ..Default::default()
        }),
        pending_tool_calls: None,
        pending_tool_calls_seq_base: 0,
        pending_head_started: false,
        written_at_unix_ms: 0,
    });
    assert_eq!(delivered(run_scenario(s)), "Ans one and two.");
}

/// Why: #3965.
#[test]
fn the_first_reply_that_shows_how_reasoning_is_marked_decides_for_the_dispatch() {
    use crate::cut_turn::ThinkMarks;
    let bare = "R\n</think>\nAns";
    let mut field = turn_after(false, &[("R", "Ans")]);
    field.abandon(&mut vec![]);
    field.absorb_reply("", bare);
    assert_eq!((field.marks, field.answer.as_str()), (Some(ThinkMarks::Field), bare));
    let mut template = turn_after(false, &[("", bare)]);
    template.abandon(&mut vec![]);
    template.absorb_reply("", "S</think>Ans");
    assert_eq!((template.marks, template.answer.as_str()), (Some(ThinkMarks::Template), "Ans"));
    assert_eq!(turn_after(false, &[("", "<think>\nR")]).marks, Some(ThinkMarks::Inline));
    assert_eq!(turn_after(false, &[("", "plain")]).marks, None);
}

fn restarted(cut: &[&str], last: &str) -> String {
    let mut replies: Vec<Reply> = cut.iter().map(|c| reply(Some(c), None, "length", 100, 500)).collect();
    replies.push(reply(Some(last), None, "stop", 100, 5));
    delivered(run_scenario(restarting("restarted", replies)))
}

const BANKED: &str = "Alpha beta gamma delta. Epsilon zeta eta theta. ";

/// Why: #3857.
#[test]
#[serial_test::serial]
fn a_requote_cut_before_it_reaches_the_seam_is_not_delivered_twice() {
    let requote = "Alpha beta gamma delta. Epsilon zeta";
    let full = format!("{BANKED}Iota kappa.");
    assert_eq!(restarted(&[BANKED, requote], &full), full);
    assert_eq!(restarted(&[BANKED, requote], "Iota kappa."), full);
    let thinks_again = format!("<think>\na new thought\n</think>\n\n{requote}");
    assert_eq!(restarted(&[BANKED, &thinks_again], "Iota kappa."), full);
}

/// Why: #3857.
#[test]
#[serial_test::serial]
fn a_finished_reply_that_says_an_earlier_sentence_again_is_kept() {
    let again = "Alpha beta gamma delta. Epsilon zeta";
    assert_eq!(restarted(&[BANKED], again), format!("{BANKED}{again}"));
}

/// Why: #3857.
#[test]
#[serial_test::serial]
fn a_cut_reply_that_leaves_the_requote_for_new_text_is_kept_whole() {
    let differs = "Alpha beta gamma delta. Epsilon differs ";
    assert_eq!(restarted(&[BANKED, differs], "here."), format!("{BANKED}{differs}here."));
}

/// Why: #3857.
#[test]
fn a_continuing_endpoints_repeat_is_never_trimmed() {
    let repeat = "Alpha beta gamma delta. Epsilon zeta";
    assert_eq!(turn_after(false, &[("", BANKED), ("", repeat)]).answer, format!("{BANKED}{repeat}"));
}

/// Why: #3859.
#[test]
#[serial_test::serial]
fn a_code_line_repeated_across_the_cut_is_delivered_twice() {
    let line = "    assert_eq!(a, b);\n";
    let head = format!("fn t() {{\n{line}");
    assert_eq!(restarted(&[&head], &format!("{line}}}\n")), format!("{head}{line}}}\n"));
    assert_eq!(restarted(&[&head, line], "}\n"), format!("{head}{line}}}\n"));
}

/// Why: #3857.
#[test]
fn text_past_a_repeat_at_the_seam_is_kept_though_it_was_said_before() {
    let banked = "Alpha beta gamma. Delta eta. Alpha beta gamma. ";
    let turn = turn_after(true, &[("", banked), ("", "Alpha beta gamma. Delta eta")]);
    assert_eq!(turn.answer, format!("{banked}Delta eta"));
}

/// No `usage`, as a whole reply or as a stream. Why: #3074.
fn uncounted_thought(call: usize, streaming: bool) -> Reply {
    let thought = fresh_reasoning(call);
    if streaming {
        let choice = serde_json::json!({"index": 0, "delta": {"reasoning_content": thought}, "finish_reason": "length"});
        let chunk = serde_json::json!({"id": "c", "choices": [choice]});
        return (NOW, SSE, format!("data: {chunk}\n\ndata: [DONE]\n\n"));
    }
    let mut v = chat_response_json(None, None, "length", 100, 500);
    v["choices"][0]["message"]["reasoning_content"] = thought.into();
    v.as_object_mut().unwrap().remove("usage");
    (NOW, JSON, v.to_string())
}

/// Why: #3074.
#[test]
#[serial_test::serial]
fn a_thought_an_endpoint_never_counts_still_ends_at_the_window_and_at_the_cap() {
    assert_eq!(fresh_reasoning(1).len(), 2_550, "638 tokens a call at four bytes each");
    for streaming in [false, true] {
        let scenario = || {
            let mut s = thinking_with(500, "uncounted", (1..=30).map(|k| uncounted_thought(k, streaming)).collect());
            s.streaming = streaming;
            s
        };
        let mut windowed = scenario();
        windowed.cfg.context_window = Some(4_000);
        let ran = run_scenario(windowed);
        assert_eq!(ran.requests.len(), 7, "streaming={streaming}");
        let ended = TerminalReason::EscalationTriggered(EscalationReason::TurnContinuationsExhausted);
        assert_eq!(ran.result.unwrap().terminal_reason, ended);
        let mut capped = scenario();
        capped.max_cumulative_tokens = Some(2_000);
        let ran = run_scenario(capped);
        assert_eq!(ran.requests.len(), 4, "streaming={streaming}");
        let ended = TerminalReason::EscalationTriggered(EscalationReason::CumulativeTokensExceeded);
        assert_eq!(ran.result.unwrap().terminal_reason, ended);
    }
}

/// Why: #3074.
#[test]
#[serial_test::serial]
fn a_reported_count_is_never_replaced_by_the_length_of_the_text() {
    let mut replies: Vec<Reply> = (1..=8).map(|k| reasoning_reply(&fresh_reasoning(k), None, "length", 10)).collect();
    replies.push(reasoning_reply("ready", Some("Done."), "stop", 5));
    let mut s = thinking_with(500, "counted", replies);
    s.cfg.context_window = Some(4_000);
    s.max_cumulative_tokens = Some(2_000);
    assert_eq!(delivered(run_scenario(s)), "Done.");
}

/// Why: #3074.
#[test]
fn only_a_cut_call_with_text_and_no_count_is_estimated() {
    let estimate = |finish: &str, message: serde_json::Value, usage: serde_json::Value| {
        let response = serde_json::json!({
            "id": "c",
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": usage,
        });
        uncounted_cut_estimate(&serde_json::from_value(response).unwrap())
    };
    let none = serde_json::Value::Null;
    let text = serde_json::json!({"role": "assistant", "content": "12345678"});
    let all = serde_json::json!({
        "role": "assistant", "content": "1234", "reasoning_content": "12345678",
        "tool_calls": calls(&[("read", "{\"a\":1")]),
    });
    assert_eq!(estimate("length", text.clone(), none.clone()), Some(2));
    assert_eq!(estimate("length", all, none.clone()), Some(6), "4 + 8 + 4 + 6 bytes, rounded up");
    assert_eq!(estimate("length", text.clone(), serde_json::json!({"prompt_tokens": 9})), Some(2));
    assert_eq!(estimate("length", text.clone(), serde_json::json!({"completion_tokens": 9})), None);
    assert_eq!(estimate("stop", text, none.clone()), None);
    assert_eq!(estimate("length", serde_json::json!({"role": "assistant", "content": ""}), none), None);
}

const FENCED_THINK: &str = "Example:\n```\n<think>\nplan\n</think>\n```\nDone.";

/// Why: #3965.
#[test]
#[serial_test::serial]
fn a_literal_think_block_in_a_code_block_does_not_end_the_thought() {
    assert_eq!(finish_turn(false, &[("T1", "")], ("", FENCED_THINK)), FENCED_THINK);
    assert_eq!(finish_turn(true, &[("", "<think>\nR ")], ("", FENCED_THINK)), FENCED_THINK);
    let (cut, last) = FENCED_THINK.split_at(FENCED_THINK.rfind("plan\n").unwrap());
    assert_eq!(finish_turn(false, &[("T1", ""), ("", cut)], ("", last)), FENCED_THINK, "cut inside the block");
    let (cut, last) = FENCED_THINK.split_at(FENCED_THINK.rfind("Done").unwrap());
    assert_eq!(finish_turn(true, &[("", "<think>\nR "), ("", cut)], ("", last)), FENCED_THINK);
}

/// Why: #3965.
#[test]
#[serial_test::serial]
fn a_real_close_after_a_code_block_ends_the_thought_though_the_block_was_left_open() {
    let slices = [
        ("R\n```\nx\n```\n", "so\n</think>\n\nAns"),
        ("R\n```\nx", "\n```\nso\n</think>\n\nAns"),
        ("R ", "\n```\n</think>\n```\nso\n</think>\n\nAns"),
        ("R\n```\nx", "so\n</think>\n\nAns"),
    ];
    for (thought, last) in slices {
        let inline = format!("<think>\n{thought}");
        assert_eq!(finish_turn(false, &[(thought, "")], ("", last)).trim(), "Ans", "{last:?}");
        assert_eq!(finish_turn(false, &[("", &inline)], ("", last)).trim(), "Ans", "{last:?}");
        assert_eq!(finish_turn(true, &[("", &inline)], ("", last)).trim(), "Ans", "{last:?}");
    }
}

/// Why: #3965.
#[test]
fn a_template_thought_cut_inside_a_code_block_still_ends_at_its_close() {
    let mut turn = turn_after(false, &[("", "R\n</think>\nAns")]);
    turn.abandon(&mut vec![]);
    turn.absorb_reply("", "S\n```\nx");
    turn.absorb_reply("", "\n```\nso\n</think>\nAns");
    assert!(turn.think_closed);
}

fn stopped_at_a_limit(slices: &[(&str, &str)], limit: fn(&mut Scenario)) -> Option<String> {
    let replies = slices.iter().map(|(r, c)| reasoning_reply(r, Some(c), "length", 500)).collect();
    let mut s = thinking_with(500, "limit_mid_answer", replies);
    s.assistant_prefill = crate::cut_turn::AssistantPrefill::Continues;
    limit(&mut s);
    let ran = run_scenario(s);
    assert_eq!(ran.requests.len(), slices.len());
    ran.result.unwrap().final_answer
}

/// Why: #3966.
#[test]
#[serial_test::serial]
fn a_turn_a_limit_stops_mid_answer_hands_over_the_answer_without_the_thought() {
    let limits: [fn(&mut Scenario); 2] =
        [|s| s.max_cumulative_tokens = Some(1_000), |s| s.cfg.context_window = Some(1_000)];
    for limit in limits {
        assert_eq!(stopped_at_a_limit(&[("T1 ", ""), ("", "Ans one ")], limit).as_deref(), Some("Ans one "));
        assert_eq!(stopped_at_a_limit(&[("T1 ", ""), ("T2 ", "")], limit).as_deref(), Some("T1 T2 "));
    }
}

/// Why: #3857.
#[test]
#[serial_test::serial]
fn a_whole_restatement_is_delivered_once_though_the_cut_fell_inside_a_word() {
    let full = "Alpha beta gamma delta. Epsilon zeta eta.";
    assert_eq!(restarted(&["Alpha beta gamma delta. Epsilon ze"], full), full);
    let banked = "Intro. Alpha beta gamma delta. Epsilon ze";
    assert_eq!(restarted(&[banked], full), format!("{banked}{full}"), "a partial overlap keeps the word rule");
}

/// `off` measures nothing, as the stream gate records it: #3766.
#[test]
#[serial_test::serial]
fn a_checkpoint_records_a_ratio_only_where_the_policy_measures() {
    for (policy, measures) in [("off", false), ("record", true)] {
        let looped = "the same thing over and over ".repeat(400);
        let replies = vec![reasoning_reply(&looped, None, "length", 500), reply(Some("Done."), None, "stop", 100, 5)];
        let ran = run_scenario_with(thinking_with(500, "policy_measures", replies), || {
            std::env::set_var("DARKMUX_RUNTIME_DETECTION_DEGENERACY_POLICY", policy)
        });
        let events = render_events(ran.out_dir.path());
        let checkpoint = events.iter().find(|e| e.contains("\"dispatch.checkpoint\"")).unwrap();
        let checkpoint: serde_json::Value = serde_json::from_str(checkpoint).unwrap();
        assert_eq!(checkpoint["policy"], policy);
        assert_eq!(checkpoint["tail_ratio"].is_null(), !measures, "{checkpoint}");
        assert_eq!(checkpoint["would_conclude"].is_null(), !measures, "{checkpoint}");
    }
}

/// (case, the endpoint restarts, the cut slices, the finished one, what is delivered)
type Sequence = (&'static str, &'static [bool], &'static [(&'static str, &'static str)], (&'static str, &'static str), &'static str);

const BOTH: &[bool] = &[false, true];
const CONTINUES: &[bool] = &[false];
const RESTARTS: &[bool] = &[true];

/// Why: #3974.
#[test]
#[serial_test::serial]
fn a_cut_turn_delivers_the_whole_answer_and_only_the_answer() {
    let rows: &[Sequence] = &[
        ("a literal opener", BOTH, &[("R", "The `<think>` tag ")], ("", "opens a block."), "The `<think>` tag opens a block."),
        ("a literal opener, no thought", BOTH, &[("", "The `<think>` tag ")], ("", "opens a block."), "The `<think>` tag opens a block."),
        ("a template thought cut before its close", BOTH, &[("", "R one ")], ("", "R two\n</think>\n\nAns"), "\n\nAns"),
        ("a template thought cut twice", BOTH, &[("", "R one "), ("", "R two ")], ("", "R three\n</think>\n\nAns"), "\n\nAns"),
        ("a template thought closed in a cut reply", BOTH, &[("", "R one "), ("", "R two\n</think>\n\nAns ")], ("", "ends."), "\n\nAns ends."),
        ("a template thought in each restarted reply", RESTARTS, &[("", "R\n</think>\n\nAns one ")], ("", "R2\n</think>\n\nand two."), "\n\nAns one and two."),
        ("an inline thought from a template endpoint", RESTARTS, &[("", "R\n</think>\n\nAns one ")], ("", "<think>\nR2\n</think>\n\nand two."), "\n\nAns one and two."),
        ("a bare tag inside a line of a template endpoint's answer", RESTARTS, &[("", "R\n</think>\n\nAns one ")], ("", "names </think> here."), "\n\nAns one names </think> here."),
        ("one thought in both channels, in an open fence", RESTARTS, &[("R", "Use:\n```\n")], ("S", "<think>\nS\n</think>\nx\n```\nDone."), "Use:\n```\nx\n```\nDone."),
        ("a literal opener the answer leads up to", CONTINUES, &[("R", "An example:\n"), ("", "<think>\nplan ")], ("", "more"), "An example:\n<think>\nplan more"),
        ("an answer, then an inline thought cut before its close", CONTINUES, &[("", "Ans one "), ("", "<think>\nR2 ")], ("", "more\n</think>\n\nand two."), "Ans one \n\nand two."),
        ("an answer, then an inline thought cut twice", CONTINUES, &[("", "Ans one "), ("", "<think>\nR2 "), ("", "more ")], ("", "still\n</think>\n\nand two."), "Ans one \n\nand two."),
        ("an answer, then a thought in the field closed in the text", CONTINUES, &[("", "Ans one "), ("R2", "")], ("", "more\n</think>\n\nand two."), "Ans one \n\nand two."),
        // A known limit: a template's thought cut before its close reads the same (#3974).
        ("a bare tag on its own line, and nothing ever marked as thought", BOTH, &[("", "The tag is\n")], ("", "</think>\non its own line."), "\non its own line."),
        ("a tag in a tilde fence", BOTH, &[("", "Use:\n~~~\n")], ("", "</think>\n~~~\nDone."), "Use:\n~~~\n</think>\n~~~\nDone."),
        ("a think block in an open tilde fence", CONTINUES, &[("R", "Use:\n~~~\n"), ("", "<think>\nplan ")], ("", "more\n</think>\n~~~\nDone."), "Use:\n~~~\n<think>\nplan more\n</think>\n~~~\nDone."),
        ("a tilde rule inside a line is no fence", BOTH, &[("", "R ~~~ one ")], ("", "R two\n</think>\n\nAns"), "\n\nAns"),
        ("a heading underlined in tildes", BOTH, &[("", "Plan\n~~~~\nR one ")], ("", "R two\n</think>\n\nAns"), "\n\nAns"),
        ("blank reasoning and an answer", BOTH, &[("", "<think>\n \n</think>\nAns one ")], ("", "and two."), "Ans one and two."),
        ("a template endpoint's answer naming the tag", BOTH, &[("", "R\n</think>\n\nUse ")], ("", "`</think>` last."), "\n\nUse `</think>` last."),
        (
            "a reopened thought that never closes",
            CONTINUES,
            &[("R", "Ans one "), ("", "<think>\nR2 ")],
            ("", "more"),
            "Ans one R2 more",
        ),
        (
            "a block that closes inside a line is the answer's own",
            CONTINUES,
            &[("R", "Ans one "), ("", "<think>\nx ")],
            ("", "y</think> z\n</think>\n\nand two."),
            "Ans one <think>\nx y</think> z\n</think>\n\nand two.",
        ),
        (
            "a reopened thought cut before its close",
            CONTINUES,
            &[("", "<think>\nR\n</think>\n\nAns one "), ("", "<think>\nR2 ")],
            ("", "more\n</think>\n\nand two."),
            "Ans one and two.",
        ),
        (
            "a reopened thought cut twice, closed in a cut reply",
            CONTINUES,
            &[("R", "Ans one "), ("", "<think>\nR2 "), ("", "more "), ("", "still\n</think>\n\nand ")],
            ("", "two."),
            "Ans one and two.",
        ),
        (
            "a literal block the answer leads up to, cut inside",
            CONTINUES,
            &[("R", "An example:\n"), ("", "<think>\nplan ")],
            ("", "more\n</think>\n\nis a block."),
            "An example:\n<think>\nplan more\n</think>\n\nis a block.",
        ),
        (
            "a real close between two quotations",
            BOTH,
            &[("", "<think>\nSay \"hi\"</think>\"Hello\" is the greeting. ")],
            ("", "Bye."),
            "\"Hello\" is the greeting. Bye.",
        ),
        (
            "a literal block in an open fence",
            RESTARTS,
            &[("R", "Use:\n```\n")],
            ("", "<think>\nplan\n</think>\n```\nDone."),
            "Use:\n```\n<think>\nplan\n</think>\n```\nDone.",
        ),
        (
            "a fresh thought where thoughts are inline, in an open fence",
            RESTARTS,
            &[("", "<think>\nR\n</think>\nUse:\n```\n")],
            ("", "<think>\nplan\n</think>\nx\n```\nDone."),
            "Use:\n```\nx\n```\nDone.",
        ),
    ];
    let mut wrong = Vec::new();
    for (case, endpoints, cut, last, delivered) in rows {
        for &by_note in *endpoints {
            let got = finish_turn(by_note, cut, *last);
            if got != *delivered {
                wrong.push(format!("{case}, restarts={by_note}: {got:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Why: #3974.
#[test]
fn a_new_turn_forgets_where_the_last_one_reopened_its_thought() {
    let mut turn = turn_after(false, &[("R", "A long first answer "), ("", "<think>\nR2 ")]);
    turn.abandon(&mut vec![]);
    turn.absorb_reply("", "<think>");
    turn.close_thought();
    turn.answer.push_str("Ans");
    assert_eq!(turn.deliverable(), "Ans");
}
