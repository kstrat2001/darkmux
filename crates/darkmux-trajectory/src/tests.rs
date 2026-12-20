use super::*;

/// Lines copied from real run directories (text fields shortened). They are
/// the append-only archive this crate must keep reading.
const ARCHIVE: &[&str] = &[
    r#"{"model":"darkmux:qwen3.6-35b-a3b-turboquant-mlx","prompt_chars":3202,"system_chars":13159,"tools":["search","read","edit","write","bash","create_mod"],"ts":1790328432569,"type":"dispatch.start"}"#,
    r#"{"prompt_chars":3202,"seq":1,"system_chars":13159,"ts":1790328432570,"type":"model.streaming.start"}"#,
    r#"{"cumulative_chars":0,"delta_chars":0,"generated_chars":3,"partial_index":1,"seq":1,"tool_calls_present":false,"ts":1790328440561,"type":"model.partial"}"#,
    r#"{"chars_per_token":null,"observations":0,"partial_count":139,"seq":1,"tool_calls_count":5,"total_content_chars":6,"ts":1790328444429,"type":"model.streaming.end"}"#,
    r#"{"finish_reason":"tool_calls","seq":1,"tool_calls":[{"arguments_chars":63,"id":"821193764","name":"read"}],"ts":1790328444430,"type":"model.completed","usage":{"cached_tokens":null,"completion_tokens":384,"prompt_tokens":6362,"reasoning_tokens":122,"total_tokens":6746}}"#,
    r#"{"reasoning_chars":578,"reasoning_format":"separate-field","reasoning_text":"The user wants me to perform a QA review","seq":1,"ts":1790328444429,"type":"model.reasoning"}"#,
    r#"{"args":"{\"limit\":0,\"offset\":1,\"path\":\"/workspace","args_chars":63,"emit_seq":null,"emitted":null,"exit_code":null,"failure_reason":null,"ok":true,"outcome":"ok","result":"1: import crypto","result_chars":7036,"seq":1,"tool_name":"read","tool_seq":0,"ts":1790328444431,"type":"tool.completed"}"#,
    r#"{"ms":15000,"reason":"thermal-duty-cycle","seq":13,"state":"fair","ts":1790328616846,"type":"runtime.rest"}"#,
    r#"{"max":262144,"seq":1,"ts":1790328444429,"type":"dispatch.context","used":6362}"#,
    r#"{"canonical_args":"{\"path\":\"/workspace/t.js\"}","code_hash":"d6be","count":3,"seq":7,"tool_name":"edit","ts":1790328522922,"type":"dispatch.cycle.suspected","window_size":10}"#,
    r#"{"message_count":2,"seq":7,"signal_kinds":["cycle_suspected","test_cadence_drift"],"ts":1790328522925,"type":"dispatch.feedback.injected"}"#,
    r#"{"acted":false,"degenerate":false,"interval_tokens":1000,"observation":1,"policy":"enforce","seq":13,"slice_chars":4003,"tail_ratio":1.0,"ts":1790328601125,"type":"dispatch.gate.observation"}"#,
    r#"{"cumulative_chars":113,"generated_chars":117,"partial_index":28,"phase":"writing_tool_call","seq":5,"tool_name":"edit","ts":1790328476087,"type":"model.tool_call.writing"}"#,
    r#"{"result":"stop","ts":1790329043710,"type":"dispatch.complete","wall_ms":611137}"#,
    r#"{"checkpoint":1,"seq":4,"slice_tokens":999,"tail_ratio":0.9935483932495117,"ts":1787667771620,"type":"dispatch.checkpoint","verdict":"continue"}"#,
    r#"{"after_messages":7,"before_messages":12,"generation":1,"summary_chars":1128,"ts":1779707195785,"type":"compaction"}"#,
    r#"{"generated_chars":16005,"interval_tokens":1000,"observation":4,"seq":7,"slice_chars":16005,"ts":1789885827726,"type":"dispatch.gate.abort"}"#,
];

#[test]
fn every_archive_line_parses_to_its_own_variant() {
    use TrajectoryEvent as E;
    let events: Vec<TrajectoryEvent> = ARCHIVE.iter().map(|l| parse_line(l).unwrap_or_else(|| panic!("{l}"))).collect();
    assert!(matches!(&events[0], E::DispatchStart(s) if s.tools.len() == 6 && s.ts == 1790328432569));
    assert!(matches!(&events[4], E::ModelCompleted(m) if m.seq == 1
        && m.usage.as_ref().is_some_and(|u| u.total_tokens == Some(6746) && u.reasoning_tokens == Some(122) && u.cached_tokens.is_none())));
    assert!(matches!(&events[6], E::ToolCompleted(t) if t.ok && t.outcome == Some(ToolOutcomeKind::Ok) && t.emitted.is_none()));
    assert!(matches!(&events[7], E::Rest(r) if r.reason == RestReason::Paced("thermal-duty-cycle".into()) && r.state.as_deref() == Some("fair")));
    assert!(matches!(&events[12], E::ToolCallWriting(w) if w.phase == StreamPhase::WritingToolCall && w.tool_name == "edit"));
    assert!(matches!(&events[13], E::DispatchComplete(c) if c.wall_ms == 611137 && c.turn_delay_effective_ms.is_none()));
    assert!(matches!(&events[14], E::Checkpoint(c) if c.verdict == Verdict::Continue && !c.judged_degenerate()));
    assert!(matches!(&events[16], E::GateAbort(g) if g.seq == 7));
    assert!(events.iter().all(|e| !matches!(e, E::Unknown)), "every archive type is known: {events:?}");
}

