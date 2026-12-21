//! Which hub stream a record rides: the one rule the live write and the outage backfill both apply.
//! Why heartbeats stay local (#2101), which ride anyway (#3210, #3298), and lab runs never (#3074).

use crate::payload::{DispatchHeartbeatPayload, StreamPhase};
use crate::{FlowAction, FlowRecord, HubStream, Payload};

/// Why structural (no `partial_index`, nothing generated), and why a beat that read a chunk never travels: #3210, #3293.
pub fn is_prompt_phase_heartbeat(p: &DispatchHeartbeatPayload) -> bool {
    let opener = p.prompt_chars.is_some();
    let progress = p.prompt_processed.is_some() && p.prompt_total.is_some();
    p.partial_index.is_none() && p.generated_chars == Some(0) && (opener || progress)
}

/// Why 20 s, and the viewer's mirror of it (`tokenRate.ts`): #3210, #3293.
pub const HUB_GENERATION_BEAT_INTERVAL_MS: u64 = 20_000;

/// Why the first beat past the stream-open chunk also rides: #3298. Mirrored in `tokenRate.ts`.
pub const STREAM_OPEN_MAX_CHARS: u64 = 16;

pub fn heartbeat_rides_hub(p: &DispatchHeartbeatPayload) -> bool {
    is_prompt_phase_heartbeat(p) || p.hub_relay == Some(true)
}

/// Why it marks by the beat's own clock, plus first output and each tool call entered: #3210, #3298.
#[derive(Debug, Default)]
pub struct HubRelayGate {
    last_ms: Option<u64>,
    output_relayed: bool,
    tools_relayed: Vec<String>,
}

impl HubRelayGate {
    /// Why every stream's first generation beat is marked: #3293.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// A beat with no clock of its own is not marked; a clock that stepped back marks at once.
    pub fn mark(&mut self, p: &mut DispatchHeartbeatPayload) {
        if is_prompt_phase_heartbeat(p) {
            return;
        }
        let Some(at) = p.sampled_at_ms else { return };
        let past_chunk = p.generated_chars.is_some_and(|c| c > STREAM_OPEN_MAX_CHARS);
        let new_tool = self.new_tool_of(p);
        let interval_due = self.last_ms.is_none_or(|last| at < last || at - last >= HUB_GENERATION_BEAT_INTERVAL_MS);
        let first_output = past_chunk && !self.output_relayed;
        if interval_due || first_output || new_tool.is_some() {
            self.last_ms = Some(at);
            self.output_relayed |= past_chunk;
            self.tools_relayed.extend(new_tool);
            p.hub_relay = Some(true);
        }
    }

    /// A call counts once by name: a name streamed in pieces is one call (#3298).
    fn new_tool_of(&self, p: &DispatchHeartbeatPayload) -> Option<String> {
        let name = p.tool_name.as_deref().filter(|n| !n.is_empty() && p.phase == Some(StreamPhase::WritingToolCall))?;
        let seen = self.tools_relayed.iter().any(|t| t.starts_with(name) || name.starts_with(t.as_str()));
        (!seen).then(|| name.to_owned())
    }
}

/// `action` is `None` for an archive line from before actions; it rides the work stream.
pub(crate) fn hub_stream_for(action: Option<&FlowAction>, payload: Option<&Payload>, session_id: Option<&str>) -> Option<HubStream> {
    if crate::is_lab_session(session_id) {
        return None;
    }
    let Some(action) = action else {
        return Some(HubStream::Work);
    };
    if *action == FlowAction::DispatchTurnHeartbeat {
        return match payload {
            Some(Payload::DispatchTurnHeartbeat(p)) if heartbeat_rides_hub(p) => Some(HubStream::Work),
            _ => None,
        };
    }
    action.hub_stream()
}

pub(crate) fn hub_stream_of_record(record: &FlowRecord) -> Option<HubStream> {
    hub_stream_for(Some(&record.action), record.payload.as_ref(), record.session_id.as_deref())
}

