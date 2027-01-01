use super::*;

fn ended(result: &str) -> Ending {
    Ending::of(&EndRecord { ok: false, result: Some(result.into()), error: Some("dispatch failed: HTTP 503".into()), ..Default::default() })
}

fn broke(result: &str) -> (&'static str, CausedBy) {
    match ended(result) {
        Ending::Broke { reason, by, .. } => (reason, by),
        other => panic!("{result}: {other:?}"),
    }
}

#[test]
fn a_stop_of_the_models_own_is_finished() {
    assert_eq!(Ending::of(&EndRecord { ok: true, result: Some("stop".into()), ..Default::default() }), Ending::Finished);
    assert_eq!(Ending::of(&EndRecord { ok: true, ..Default::default() }), Ending::Finished, "a run that recorded no word, and completed");
    assert!(matches!(ended("stop"), Ending::Unknown(_)), "a stop in a run that did not complete is not explained");
}

#[test]
fn malformed_or_refused_tool_calls_are_the_models() {
    assert_eq!(broke("escalation_malformed_tool_calls"), ("malformed_tool_calls", CausedBy::Model));
}

#[test]
fn an_empty_tool_call_loop_is_the_models() {
    assert_eq!(broke("escalation_empty_tool_calls"), ("empty_tool_calls", CausedBy::Model));
}

#[test]
fn an_unbroken_loop_is_the_models() {
    assert_eq!(broke("escalation_cycle_unbroken"), ("cycle_unbroken", CausedBy::Model));
}

#[test]
fn a_reread_loop_is_the_models() {
    assert_eq!(broke("escalation_compaction_reread_loop"), ("compaction_reread_loop", CausedBy::Model));
}

#[test]
fn a_stall_is_the_models() {
    assert_eq!(broke("escalation_intra_turn_stall_exhausted"), ("intra_turn_stall_exhausted", CausedBy::Model));
}

#[test]
fn an_endless_reply_is_the_models() {
    assert_eq!(broke("escalation_generation_checkpoint_budget_exhausted"), ("generation_checkpoint_budget_exhausted", CausedBy::Model));
}

#[test]
fn a_reply_that_fills_the_window_is_the_models() {
    assert_eq!(broke("escalation_turn_continuations_exhausted"), ("turn_continuations_exhausted", CausedBy::Model));
}

#[test]
fn a_limit_the_run_was_given_is_named_as_a_limit() {
    for (word, reason) in [
        ("max_turns", "max_turns"),
        ("escalation_cumulative_tokens_exceeded", "cumulative_tokens_exceeded"),
        ("escalation_compaction_limit_reached", "compaction_limit_reached"),
    ] {
        assert_eq!(broke(word), (reason, CausedBy::Limit));
    }
    let clean = Ending::of(&EndRecord { ok: true, result: Some("max_turns".into()), ..Default::default() });
    assert!(matches!(clean, Ending::Broke { by: CausedBy::Limit, .. }), "the runtime exits cleanly at its turn limit: {clean:?}");
}

/// Why: #2805.
#[test]
fn a_compaction_that_makes_no_room_is_darkmuxs_own() {
    assert!(matches!(ended("escalation_compaction_unproductive"), Ending::Infrastructure(c) if c.contains("compaction")));
}

/// Why: #3999.
#[test]
fn the_memory_limit_is_the_models_and_a_silent_server_is_not() {
    let killed = |by| {
        Ending::of(&EndRecord { killed_by: Some(by), error: Some("exit 137".into()), ran_a_command: true, ..Default::default() })
    };
    assert!(matches!(killed(KilledBy::MemoryLimit), Ending::Broke { reason: "memory_limit", by: CausedBy::Model, .. }));
    assert!(matches!(killed(KilledBy::RuntimeMemoryLimit), Ending::Infrastructure(c) if c.contains("darkmux's own runtime")), "a command had run");
    assert!(matches!(killed(KilledBy::InactivityTimeout), Ending::Infrastructure(c) if c.contains("inactivity timeout")));
    assert!(matches!(killed(KilledBy::Unknown), Ending::Unknown(_)));
}

#[test]
fn an_error_is_infrastructure_with_its_cause() {
    assert_eq!(ended("error"), Ending::Infrastructure("dispatch failed: HTTP 503".into()));
}

#[test]
fn an_operators_stop_is_never_the_models_whatever_the_run_said_first() {
    assert!(matches!(ended("interrupted"), Ending::Infrastructure(_)));
    let stopped = EndRecord { result: Some("escalation_cycle_unbroken".into()), status: Some(LifecycleStatus::Interrupted), ..Default::default() };
    assert!(matches!(Ending::of(&stopped), Ending::Infrastructure(_)));
}

#[test]
fn what_is_not_known_is_refused_not_guessed() {
    for word in ["escalation_unlisted", "escalation_new_in_6", "paused"] {
        let e = ended(word);
        assert!(matches!(&e, Ending::Unknown(w) if w.contains(word)), "{e:?}");
        assert!(e.refusal().unwrap().contains("does not guess"));
    }
    let silent = Ending::of(&EndRecord { error: Some("exit 137".into()), ..Default::default() });
    assert!(matches!(&silent, Ending::Unknown(w) if w.contains("did not record why: exit 137")), "{silent:?}");
}

/// A reason the runtime can write and this table lacks would leave a model's fail out of the results.
#[test]
fn every_escalation_the_runtime_writes_is_classified() {
    let runtime = include_str!("../../../../runtime/src/loop_runner.rs");
    let table = runtime.split("const ESCALATION_REASON_STRS").nth(1).unwrap().split("];").next().unwrap();
    let words: Vec<&str> = table.split('"').filter(|w| w.starts_with("escalation_")).collect();
    assert_eq!(words.len(), 11, "{words:?}");
    for word in words {
        assert!(!matches!(ended(word), Ending::Unknown(_)), "{word}");
    }
}