/// (#3035) The header names the file's shape; the fold records the version
/// and counts nothing for it, so a trajectory with only a header is still
/// the empty one and the wall clock is the events'.
#[test]
fn the_header_is_recorded_by_the_fold_and_never_counted() {
    let header = format!(r#"{{"type":"trajectory.header","schema_version":"{TRAJECTORY_SCHEMA_VERSION}"}}"#);
    assert!(matches!(parse_line(&header), Some(TrajectoryEvent::Header(h)) if h.schema_version == TRAJECTORY_SCHEMA_VERSION));
    let only = TrajectoryFold::from_lines(&header);
    assert_eq!(only.events, 0, "a header-only file said nothing about an execution");
    assert_eq!(only.schema_version.as_deref(), Some(TRAJECTORY_SCHEMA_VERSION));
    let both = TrajectoryFold::from_lines(&format!("{header}\n{{\"type\":\"dispatch.start\",\"ts\":5}}\n"));
    assert_eq!((both.events, both.last_ts), (1, Some(5)));
    assert_eq!(TrajectoryFold::from_lines(r#"{"type":"dispatch.start","ts":5}"#).schema_version, None, "pre-marker");
}

#[test]
fn an_unknown_type_reads_as_unknown_and_a_broken_line_is_skipped() {
    assert_eq!(parse_line(r#"{"type":"from.the.future","x":1}"#), Some(TrajectoryEvent::Unknown));
    assert_eq!(parse_line(r#"{"type":"model.completed","seq":1,"usa"#), None, "a partial last line");
    assert_eq!(parse_line("   "), None);
    // A known type with a field of the wrong JSON type: skipped, not guessed.
    assert_eq!(parse_line(r#"{"type":"runtime.rest","ms":"a lot"}"#), None);
}

/// The wire spelling of every event type. Archives are append-only, so a
/// rename would make every recorded run unreadable: this list may only grow.
#[test]
fn the_wire_names_are_fixed() {
    let names = [
        "dispatch.start", "dispatch.complete", "model.streaming.start", "model.partial",
        "model.tool_call.writing", "model.streaming.end", "model.completed", "model.reasoning",
        "tool.completed", "tool_call.promoted", "tool_call.promotion_suppressed", "runtime.rest",
        "compaction.start", "compaction.call", "compaction", "compaction.skipped",
        "compaction.unproductive", "dispatch.context", "dispatch.context.stale_tokens",
        "dispatch.pre_send_bound", "dispatch.checkpoint", "dispatch.gate.observation",
        "dispatch.gate.abort", "dispatch.cycle.suspected", "dispatch.reasoning_loop.suspected",
        "dispatch.reasoning_bound.not_applied", "dispatch.tool.repeated_failure",
        "dispatch.intra_turn_stall.recovered", "dispatch.empty_tool_calls.recovered",
        "dispatch.per_turn_cap.salvaged", "dispatch.tool_call.discarded",
        "dispatch.tool.malformed_names", "dispatch.escalation.triggered",
        "dispatch.feedback.injected", "trajectory.header", "model.prompt.progress",
        "dispatch.endpoint.tool_call_refused",
    ];
    for name in names {
        let e = parse_line(&format!(r#"{{"type":"{name}"}}"#)).unwrap_or_else(|| panic!("{name} does not parse"));
        assert_ne!(e, TrajectoryEvent::Unknown, "{name} is not a known event");
        let written = serde_json::to_value(&e).unwrap();
        assert_eq!(written["type"], name, "{name} is written under another name");
    }
}

#[test]
fn a_written_event_reads_back_equal() {
    let e = TrajectoryEvent::ModelCompleted(ModelCompleted {
        seq: 3,
        ts: 9,
        finish_reason: "tool_calls".into(),
        usage: Some(Usage { prompt_tokens: Some(10), completion_tokens: Some(2), total_tokens: Some(12), reasoning_tokens: None, cached_tokens: Some(4), cache_write_tokens: None }),
        tool_calls: Some(vec![ToolCallEntry { id: "a".into(), name: "read".into(), arguments_chars: 5, path: Some("f".into()), runs: Some(false) }]),
        reported_model: None,
        calls_planned: true,
        completion_estimate: Some(7),
    });
    let line = serde_json::to_string(&e).unwrap();
    assert_eq!(parse_line(&line), Some(e));
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(v.get("reported_model").is_none(), "absent, never null: {line}");
    assert!(v["usage"]["reasoning_tokens"].is_null(), "an unreported count is null, never 0: {line}");
    let rest = TrajectoryEvent::Rest(Rest { seq: 1, ts: 2, ms: 3, reason: RestReason::TurnDelay, state: None });
    let v = serde_json::to_value(&rest).unwrap();
    assert_eq!(v["reason"], "turn_delay");
    assert_eq!(parse_line(&v.to_string()), Some(rest));
}

fn fold(lines: &[&str]) -> TrajectoryFold {
    TrajectoryFold::from_lines(&lines.join("\n"))
}

/// (B1) A call the runtime cut has no usage. Its estimate is kept apart from
/// the reported sum, and the call is counted as unreported so a total read
/// beside it is known to be a floor.
#[test]
fn a_cut_call_is_counted_unreported_with_its_estimate_kept_out_of_the_reported_sum() {
    let f = fold(&[
        r#"{"type":"model.completed","seq":1,"finish_reason":"tool_calls","usage":{"prompt_tokens":100,"completion_tokens":10,"total_tokens":110}}"#,
        r#"{"type":"model.completed","seq":2,"finish_reason":"length","usage":null,"completion_estimate":900}"#,
    ]);
    assert_eq!(f.unreported_calls, 1);
    assert_eq!(f.estimated_completion_tokens, 900);
    assert_eq!(f.tokens.completion, 10, "the estimate is never folded into the reported sum");
    let clean = fold(&[r#"{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#]);
    assert_eq!((clean.unreported_calls, clean.estimated_completion_tokens), (0, 0));
}

#[test]
fn a_continuation_is_the_same_turn_and_its_usage_still_counts() {
    let f = fold(&[
        r#"{"type":"model.completed","seq":1,"finish_reason":"length","usage":{"prompt_tokens":100,"completion_tokens":10,"total_tokens":110}}"#,
        r#"{"type":"model.completed","seq":1,"finish_reason":"stop","usage":{"prompt_tokens":120,"completion_tokens":5,"total_tokens":130}}"#,
        r#"{"type":"model.completed","seq":2,"finish_reason":"stop","usage":null}"#,
    ]);
    assert_eq!(f.turns(), 2, "two logical turns, three calls");
    assert_eq!(f.model_calls, 3);
    assert_eq!((f.tokens.prompt, f.tokens.completion, f.tokens.total), (220, 15, 240));
    assert_eq!(f.frames, vec![Some(10), Some(5), None], "an unbilled call is None, not 0");
    assert_eq!(f.turn_detail[&1].completion_tokens, 15, "a turn's frames accumulate");
    let null_count = fold(&[r#"{"type":"model.completed","seq":1,"usage":{"completion_tokens":null,"total_tokens":7}}"#]);
    assert_eq!(null_count.model_calls, 1, "a null count inside the block still parses");
    assert_eq!(null_count.frames, vec![None], "and reads as unreported, never 0");
    assert_eq!(null_count.tokens.total, 7);
}

/// A hand-back resume records its first call under the checkpoint's last
/// turn (`seq` = that turn), so its own trajectory folds to the turns IT made:
/// one here, though the whole task has made three. Two runs' `turns` must
/// therefore not be summed across a resume (the shared turn counts twice).
#[test]
fn a_resumed_run_counts_only_its_own_turns() {
    let resumed = fold(&[r#"{"type":"model.completed","seq":3,"finish_reason":"stop","usage":null}"#]);
    assert_eq!(resumed.turns(), 1);
}

#[test]
fn rests_split_routine_from_paced_and_sum_both() {
    let f = fold(&[
        r#"{"type":"runtime.rest","seq":1,"ms":500,"reason":"turn_delay"}"#,
        r#"{"type":"runtime.rest","seq":2,"ms":1000}"#,
        r#"{"type":"runtime.rest","seq":3,"ms":2000,"reason":"paused","state":null}"#,
    ]);
    assert_eq!((f.rest_count(), f.rest_ms(), f.paced_rest_ms()), (3, 3500, 2000));
}

#[test]
fn wall_is_the_runtimes_own_clock_else_the_span_its_events_cover() {
    let done = fold(&[
        r#"{"type":"dispatch.start","ts":1000}"#,
        r#"{"type":"model.completed","seq":1,"ts":5000}"#,
        r#"{"type":"dispatch.complete","ts":6000,"result":"stop","wall_ms":5100}"#,
    ]);
    assert_eq!(done.wall_ms(), Some(5100));
    assert_eq!(done.started_at_ms(), Some(1000));
    let killed = fold(&[
        r#"{"type":"dispatch.start","ts":1000}"#,
        r#"{"type":"model.streaming.start","seq":2,"ts":7000}"#,
    ]);
    assert_eq!(killed.wall_ms(), Some(6000), "a killed run's known span");
    assert_eq!(fold(&[]).wall_ms(), None);
}

#[test]
fn tool_calls_that_never_ran_are_bucketed_by_why() {
    let f = fold(&[
        r#"{"type":"tool.completed","seq":1,"tool_name":"read","ok":true}"#,
        r#"{"type":"tool.completed","seq":1,"tool_name":"bash","ok":false}"#,
        r#"{"type":"tool.completed","seq":2,"tool_name":"read"}"#,
        r#"{"type":"dispatch.tool.malformed_names","seq":2,"count":4,"reason":"not_a_tool"}"#,
        r#"{"type":"dispatch.tool.malformed_names","seq":2,"count":2,"reason":"real_tool_not_granted"}"#,
        r#"{"type":"dispatch.tool.malformed_names","seq":3,"count":1}"#,
    ]);
    assert_eq!((f.tool_calls(), f.tool_calls_failed()), (3, 1), "a call without `ok` predates #469 and succeeded");
    assert_eq!((f.tool_calls_invalid_name, f.tool_calls_ungranted), (5, 2));
}

/// (#3839) A turn the endpoint refused is a turn the runtime counted (it
/// counts against `max_turns`), and its call is a tool call that never ran:
/// a name the request did not offer lands in the bucket the same output
/// would on LM Studio (its `reason`), and a call the endpoint could not parse
/// in its own. A refusal on a turn that also completed a call (a checkpoint
/// continuation) is still one turn.
#[test]
fn a_refused_turn_is_a_turn_and_its_call_one_that_never_ran() {
    let f = fold(&[
        r#"{"type":"dispatch.endpoint.tool_call_refused","seq":1,"reason":"not_a_tool"}"#,
        r#"{"type":"dispatch.endpoint.tool_call_refused","seq":2,"reason":"real_tool_not_granted"}"#,
        r#"{"type":"dispatch.endpoint.tool_call_refused","seq":3}"#,
        r#"{"type":"model.completed","seq":4,"finish_reason":"length"}"#,
        r#"{"type":"dispatch.endpoint.tool_call_refused","seq":4}"#,
    ]);
    assert_eq!(f.turns(), 4);
    assert_eq!(f.model_calls, 1, "a refused call returned nothing to count as a call");
    assert_eq!((f.tool_calls_invalid_name, f.tool_calls_ungranted, f.tool_calls_unparsed), (1, 1, 2));
    assert_eq!(fold(&[r#"{"type":"dispatch.endpoint.tool_call_refused","seq":1}"#,
        r#"{"type":"dispatch.endpoint.tool_call_refused","seq":2}"#]).turns(), 2);
}

#[test]
fn streams_pair_with_the_latest_open_one_on_their_turn() {
    let f = fold(&[
        r#"{"type":"model.streaming.start","seq":2,"ts":0}"#,
        r#"{"type":"model.partial","seq":2,"ts":1,"cumulative_chars":40}"#,
        r#"{"type":"model.streaming.end","seq":2,"ts":87100}"#,
        r#"{"type":"model.streaming.start","seq":2,"ts":90000}"#,
        r#"{"type":"model.partial","seq":2,"ts":90001,"cumulative_chars":7}"#,
        r#"{"type":"model.streaming.end","seq":2,"ts":98800}"#,
        r#"{"type":"model.streaming.start","seq":3,"ts":99000}"#,
    ]);
    let ms: Vec<u64> = f.streams.iter().map(Stream::ms).collect();
    assert_eq!(ms, vec![87100, 8800, 0], "an abort and its retry keep their own times");
    assert_eq!(f.generation_ms(2), Some(95900));
    assert_eq!(f.generation_ms(3), None, "an open stream's time is unknown");
    assert_eq!(f.streams.iter().map(|s| s.content_chars).sum::<u64>(), 47, "chars sum across streams");
    let repeated_end = fold(&[
        r#"{"type":"model.streaming.start","seq":1,"ts":0}"#,
        r#"{"type":"model.streaming.end","seq":1,"ts":10}"#,
        r#"{"type":"model.streaming.end","seq":1,"ts":50}"#,
    ]);
    assert_eq!(repeated_end.generation_ms(1), Some(10), "an end only closes a stream that is still open");
}

#[test]
fn checkpoints_and_the_stream_gate_keep_finding_apart_from_action() {
    let f = fold(&[
        r#"{"type":"dispatch.checkpoint","seq":4,"tail_ratio":0.2,"verdict":"continue","would_conclude":true,"policy":"warn"}"#,
        r#"{"type":"dispatch.checkpoint","seq":5,"verdict":"conclude"}"#,
        r#"{"type":"dispatch.gate.observation","seq":6,"tail_ratio":0.4,"degenerate":true}"#,
        r#"{"type":"dispatch.gate.observation","seq":6,"tail_ratio":0.9}"#,
        r#"{"type":"dispatch.gate.abort","seq":6}"#,
        r#"{"type":"dispatch.gate.abort","seq":6}"#,
    ]);
    let judged: Vec<bool> = f.checkpoints.iter().map(|c| c.judged_degenerate).collect();
    assert_eq!(judged, vec![true, true], "a pre-`would_conclude` conclusion still counts as a finding");
    assert_eq!(f.checkpoint_policy.as_deref(), Some("warn"));
    assert_eq!(f.checkpoints_concluded(), 1);
    assert_eq!(f.checkpoint_tail_ratios(), (Some(0.2), Some(0.2)), "a checkpoint with no ratio is no evidence, not a 1.0");
    assert_eq!((f.gate.observations, f.gate.abort_events, f.gate.aborted_turns.len()), (2, 2, 1));
    assert_eq!(f.gate.min_tail_ratio, Some(0.4));
}

#[test]
fn detector_firings_are_counted_and_promotions_summed() {
    let f = fold(&[
        r#"{"type":"dispatch.cycle.suspected","seq":1}"#,
        r#"{"type":"dispatch.reasoning_loop.suspected","seq":1}"#,
        r#"{"type":"dispatch.intra_turn_stall.recovered","seq":1}"#,
        r#"{"type":"dispatch.empty_tool_calls.recovered","seq":1}"#,
        r#"{"type":"dispatch.feedback.injected","seq":1}"#,
        r#"{"type":"tool_call.promoted","seq":2,"promoted_call_count":2}"#,
        r#"{"type":"tool_call.promoted","seq":3}"#,
        r#"{"type":"compaction","generation":1}"#,
    ]);
    let d = f.detectors;
    assert_eq!((d.cycle, d.reasoning_loop, d.intra_turn_stall, d.empty_tool_calls, d.feedback_injected), (1, 1, 1, 1, 1));
    assert_eq!(d.promoted_calls, 3, "an event older than the count promoted one call");
    assert_eq!(f.compactions(), 1);
}

/// (#1959) A run that decayed and recovered must not read healthier than a
/// clean one: the minimum is the running minimum, never the last value.
#[test]
fn checkpoint_ratios_report_the_worst_and_the_mean() {
    let f = fold(&[
        r#"{"type":"dispatch.checkpoint","seq":1,"tail_ratio":0.9}"#,
        r#"{"type":"dispatch.checkpoint","seq":2,"tail_ratio":0.2}"#,
        r#"{"type":"dispatch.checkpoint","seq":3,"tail_ratio":0.99}"#,
    ]);
    let (min, mean) = f.checkpoint_tail_ratios();
    assert_eq!(min, Some(0.2));
    assert!((mean.unwrap() - (0.9 + 0.2 + 0.99) / 3.0).abs() < 1e-12);
    assert_eq!(fold(&[]).checkpoint_tail_ratios(), (None, None));
}

/// One TEXT field of the wrong JSON type must not drop a whole known event:
/// an older runtime's non-string `args` would otherwise lose the tool from
/// every count. Such a field reads as absent (its default). A number or
/// flag is what a count is built from, and `seq` identifies the turn, so a
/// bad one of those still rejects the event (the partner case above:
/// `runtime.rest` with `"ms":"a lot"`).
#[test]
fn a_mistyped_text_field_reads_as_absent_and_keeps_the_event() {
    let f = fold(&[
        r#"{"type":"tool.completed","seq":1,"tool_name":"bash","ok":false,"args":{"cmd":"ls"},"failure_reason":404}"#,
        r#"{"type":"model.completed","seq":1,"finish_reason":5,"usage":{"prompt_tokens":"12","completion_tokens":3}}"#,
        r#"{"type":"runtime.rest","seq":1,"ms":400,"state":7}"#,
    ]);
    assert_eq!((f.tool_calls(), f.tool_calls_failed()), (1, 1), "the tool still counts, and so does its failure");
    assert_eq!(f.tools[0].args, "", "the unreadable args read as absent");
    assert_eq!(f.turns(), 1);
    assert_eq!((f.tokens.prompt, f.tokens.completion), (0, 3), "a count that is not a number reads as unreported, per field");
    assert_eq!(f.rest_ms(), 400);
    assert!(parse_line(r#"{"type":"model.completed","seq":"1"}"#).is_none(), "seq identifies the turn: a bad one rejects");
    assert!(
        parse_line(r#"{"type":"tool.completed","seq":1,"ok":"no","args":{}}"#).is_none(),
        "`ok` feeds the failure count: a bad one rejects, text rescue or not"
    );
}

// ---- the runtime's `--json` envelope ----------------------------------------

fn success_envelope() -> RuntimeEnvelope {
    RuntimeEnvelope {
        result: Some("stop".into()),
        final_assistant: Some("done".into()),
        trajectory_path: Some("/darkmux-out/.darkmux-runtime/trajectory.jsonl".into()),
        failed_tool_invocations: Some(vec![FailedExec { command: "cargo test".into(), reason: "not found".into() }]),
        resumed_from: Some(ResumedFrom { path: "/darkmux-out/checkpoint.json".into(), turn_index: 4 }),
    }
}

/// The keys are printed in the order a reader has always seen them: the host
/// appends its own blocks after these, so the order is part of the contract.
#[test]
fn the_success_envelope_names_its_keys_in_order() {
    let line = serde_json::to_string(&success_envelope()).unwrap();
    let at = |key: &str| line.find(&format!("\"{key}\":")).unwrap_or_else(|| panic!("no {key} in {line}"));
    let order = ["result", "final_assistant", "trajectory_path", "failed_tool_invocations", "resumed_from"];
    assert!(order.windows(2).all(|w| at(w[0]) < at(w[1])), "keys out of order: {line}");
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["failed_tool_invocations"][0]["command"], "cargo test");
    assert_eq!(v["resumed_from"]["turn_index"], 4);
}

/// The inverse: an execution that resumed nothing and failed nothing to run
/// prints no `resumed_from`, and the error envelope prints no
/// `failed_tool_invocations` at all (absent, never an empty list that would
/// read as "an honest run").
#[test]
fn the_error_envelope_is_the_same_shape_without_the_optional_keys() {
    let v = serde_json::to_value(RuntimeEnvelope::error("/t".into())).unwrap();
    assert_eq!(v["result"], "error");
    assert!(v["final_assistant"].is_null());
    assert!(v.get("failed_tool_invocations").is_none(), "{v}");
    assert!(v.get("resumed_from").is_none(), "{v}");
    let mut honest = success_envelope();
    honest.resumed_from = None;
    honest.failed_tool_invocations = Some(vec![]);
    let v = serde_json::to_value(honest).unwrap();
    assert_eq!(v["failed_tool_invocations"], serde_json::json!([]));
    assert!(v.get("resumed_from").is_none(), "{v}");
}

/// A reader tolerates a partial envelope (an older or foreign runtime): the
/// missing keys read as empty, and a written envelope reads back equal.
#[test]
fn an_envelope_reads_back_and_a_partial_one_reads_as_empty() {
    let e = success_envelope();
    let back: RuntimeEnvelope = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
    assert_eq!(back, e);
    let partial: RuntimeEnvelope = serde_json::from_str(r#"{"result":"stop"}"#).unwrap();
    assert_eq!(partial.result.as_deref(), Some("stop"));
    assert_eq!(partial.trajectory_path, None, "a missing path is unknown, not an empty string");
    assert_eq!(partial.final_assistant, None);
    assert_eq!(partial.failed_tool_invocations, None);
}

/// A key the envelope did not carry stays absent when it is printed again: no
/// `"result": ""` or `"trajectory_path": ""` invented for a partial envelope.
#[test]
fn a_partial_envelope_prints_no_empty_string_for_what_it_lacked() {
    let partial: RuntimeEnvelope = serde_json::from_str(r#"{"final_assistant":"hi"}"#).unwrap();
    let v = serde_json::to_value(&partial).unwrap();
    assert!(v.get("result").is_none() && v.get("trajectory_path").is_none(), "{v}");
    assert_eq!(v["final_assistant"], "hi");
}

/// (#3014) A killed execution's copy gets a terminal `interrupted` record;
/// one that already ended, or has nothing in it, is left alone.
#[test]
fn an_unterminated_trajectory_is_closed_as_interrupted_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trajectory.jsonl");
    // A kill mid-write leaves a partial last line.
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"dispatch.start","ts":1000,"model":"m"}"#, "\n",
            r#"{"type":"model.completed","seq":1,"ts":4000,"finish_reason":"stop","usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#, "\n",
            r#"{"type":"tool.comple"#,
        ),
    )
    .unwrap();
    assert!(close_if_unterminated(&path).unwrap());
    let f = TrajectoryFold::from_path(&path);
    let done = f.complete.expect("a terminal record now exists");
    assert_eq!(done.result, RESULT_INTERRUPTED);
    assert_eq!(done.wall_ms, 3000, "the wall time the events cover");
    assert_eq!(f.tokens.completion, 2, "what completed is kept");
    assert!(!close_if_unterminated(&path).unwrap(), "a closed trajectory is left alone");

    let empty = dir.path().join("empty.jsonl");
    std::fs::write(&empty, "").unwrap();
    assert!(!close_if_unterminated(&empty).unwrap(), "no events: nothing to close");
    let ended = dir.path().join("ended.jsonl");
    std::fs::write(&ended, "{\"type\":\"dispatch.start\",\"ts\":1}\n{\"type\":\"dispatch.complete\",\"ts\":2,\"result\":\"stop\",\"wall_ms\":1}\n").unwrap();
    assert!(!close_if_unterminated(&ended).unwrap(), "the runtime's own terminal record stands");
    assert_eq!(TrajectoryFold::from_path(&ended).complete.unwrap().result, "stop");
}

/// A kill that tears a multibyte character makes the tail invalid UTF-8.
/// That drops the torn line. The lines already written still fold, and the
/// file can still be closed.
#[test]
fn a_torn_multibyte_tail_keeps_the_lines_already_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trajectory.jsonl");
    let mut bytes = Vec::from(
        concat!(
            r#"{"type":"dispatch.start","ts":1000,"model":"m"}"#,
            "\n",
            r#"{"type":"model.completed","seq":1,"ts":4000,"finish_reason":"stop","usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#,
            "\n",
            r#"{"type":"model.reasoning","reasoning_text":""#,
        )
        .as_bytes(),
    );
    // U+20AC is the three bytes e2 82 ac. One byte is a torn character.
    bytes.push(0xE2);
    std::fs::write(&path, &bytes).unwrap();

    let f = TrajectoryFold::from_path(&path);
    assert_eq!(f.events, 2, "the torn tail drops one line, not the file: events={}", f.events);
    assert_eq!(f.tokens.completion, 2, "what completed is kept");
    assert!(f.complete.is_none(), "the torn file had no terminal record yet");
    assert!(close_if_unterminated(&path).unwrap(), "a torn tail still closes");
    let closed = TrajectoryFold::from_path(&path);
    assert_eq!(closed.complete.unwrap().result, RESULT_INTERRUPTED);
    assert_eq!(closed.tokens.completion, 2);
    assert_eq!(TrajectoryFold::from_path(&dir.path().join("missing.jsonl")).events, 0);
}

/// (F2) One typed parse of a terminal `result`: every runtime escalation
/// reason reads as `Escalated`, never as an error.
#[test]
fn terminal_result_types_every_runtime_result_and_every_escalation_reason() {
    assert_eq!(TerminalResult::parse("stop"), TerminalResult::Stop);
    assert_eq!(TerminalResult::parse("max_turns"), TerminalResult::MaxTurns);
    assert_eq!(TerminalResult::parse(RESULT_INTERRUPTED), TerminalResult::Interrupted);
    assert_eq!(TerminalResult::parse("error"), TerminalResult::Error);
    for reason in [
        "escalation_compaction_limit_reached",
        "escalation_compaction_unproductive",
        "escalation_compaction_reread_loop",
    ] {
        assert_eq!(TerminalResult::parse(reason), TerminalResult::Escalated, "{reason}");
    }
    assert_eq!(TerminalResult::parse("something_new"), TerminalResult::Other);
}

/// (#3035) An enum value a newer runtime wrote reads as `Unknown`, so the one
/// event still parses and every count it feeds survives.
#[test]
fn an_enum_value_from_a_newer_runtime_reads_as_unknown_not_a_dropped_event() {
    use TrajectoryEvent as E;
    let t = parse_line(r#"{"type":"tool.completed","seq":1,"ok":true,"outcome":"from_the_future"}"#);
    assert!(matches!(t, Some(E::ToolCompleted(ref t)) if t.outcome == Some(ToolOutcomeKind::Unknown)), "{t:?}");
    let m = parse_line(r#"{"type":"dispatch.tool.malformed_names","count":2,"reason":"from_the_future"}"#);
    assert!(matches!(m, Some(E::MalformedToolNames(ref m)) if m.reason == MalformedReason::Unknown), "{m:?}");
    let c = parse_line(r#"{"type":"dispatch.checkpoint","seq":1,"verdict":"from_the_future"}"#);
    assert!(matches!(c, Some(E::Checkpoint(ref c)) if c.verdict == Verdict::Unknown), "{c:?}");
    let w = parse_line(r#"{"type":"model.tool_call.writing","seq":1,"phase":"from_the_future"}"#);
    assert!(matches!(w, Some(E::ToolCallWriting(ref w)) if w.phase == StreamPhase::Unknown), "{w:?}");
    // The malformed calls still count, in a bucket of their own: neither
    // "invalid name" nor "not granted" is claimed for a cause nobody read.
    let fold = TrajectoryFold::from_lines(r#"{"type":"dispatch.tool.malformed_names","count":2,"reason":"from_the_future"}"#);
    assert_eq!((fold.tool_calls_invalid_name, fold.tool_calls_ungranted, fold.tool_calls_unclassified), (0, 0, 2));
}

/// (#3210) Prefill progress reads back with its counts, under its turn.
#[test]
fn a_prompt_progress_event_reads_back_with_its_turn_and_counts() {
    let e = parse_line(r#"{"type":"model.prompt.progress","seq":4,"ts":9,"processed":1024,"total":2516}"#);
    assert!(
        matches!(&e, Some(TrajectoryEvent::PromptProgress(p)) if p.processed == 1024 && p.total == 2516),
        "{e:?}"
    );
    let e = e.unwrap();
    assert_eq!((e.seq(), e.ts()), (Some(4), Some(9)));
}

/// (#3839, trajectory 1.2) The endpoint ended a stream over the model's tool
/// call: the turn it ended, the server's message, and where the turn stands
/// against the malformed-turn bound.
#[test]
fn an_endpoint_refusal_reads_back_with_its_message_and_count() {
    let line = r#"{"type":"dispatch.endpoint.tool_call_refused","seq":3,"ts":9,"message":"The model called 'read_file' which is not among the offered tools","consecutive_malformed_turns":2,"limit":3}"#;
    let e = parse_line(line);
    assert!(
        matches!(&e, Some(TrajectoryEvent::EndpointToolCallRefused(r)) if r.seq == 3
            && r.message.starts_with("The model called 'read_file'")
            && r.consecutive_malformed_turns == 2 && r.limit == 3),
        "{e:?}"
    );
    let e = e.unwrap();
    assert_eq!(parse_line(&serde_json::to_string(&e).unwrap()), Some(e));
}

/// Every event's turn and clock, by type: the clock for every type but the
/// header (and an unknown type), the turn for every type but the execution
/// bookends, the compaction events and the pre-send bound.
#[test]
fn every_event_type_reports_its_turn_and_clock() {
    let no_turn = [
        "dispatch.start", "dispatch.complete", "compaction.start", "compaction.call", "compaction",
        "compaction.skipped", "compaction.unproductive", "dispatch.pre_send_bound", "trajectory.header",
    ];
    let names = [
        "dispatch.start", "dispatch.complete", "model.streaming.start", "model.partial",
        "model.tool_call.writing", "model.prompt.progress", "model.streaming.end", "model.completed",
        "model.reasoning", "tool.completed", "tool_call.promoted", "tool_call.promotion_suppressed",
        "runtime.rest", "compaction.start", "compaction.call", "compaction", "compaction.skipped",
        "compaction.unproductive", "dispatch.context", "dispatch.context.stale_tokens",
        "dispatch.pre_send_bound", "dispatch.checkpoint", "dispatch.gate.observation", "dispatch.gate.abort",
        "dispatch.cycle.suspected", "dispatch.reasoning_loop.suspected", "dispatch.reasoning_bound.not_applied",
        "dispatch.tool.repeated_failure", "dispatch.intra_turn_stall.recovered",
        "dispatch.empty_tool_calls.recovered", "dispatch.per_turn_cap.salvaged", "dispatch.tool_call.discarded",
        "dispatch.tool.malformed_names", "dispatch.escalation.triggered", "dispatch.feedback.injected",
        "dispatch.endpoint.tool_call_refused", "trajectory.header",
    ];
    for name in names {
        let e = parse_line(&format!(r#"{{"type":"{name}","seq":7,"ts":9}}"#)).unwrap_or_else(|| panic!("{name}"));
        let header = name == "trajectory.header";
        assert_eq!(e.ts(), (!header).then_some(9), "{name} clock");
        assert_eq!(e.seq(), (!no_turn.contains(&name)).then_some(7), "{name} turn");
    }
    assert_eq!((TrajectoryEvent::Unknown.seq(), TrajectoryEvent::Unknown.ts()), (None, None));
}

/// (Kain, 2026-10-23) Time to first token: the stream opens before the
/// request is sent, so the gap to its first output is the prompt's
/// processing (prefill) plus transport. Output is `generated_chars` growing
/// (#2877: answer, reasoning and tool-call arguments), so a role-only empty
/// first chunk is not output and reasoning is.
#[test]
fn a_stream_marks_its_first_output_not_its_first_chunk() {
    let f = fold(&[
        r#"{"type":"model.streaming.start","seq":1,"ts":1000}"#,
        r#"{"type":"model.partial","seq":1,"ts":1200,"cumulative_chars":0,"delta_chars":0,"generated_chars":0}"#,
        r#"{"type":"model.partial","seq":1,"ts":9000,"cumulative_chars":0,"delta_chars":0,"generated_chars":3}"#,
        r#"{"type":"model.partial","seq":1,"ts":9500,"cumulative_chars":40,"delta_chars":40,"generated_chars":60}"#,
        r#"{"type":"model.partial","seq":1,"ts":9600,"cumulative_chars":40,"delta_chars":0,"generated_chars":60}"#,
        r#"{"type":"model.streaming.end","seq":1,"ts":12000}"#,
        r#"{"type":"model.streaming.start","seq":2,"ts":20000}"#,
        r#"{"type":"model.partial","seq":2,"ts":20400,"cumulative_chars":0,"tool_calls_present":true,"generated_chars":12}"#,
        r#"{"type":"model.streaming.end","seq":2,"ts":21000}"#,
        r#"{"type":"model.streaming.start","seq":3,"ts":30000}"#,
        r#"{"type":"model.streaming.end","seq":3,"ts":31000}"#,
    ]);
    let first: Vec<Option<u64>> = f.streams.iter().map(Stream::first_output_after_ms).collect();
    assert_eq!(first, vec![Some(8000), Some(400), None], "reasoning counts; a tool call counts; no output is unknown");
    let chunks: Vec<u32> = f.streams.iter().map(|s| s.output_chunks).collect();
    assert_eq!(chunks, vec![2, 1, 0], "a chunk that grew nothing is not output");
}

/// (Argon review) A runtime from before #2877 sends no `generated_chars`, so
/// a thinking model's reasoning chunks look empty and its first answer chunk
/// would read the whole think as prefill. No mark, rather than a wrong one;
/// likewise a partial with no clock, one before its stream's start, and one
/// after the stream closed.
#[test]
fn first_output_is_unknown_rather_than_guessed() {
    let f = fold(&[
        r#"{"type":"model.streaming.start","seq":1,"ts":1000}"#,
        r#"{"type":"model.partial","seq":1,"ts":9000,"cumulative_chars":40,"delta_chars":40,"tool_calls_present":true}"#,
        r#"{"type":"model.streaming.end","seq":1,"ts":12000}"#,
        r#"{"type":"model.streaming.start","seq":2,"ts":20000}"#,
        r#"{"type":"model.partial","seq":2,"cumulative_chars":5,"generated_chars":5}"#,
        r#"{"type":"model.partial","seq":2,"ts":19000,"cumulative_chars":6,"generated_chars":6}"#,
        r#"{"type":"model.streaming.end","seq":2,"ts":21000}"#,
        r#"{"type":"model.partial","seq":2,"ts":21500,"cumulative_chars":9,"generated_chars":9}"#,
    ]);
    assert!(f.streams.iter().all(|s| s.first_output_ms.is_none() && s.output_chunks == 0), "{:?}", f.streams);
}

/// The largest prompt any one call sent: how much of the window the run
/// used at its fullest. A call that reported no prompt count adds nothing.
#[test]
fn the_context_peak_is_the_largest_prompt_of_any_call() {
    let f = fold(&[
        r#"{"type":"model.completed","seq":1,"usage":{"prompt_tokens":6362,"completion_tokens":10}}"#,
        r#"{"type":"model.completed","seq":2,"usage":{"prompt_tokens":48211,"completion_tokens":10}}"#,
        r#"{"type":"model.completed","seq":3,"usage":{"prompt_tokens":9000,"completion_tokens":10}}"#,
        r#"{"type":"model.completed","seq":4}"#,
    ]);
    assert_eq!(f.prompt_tokens_peak, Some(48211), "after a compaction the prompt shrinks; the peak stays");
    assert_eq!(fold(&[r#"{"type":"model.completed","seq":1}"#]).prompt_tokens_peak, None);
}