/// Only a heartbeat's payload is read: the backfill walks every line of an outage.
pub(crate) fn hub_stream_of_value(record: &serde_json::Value) -> Option<HubStream> {
    let action = crate::reader::action_of(record);
    let payload = (action == Some(FlowAction::DispatchTurnHeartbeat)).then(|| crate::reader::payload_of(record)).flatten();
    hub_stream_for(action.as_ref(), payload.as_ref(), record.get("session_id").and_then(|s| s.as_str()))
}

/// Why this machine's viewers get exactly these from the local file: #3294.
pub fn stays_off_hub(record: &serde_json::Value) -> bool {
    hub_stream_of_value(record).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_types::session_id::{RunId, SessionId};
    use serde_json::json;

    fn solo() -> String {
        SessionId::adhoc(RunId::standalone("s-3210").unwrap(), "coder", "n").wire()
    }

    fn lab() -> String {
        SessionId::adhoc(RunId::lab("l-3210").unwrap(), "coder", "n").wire()
    }

    /// The heartbeat shapes the writers produce (`dispatch_internal.rs`, `direct_stream.rs`).
    fn opener() -> serde_json::Value {
        json!({"turn_seq": 2, "cumulative_chars": 0, "sampled_at_ms": 1, "generated_chars": 0, "prompt_chars": 9000})
    }
    fn progress_before_generation() -> serde_json::Value {
        json!({"turn_seq": 2, "cumulative_chars": 0, "sampled_at_ms": 2, "generated_chars": 0, "prompt_processed": 1024, "prompt_total": 2516})
    }
    fn progress_after_generation() -> serde_json::Value {
        json!({"turn_seq": 2, "partial_index": 4, "cumulative_chars": 30, "sampled_at_ms": 3, "generated_chars": 42, "prompt_processed": 2516, "prompt_total": 2516})
    }
    fn plain_beat() -> serde_json::Value {
        json!({"turn_seq": 2, "partial_index": 9, "cumulative_chars": 80, "sampled_at_ms": 4, "generated_chars": 120})
    }

    fn line(payload: serde_json::Value, session: String) -> serde_json::Value {
        json!({"ts": "2026-10-18T00:00:00Z", "level": "info", "category": "work", "tier": "local", "stage": "dispatch",
            "action": "dispatch.turn.heartbeat", "handle": "h", "session_id": session, "payload": payload})
    }

    fn typed(payload: serde_json::Value) -> DispatchHeartbeatPayload {
        serde_json::from_value(payload).unwrap()
    }

    /// Why: #3210.
    #[test]
    fn only_prompt_phase_heartbeats_are_prompt_phase() {
        assert!(is_prompt_phase_heartbeat(&typed(opener())), "the opener");
        assert!(is_prompt_phase_heartbeat(&typed(progress_before_generation())), "a prefill report");
        assert!(!is_prompt_phase_heartbeat(&typed(progress_after_generation())), "a beat after generation carries the count too");
        assert!(!is_prompt_phase_heartbeat(&typed(plain_beat())), "a plain beat");
        let mut unsaid = progress_before_generation();
        unsaid["generated_chars"] = serde_json::Value::Null;
        assert!(!is_prompt_phase_heartbeat(&typed(unsaid)), "a beat that does not say what was generated");
        assert!(
            !is_prompt_phase_heartbeat(&typed(json!({"turn_seq": 2, "partial_index": 1, "cumulative_chars": 0, "sampled_at_ms": 5,
                "generated_chars": 0, "prompt_processed": 2516, "prompt_total": 2516}))),
            "a beat that read a chunk, whatever it says was generated (#3293 review: reasoning the runtime did not count)"
        );
        let mut half = progress_before_generation();
        half.as_object_mut().unwrap().remove("prompt_total");
        assert!(!is_prompt_phase_heartbeat(&typed(half)), "a count with no total");
    }

    /// Why: #3210, contract 3.
    #[test]
    fn a_day_file_line_routes_by_the_same_rule() {
        let route = |payload, session| hub_stream_of_value(&line(payload, session));
        assert_eq!(route(opener(), solo()), Some(HubStream::Work));
        assert_eq!(route(progress_before_generation(), solo()), Some(HubStream::Work));
        assert_eq!(route(progress_after_generation(), solo()), None);
        assert_eq!(route(plain_beat(), solo()), None);
        assert_eq!(route(opener(), lab()), None, "a lab run's opener stays local");
        assert_eq!(route(progress_before_generation(), lab()), None, "a lab run's report stays local");
        let no_payload = json!({"ts": "2026-10-18T00:00:00Z", "action": "dispatch.turn.heartbeat", "handle": "h"});
        assert_eq!(hub_stream_of_value(&no_payload), None, "a heartbeat with no payload stays local");
    }

    /// Why: #3210, #3298.
    #[test]
    fn the_gate_marks_one_generation_beat_per_interval() {
        let mut gate = HubRelayGate::default();
        let mut relayed = Vec::new();
        let mut opener = typed(opener());
        gate.mark(&mut opener);
        assert_eq!(opener.hub_relay, None, "a prompt-phase beat is not marked");
        for i in 0..=35u64 {
            let at = 10_000 + i * 2_000;
            let mut beat = typed(json!({"turn_seq": 2, "partial_index": i + 1, "cumulative_chars": i * 10, "sampled_at_ms": at, "generated_chars": i * 40 + 1}));
            gate.mark(&mut beat);
            if beat.hub_relay == Some(true) {
                relayed.push(at - 10_000);
            }
            assert!(beat.hub_relay != Some(false), "never written false");
        }
        assert_eq!(relayed, [0, 2_000, 22_000, 42_000, 62_000]);
        let mut late_report = typed(progress_before_generation());
        gate.mark(&mut late_report);
        assert_eq!(late_report.hub_relay, None, "a prompt-phase beat never consumes the gate");
    }

    /// Why: #3210, #3293.
    #[test]
    fn a_new_stream_marks_its_first_generation_beat() {
        let mut gate = HubRelayGate::default();
        let gen = |at: u64, part: u64| typed(json!({"turn_seq": 2, "partial_index": part, "cumulative_chars": 1, "sampled_at_ms": at, "generated_chars": 40}));
        let mut first = gen(1_000, 1);
        gate.mark(&mut first);
        gate.reset();
        let mut next_turn = gen(6_000, 1);
        gate.mark(&mut next_turn);
        assert_eq!((first.hub_relay, next_turn.hub_relay), (Some(true), Some(true)), "5 s apart, across a new stream");
        let mut again = gen(8_000, 2);
        gate.mark(&mut again);
        assert_eq!(again.hub_relay, None, "inside the interval within one stream");
    }

    fn beat_at(at: u64, part: u64, chars: u64, tool: Option<&str>) -> DispatchHeartbeatPayload {
        let mut v = json!({"turn_seq": 10, "partial_index": part, "cumulative_chars": 0, "sampled_at_ms": at, "generated_chars": chars});
        if let Some(t) = tool {
            v["phase"] = json!("writing_tool_call");
            v["tool_name"] = json!(t);
        }
        typed(v)
    }

    fn marked_of(gate: &mut HubRelayGate, beats: Vec<DispatchHeartbeatPayload>) -> Vec<u64> {
        let mut out = Vec::new();
        for mut b in beats {
            gate.mark(&mut b);
            if b.hub_relay == Some(true) {
                out.push(b.sampled_at_ms.unwrap());
            }
        }
        out
    }

    /// Why: #3298.
    #[test]
    fn the_first_beat_past_the_stream_open_chunk_rides_too() {
        let mut gate = HubRelayGate::default();
        gate.reset();
        let turn10 = vec![
            beat_at(1_792_325_921_976, 1, 3, None),
            beat_at(1_792_325_923_953, 153, 573, None),
            beat_at(1_792_325_925_983, 321, 1_263, None),
            beat_at(1_792_325_928_013, 450, 1_800, None),
            beat_at(1_792_325_930_072, 561, 2_321, None),
            beat_at(1_792_325_932_072, 689, 2_831, None),
        ];
        assert_eq!(marked_of(&mut gate, turn10), [1_792_325_921_976, 1_792_325_923_953], "the chunk, then the first real output");
        // A stream whose first beat already is real output marks one, as before.
        gate.reset();
        let big_first = vec![beat_at(1_000, 1, 40, None), beat_at(3_000, 2, 400, None)];
        assert_eq!(marked_of(&mut gate, big_first), [1_000]);
        // Exactly the chunk bound is still only a chunk; one past it is output.
        gate.reset();
        let edge = vec![beat_at(1_000, 1, 3, None), beat_at(2_000, 2, STREAM_OPEN_MAX_CHARS, None), beat_at(3_000, 3, STREAM_OPEN_MAX_CHARS + 1, None), beat_at(5_000, 4, 90, None)];
        assert_eq!(marked_of(&mut gate, edge), [1_000, 3_000]);
    }

    /// Why: #3298.
    #[test]
    fn entering_a_tool_call_rides_and_leaving_it_does_not() {
        let mut gate = HubRelayGate::default();
        gate.reset();
        let mut turn8 = vec![beat_at(1_792_325_898_984, 1, 3, None), beat_at(1_792_325_900_856, 163, 656, None)];
        for at in [903_460u64, 905_469, 907_476, 909_483, 911_493, 914_501, 916_510] {
            turn8.push(beat_at(1_792_325_000_000 + at, 293, 1_238, Some("edit")));
        }
        turn8.push(beat_at(1_792_325_918_070, 294, 5_236, None));
        assert_eq!(
            marked_of(&mut gate, turn8),
            [1_792_325_898_984, 1_792_325_900_856, 1_792_325_903_460],
            "the chunk, the first output and the call's first writing beat"
        );
        // A second call, named differently, is a new call too.
        gate.reset();
        let two = vec![beat_at(1_000, 1, 40, Some("read")), beat_at(3_000, 1, 40, Some("read")), beat_at(5_000, 2, 90, Some("edit"))];
        assert_eq!(marked_of(&mut gate, two), [1_000, 5_000]);
    }

    /// Why: #3298. The viewer's mirror reads the same cases (`ui/src/lib/tokenRate.test.ts`).
    #[test]
    fn the_shared_cases_route_as_written() {
        let doc: serde_json::Value = serde_json::from_str(include_str!("../../../tests/hub_relay/cases.json")).expect("the cases parse");
        assert_eq!(doc["stream_open_max_chars"], STREAM_OPEN_MAX_CHARS);
        assert_eq!(doc["interval_ms"], HUB_GENERATION_BEAT_INTERVAL_MS);
        let cases = doc["cases"].as_array().expect("cases");
        assert!(cases.len() >= 8, "the corpus lost cases");
        let mut wrong = Vec::new();
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let mut gate = HubRelayGate::default();
            let got: Vec<&str> = case["beats"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| {
                    let mut p = typed(v.clone());
                    if p.prompt_chars.is_some() {
                        gate.reset();
                    }
                    gate.mark(&mut p);
                    match (is_prompt_phase_heartbeat(&p), p.hub_relay == Some(true)) {
                        (true, _) => "prompt",
                        (false, true) => "relay",
                        (false, false) => "local",
                    }
                })
                .collect();
            let want: Vec<&str> = case["expect"].as_array().unwrap().iter().map(|e| e.as_str().unwrap()).collect();
            if got != want {
                wrong.push(format!("{name}: got {got:?}, want {want:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn the_viewer_mirrors_the_stream_open_chunk() {
        let ts = include_str!("../../../ui/src/lib/tokenRate.ts");
        let want = format!("const STREAM_OPEN_MAX_CHARS = {STREAM_OPEN_MAX_CHARS};");
        assert!(ts.contains(&want), "ui/src/lib/tokenRate.ts must declare `{want}`");
    }

    #[test]
    fn the_viewer_mirrors_the_relay_interval() {
        let ts = include_str!("../../../ui/src/lib/tokenRate.ts");
        let digits = HUB_GENERATION_BEAT_INTERVAL_MS.to_string();
        let mut grouped = String::new();
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i) % 3 == 0 {
                grouped.push('_');
            }
            grouped.push(c);
        }
        let want = format!("export const HUB_RELAY_INTERVAL_MS = {grouped};");
        assert!(ts.contains(&want), "ui/src/lib/tokenRate.ts must declare `{want}`");
    }

    /// Why: #3210.
    #[test]
    fn a_marked_generation_beat_rides_the_hub() {
        let mut marked = plain_beat();
        marked["hub_relay"] = json!(true);
        assert_eq!(hub_stream_of_value(&line(marked.clone(), solo())), Some(HubStream::Work));
        assert_eq!(hub_stream_of_value(&line(plain_beat(), solo())), None);
        assert_eq!(hub_stream_of_value(&line(marked, lab())), None, "contract 3");
    }

    #[test]
    fn other_actions_keep_their_action_route() {
        let rec = |action: &str, session: String| json!({"ts": "2026-10-18T00:00:00Z", "action": action, "handle": "h", "session_id": session});
        assert_eq!(hub_stream_of_value(&rec("dispatch.tool", solo())), Some(HubStream::Work));
        assert_eq!(hub_stream_of_value(&rec("machine.telemetry", solo())), Some(HubStream::Telemetry));
        assert_eq!(hub_stream_of_value(&rec("dispatch.tool", lab())), None);
        assert_eq!(hub_stream_of_value(&json!({"ts": "2026-10-18T00:00:00Z", "handle": "h"})), Some(HubStream::Work), "a record naming no action");
    }

    #[test]
    fn the_record_and_the_value_route_alike() {
        for payload in [opener(), progress_before_generation(), progress_after_generation(), plain_beat()] {
            for session in [solo(), lab()] {
                let v = line(payload.clone(), session);
                let r = crate::reader::parse_record(&v.to_string()).expect("a record");
                assert_eq!(hub_stream_of_record(&r), hub_stream_of_value(&v), "{v}");
            }
        }
    }

    /// Why: #3294.
    #[test]
    fn stays_off_hub_is_exactly_what_persist_skips() {
        let mut marked = plain_beat();
        marked["hub_relay"] = json!(true);
        let rec = |action: &str, session: String| json!({"ts": "2026-10-18T00:00:00Z", "action": action, "handle": "h", "session_id": session});
        let cases = [
            (line(opener(), solo()), false, "a prompt-phase opener comes from Redis"),
            (line(progress_before_generation(), solo()), false, "a prefill report comes from Redis"),
            (line(marked.clone(), solo()), false, "a relayed generation beat comes from Redis"),
            (line(plain_beat(), solo()), true, "an unmarked 2 s generation beat comes from the file"),
            (line(progress_after_generation(), solo()), true, "a beat after generation started comes from the file"),
            (line(opener(), lab()), true, "a lab run's opener comes from the file"),
            (line(marked, lab()), true, "a lab run's marked beat comes from the file"),
            (rec("dispatch.turn", lab()), true, "a lab run's record comes from the file"),
            (rec("dispatch.turn", solo()), false, "work comes from Redis"),
            (rec("machine.telemetry", solo()), false, "a host sample comes from Redis"),
            (json!({"ts": "2026-10-18T00:00:00Z", "handle": "h"}), false, "a record naming no action rides the hub"),
        ];
        for (v, local, why) in cases {
            assert_eq!(stays_off_hub(&v), local, "{why}: {v}");
            let r = crate::reader::parse_record(&v.to_string());
            if let Some(r) = r {
                assert_eq!(stays_off_hub(&v), hub_stream_of_record(&r).is_none(), "persist routes it the same way: {v}");
            }
        }
    }
}