#[test]
fn a_run_folders_facts_are_read_from_what_it_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("qa-reply.err"), "a line\ndispatch failed: endpoint returned HTTP 503\nmetrics\n").unwrap();
    let manifest = serde_json::json!({ "ok": false, "killed_by": "memory_limit" });
    let f = EndRecord::read(tmp.path(), &manifest, Some("error"));
    assert_eq!((f.ok, f.result.as_deref(), f.killed_by), (false, Some("error"), Some(KilledBy::MemoryLimit)));
    assert_eq!(f.error.as_deref(), Some("dispatch failed: endpoint returned HTTP 503"));
    let escalated = EndRecord::read(tmp.path(), &serde_json::json!({ "escalation": "escalation_cycle_unbroken" }), None);
    assert_eq!(escalated.result.as_deref(), Some("escalation_cycle_unbroken"));
}

/// Why: #3999. The sandbox holds darkmux's own runtime too, which no command of the model's made grow.
#[test]
fn a_memory_kill_before_any_command_ran_is_not_the_models() {
    let killed = Ending::of(&EndRecord { killed_by: Some(KilledBy::MemoryLimit), ..Default::default() });
    assert!(matches!(&killed, Ending::Infrastructure(c) if c.contains("before the model ran a command")), "{killed:?}");
}

/// Why: #3999, #3746.
#[test]
fn a_server_that_broke_off_the_last_reply_is_never_the_models_whatever_the_run_ended_with() {
    for (ok, word) in [(true, "stop"), (true, "max_turns"), (false, "escalation_cycle_unbroken")] {
        let f = EndRecord { ok, result: Some(word.into()), last_reply_broke_off: true, ..Default::default() };
        assert!(matches!(Ending::of(&f), Ending::Infrastructure(c) if c.contains("broke off the last reply")), "{word}");
    }
}

#[test]
fn a_server_gone_silent_is_not_the_models_stall() {
    assert!(matches!(ended("escalation_endpoint_broke_off"), Ending::Infrastructure(c) if c.contains("silent")));
}

/// Why: #3999. A single call is never continued, so the cap ended it and not the model.
#[test]
fn a_single_reply_cut_at_its_cap_ended_by_that_limit() {
    let cut = Ending::of(&EndRecord { ok: true, result: Some("stop".into()), cut_at_cap: true, ..Default::default() });
    assert!(matches!(cut, Ending::Broke { reason: "output_cap", by: CausedBy::Limit, .. }), "{cut:?}");
}

fn read_with(manifest: serde_json::Value, trajectory: &[&str]) -> EndRecord {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(darkmux_trajectory::TRAJECTORY_FILE), trajectory.join("\n")).unwrap();
    EndRecord::read(tmp.path(), &manifest, Some("stop"))
}

const CUT: &str = r#"{"type":"model.completed","seq":9,"finish_reason":"length"}"#;
const CLOSED: &str = r#"{"type":"model.completed","seq":2,"finish_reason":"stop","stream_fault":"closed_early"}"#;
const WHOLE: &str = r#"{"type":"model.completed","seq":3,"finish_reason":"stop"}"#;
const CALLS_BASH: &str = r#"{"type":"model.completed","seq":1,"finish_reason":"tool_calls","calls_planned":true,"tool_calls":[{"id":"a","name":"bash","runs":true}]}"#;
const REFUSED_BASH: &str = r#"{"type":"model.completed","seq":1,"finish_reason":"tool_calls","calls_planned":true,"tool_calls":[{"id":"a","name":"bash","runs":false}]}"#;
const RAN_BASH: &str = r#"{"type":"tool.completed","seq":1,"tool_name":"bash","ok":true}"#;
const RAN_READ: &str = r#"{"type":"tool.completed","seq":1,"tool_name":"read","ok":true}"#;

#[test]
fn a_broken_off_reply_is_read_from_the_trajectory_and_only_the_last_one_ends_the_run() {
    let broke = read_with(serde_json::json!({}), &[WHOLE, CLOSED]);
    assert_eq!((broke.last_reply_broke_off, broke.broken_replies), (true, 1));
    let went_on = read_with(serde_json::json!({}), &[CLOSED, WHOLE]);
    assert_eq!((went_on.last_reply_broke_off, went_on.broken_replies), (false, 1));
}

/// A command the model started and left running can end the sandbox later, so any that ran counts.
#[test]
fn a_command_counts_when_it_had_run_or_was_running() {
    for (lines, ran) in [
        (vec![CALLS_BASH], true),
        (vec![CALLS_BASH, RAN_BASH, WHOLE], true),
        (vec![REFUSED_BASH], false),
        (vec![RAN_READ, WHOLE], false),
        (vec![], false),
    ] {
        assert_eq!(read_with(serde_json::json!({}), &lines).ran_a_command, ran, "{lines:?}");
    }
}

/// An older run is shared as it always was: only its grade speaks.
#[test]
fn only_a_run_that_recorded_what_it_asked_for_is_said_to_have_hit_its_cap() {
    let recorded = serde_json::json!({ "ran_with": {} });
    assert!(read_with(recorded.clone(), &[CUT]).cut_at_cap);
    assert!(!read_with(recorded, &[WHOLE]).cut_at_cap);
    assert!(!read_with(serde_json::json!({}), &[CUT]).cut_at_cap);
}
