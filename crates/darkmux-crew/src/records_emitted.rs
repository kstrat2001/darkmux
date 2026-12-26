//! Per-mission flow-record counts for the mission envelope. It lives in crew, not serve, because finalize does
//! and crew cannot depend on serve. Why: #2421.

use darkmux_flow::{FlowAction, FlowRecord};
use darkmux_types::execution_id::ExecutionId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One mission's stream-cost summary; `total_records: 0` on a miss rather than an absent block. Why: #2421.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecordsEmitted {
    /// This mission's records by `action`; a `BTreeMap` so the output is ordered.
    #[serde(default)]
    pub by_action: BTreeMap<String, u64>,
    /// This mission's records on disk as of this finalize; the launch's own closing records land after it. Why: #2421.
    #[serde(default)]
    pub total_records: u64,
    /// Raw JSONL byte length of the counted lines, without the newline.
    #[serde(default)]
    pub total_bytes: u64,
    /// Seconds over `dispatch.*` pairs by `execution_id`; an open one counts to finalize time, `run.*` never. Why: #2426.
    #[serde(default)]
    pub dispatch_seconds: f64,
    /// Bookend pairs matched; with `open_dispatches` it tells "no dispatches" from "all still open".
    #[serde(default)]
    pub dispatch_pairs: u64,
    /// Dispatch starts with no terminal, a superseded repeat start included, credited to the finalize clock.
    #[serde(default)]
    pub open_dispatches: u64,
    /// Last record ts minus first, over this mission's own records; `0.0` on a miss.
    #[serde(default)]
    pub wall_seconds: f64,
    /// The first `machine_uid` on this mission's records, the host-sample join key. `None` leaves the count at 0
    /// and the caller warns; only this machine's samples count. Why: #2421.
    #[serde(default)]
    pub machine_uid: Option<String>,
    /// `machine.telemetry` samples on `machine_uid` inside the mission's wall window. Why: #2413.
    #[serde(default)]
    pub host_samples_in_window: u64,
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn day_stem_to_epoch_days(stem: &str) -> Option<i64> {
    let b = stem.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = stem.get(0..4)?.parse().ok()?;
    let m: i64 = stem.get(5..7)?.parse().ok()?;
    let d: i64 = stem.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(darkmux_flow::days_from_civil(y, m, d))
}

/// One day of margin below the created day absorbs timezone skew; mirrors serve's `BACKFILL_DAY_MARGIN_DAYS`.
const DAY_MARGIN_DAYS: i64 = 1;

/// The pure core. `run.*` never pairs (contract 8), and a repeat start flushes the earlier segment to the
/// finalize clock. Why: #2426.
pub fn aggregate_records_emitted(lines: &[(FlowRecord, u64)], mission_id: &str, finalize_secs: i64) -> RecordsEmitted {
    let mut by_action: BTreeMap<String, u64> = BTreeMap::new();
    let mut total_records: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut first_ts: Option<i64> = None;
    let mut last_ts: Option<i64> = None;
    let mut machine_uid: Option<String> = None;
    let mut open_starts: BTreeMap<ExecutionId, i64> = BTreeMap::new();
    let mut dispatch_seconds: f64 = 0.0;
    let mut dispatch_pairs: u64 = 0;
    let mut open_dispatches: u64 = 0;

    for (rec, line_bytes) in lines {
        if rec.mission_id.as_deref() != Some(mission_id) {
            continue;
        }
        total_records += 1;
        total_bytes += line_bytes;
        *by_action.entry(rec.action.to_string()).or_insert(0) += 1;

        let ts = darkmux_flow::parse_ts_utc(&rec.ts);
        if let Some(ts) = ts {
            first_ts = Some(first_ts.map_or(ts, |f| f.min(ts)));
            last_ts = Some(last_ts.map_or(ts, |l| l.max(ts)));
        }
        if machine_uid.is_none() {
            machine_uid = rec.machine_uid.clone();
        }

        if rec.action == FlowAction::DispatchStart {
            if let (Some(execution), Some(ts)) = (rec.execution_id.clone(), ts) {
                if let Some(prev_start) = open_starts.insert(execution, ts) {
                    dispatch_seconds += (finalize_secs - prev_start).max(0) as f64;
                    open_dispatches += 1;
                }
            }
        } else if matches!(rec.action, FlowAction::DispatchComplete | FlowAction::DispatchError) {
            if let Some(execution) = &rec.execution_id {
                if let Some(start_ts) = open_starts.remove(execution) {
                    dispatch_pairs += 1;
                    if let Some(ts) = ts {
                        dispatch_seconds += (ts - start_ts).max(0) as f64;
                    }
                }
            }
        }
    }

    for start_ts in open_starts.values() {
        dispatch_seconds += (finalize_secs - start_ts).max(0) as f64;
        open_dispatches += 1;
    }

    let wall_seconds = match (first_ts, last_ts) {
        (Some(f), Some(l)) => (l - f).max(0) as f64,
        _ => 0.0,
    };

    let mut host_samples_in_window: u64 = 0;
    if let (Some(mu), Some(f), Some(l)) = (machine_uid.as_deref(), first_ts, last_ts) {
        for (rec, _bytes) in lines {
            if rec.action != FlowAction::MachineTelemetry {
                continue;
            }
            if rec.machine_uid.as_deref() != Some(mu) {
                continue;
            }
            if let Some(ts) = darkmux_flow::parse_ts_utc(&rec.ts) {
                if ts >= f && ts <= l {
                    host_samples_in_window += 1;
                }
            }
        }
    }

    RecordsEmitted {
        by_action,
        total_records,
        total_bytes,
        dispatch_seconds,
        dispatch_pairs,
        open_dispatches,
        wall_seconds,
        machine_uid,
        host_samples_in_window,
    }
}

/// Streams the day files in the mission's window and pre-filters lines on substrings before parsing: a whole
/// read cost ~370ms on a 44 MB file, and every bare dispatch pays it. Why: #2426.
pub fn records_emitted_for_mission(mission_id: &str, mission_created_ts: u64, finalize_secs: i64) -> (RecordsEmitted, Vec<String>) {
    let dir = darkmux_flow::flows_dir();
    let mut day_files_searched: Vec<String> = Vec::new();
    let mut lines: Vec<(FlowRecord, u64)> = Vec::new();

    if let Ok(rd) = std::fs::read_dir(&dir) {
        let min_day = (mission_created_ts as i64) / 86_400 - DAY_MARGIN_DAYS;
        let max_day = finalize_secs.div_euclid(86_400);
        let mut day_paths: Vec<(String, std::path::PathBuf)> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter_map(|p| {
                if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    return None;
                }
                let stem = p.file_stem()?.to_str()?.to_string();
                let days = day_stem_to_epoch_days(&stem)?;
                if days >= min_day && days <= max_day {
                    Some((stem, p))
                } else {
                    None
                }
            })
            .collect();
        day_paths.sort();

        for (stem, path) in day_paths {
            day_files_searched.push(stem);
            let _ = darkmux_flow::reader::for_each_utf8_line(&path, |line| {
                if line.contains(mission_id) || line.contains(FlowAction::MachineTelemetry.as_str()) {
                    let rec = darkmux_flow::reader::parse_record(line);
                    let counted = rec.filter(|r| r.mission_id.as_deref() == Some(mission_id) || r.action == FlowAction::MachineTelemetry);
                    lines.extend(counted.map(|r| (r, line.trim().len() as u64)));
                }
                std::ops::ControlFlow::Continue(())
            });
        }
    }

    let emitted = aggregate_records_emitted(&lines, mission_id, finalize_secs);
    (emitted, day_files_searched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(
        ts: &str,
        action: darkmux_flow::FlowAction,
        mission_id: Option<&str>,
        session_id: Option<&str>,
        machine_uid: Option<&str>,
    ) -> FlowRecord {
        let execution_id = (action.grain() == Some(darkmux_flow::Grain::Execution))
            .then(|| darkmux_types::execution_id::ExecutionId::parse(&format!("exec-test-{}", session_id.unwrap_or("none"))).unwrap());
        FlowRecord {
            ts: ts.to_string(),
            level: darkmux_flow::Level::Info,
            category: darkmux_flow::Category::Work,
            tier: darkmux_flow::Tier::Darkmux,
            stage: darkmux_flow::Stage::Dispatch,
            action,
            handle: "role".to_string(),
            phase_id: None,
            session_id: session_id.map(String::from),
            execution_id,
            source: None,
            model: None,
            reasoning: None,
            mission_id: mission_id.map(String::from),
            machine_id: None,
            machine_uid: machine_uid.map(String::from),
            prev_hash: None,
            hash: None,
            payload: None,
        }
    }

    fn line(r: FlowRecord) -> (FlowRecord, u64) {
        let bytes = serde_json::to_string(&r).unwrap().len() as u64;
        (r, bytes)
    }


    #[test]
    fn executions_sharing_a_session_pair_by_execution_not_by_session() {
        let named = |ts: &str, action, exec: &str| {
            let mut r = rec(ts, action, Some("m1"), Some("m1.task.t"), None);
            r.execution_id = Some(darkmux_types::execution_id::ExecutionId::parse(exec).unwrap());
            line(r)
        };
        use darkmux_flow::FlowAction as A;
        let lines = vec![
            named("2023-11-14T10:00:00Z", A::DispatchStart, "exec-a"),
            named("2023-11-14T10:00:02Z", A::DispatchStart, "exec-b"),
            named("2023-11-14T10:00:05Z", A::DispatchComplete, "exec-b"),
            named("2023-11-14T10:00:10Z", A::DispatchComplete, "exec-a"),
        ];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!((got.dispatch_pairs, got.open_dispatches), (2, 0), "{got:?}");
        assert_eq!(got.dispatch_seconds, 13.0, "a: 10s, b: 3s");
    }

    #[test]
    fn counts_only_the_target_missions_records_from_an_interleaved_file() {
        let lines = vec![
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m2"), Some("s2"), None)),
            line(rec("2023-11-14T10:00:05Z", darkmux_flow::FlowAction::DispatchComplete, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:00:07Z", darkmux_flow::FlowAction::DispatchComplete, Some("m2"), Some("s2"), None)),
            line(rec("2023-11-14T10:00:08Z", darkmux_flow::FlowAction::DispatchTurn, Some("m1"), Some("s1"), None)),
        ];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got.total_records, 3, "only m1's 3 records, not all 5");
        assert_eq!(got.by_action.get("dispatch.start"), Some(&1));
        assert_eq!(got.by_action.get("dispatch.complete"), Some(&1));
        assert_eq!(got.by_action.get("dispatch.turn"), Some(&1));
        assert_eq!(got.by_action.values().sum::<u64>(), 3);
    }

    #[test]
    fn bookends_pair_by_execution_id() {
        let lines = vec![
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:00:10Z", darkmux_flow::FlowAction::DispatchComplete, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:01:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s2"), None)),
            line(rec("2023-11-14T10:01:20Z", darkmux_flow::FlowAction::DispatchError, Some("m1"), Some("s2"), None)),
        ];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got.dispatch_seconds, 10.0 + 20.0);
    }

    #[test]
    fn an_open_dispatch_counts_to_the_finalize_time() {
        let lines = vec![line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None))];
        let finalize_secs = parse_ts_secs_pub("2023-11-14T10:00:42Z");
        let got = aggregate_records_emitted(&lines, "m1", finalize_secs);
        assert_eq!(got.dispatch_seconds, 42.0);
    }

    fn parse_ts_secs_pub(ts: &str) -> i64 {
        darkmux_flow::parse_ts_utc(ts).expect("a well-formed ts")
    }


    #[test]
    fn an_open_run_bookend_is_not_an_execution_a_seat_dispatch_left_open_is() {
        let finalize_secs = parse_ts_secs_pub("2023-11-14T11:00:00Z");
        let lines = vec![
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::RunStart, Some("m1"), Some("m1.run"), None)),
            line(rec("2023-11-14T10:30:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s-seat"), None)),
        ];
        let got = aggregate_records_emitted(&lines, "m1", finalize_secs);
        assert_eq!(got.dispatch_seconds, 1800.0, "only the seat dispatch's open segment counts");
        assert_eq!(got.open_dispatches, 1, "the run must not appear here at all");
        assert_eq!(got.dispatch_pairs, 0);
        assert_eq!(got.total_records, 2);
        assert_eq!(got.by_action.get("run.start"), Some(&1));
        assert_eq!(got.by_action.get("dispatch.start"), Some(&1));
    }

    #[test]
    fn a_run_bookend_pair_never_becomes_a_dispatch_pair_either() {
        let lines = vec![
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::RunStart, Some("m1"), Some("m1.run"), None)),
            line(rec("2023-11-14T11:00:00Z", darkmux_flow::FlowAction::RunComplete, Some("m1"), Some("m1.run"), None)),
        ];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got.dispatch_pairs, 0);
        assert_eq!(got.dispatch_seconds, 0.0);
        assert_eq!(got.open_dispatches, 0);
        assert_eq!(got.total_records, 2, "still real records of this mission");
    }

    #[test]
    fn a_pre_4_0_whole_run_bookend_read_from_an_archive_never_pairs() {
        let archived = |ts: &str, action: &str| {
            let raw = format!(
                r#"{{"ts":"{ts}","level":"info","category":"work","tier":"local","stage":"dispatch","action":"{action}","handle":"review","mission_id":"m1","session_id":"m1","source":"mission"}}"#
            );
            line(darkmux_flow::reader::parse_record(&raw).expect("an archived bookend parses"))
        };
        // flow-action-guard:allow-start — pre-4.0 spellings are this test's input
        let lines = vec![archived("2023-11-14T10:00:00Z", "dispatch start"), archived("2023-11-14T11:00:00Z", "dispatch complete")];
        // flow-action-guard:allow-end
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!((got.dispatch_pairs, got.open_dispatches), (0, 0));
        assert_eq!(got.by_action.get("run.start"), None, "no run grain is synthesized");
    }

    #[test]
    fn a_repeated_dispatch_start_on_one_session_flushes_the_earlier_segment_to_finalize_time() {
        let finalize_secs = parse_ts_secs_pub("2023-11-14T10:10:00Z");
        let lines = vec![
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:05:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None)),
        ];
        let got = aggregate_records_emitted(&lines, "m1", finalize_secs);
        assert_eq!(got.dispatch_seconds, 600.0 + 300.0);
        assert_eq!(got.open_dispatches, 2, "both the flushed segment and the still-open final one");
        assert_eq!(got.dispatch_pairs, 0, "neither segment ever saw a real terminal");
    }

    #[test]
    fn a_repeated_start_that_later_terminates_pairs_against_the_second_start_only() {
        let lines = vec![
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:05:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:07:00Z", darkmux_flow::FlowAction::DispatchComplete, Some("m1"), Some("s1"), None)),
        ];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got.open_dispatches, 1, "the flushed first segment");
        assert_eq!(got.dispatch_pairs, 1, "the second start paired with the real terminal");
        assert_eq!(got.dispatch_seconds, 120.0, "only the paired segment's 2 minutes, clamped floor on the flushed one");
    }

    #[test]
    fn machine_uid_field_names_which_machines_samples_were_joined() {
        let lines = vec![line(rec(
            "2023-11-14T10:00:00Z",
            darkmux_flow::FlowAction::DispatchStart,
            Some("m1"),
            Some("s1"),
            Some("mac-1"),
        ))];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got.machine_uid.as_deref(), Some("mac-1"));
    }

    #[test]
    fn no_machine_uid_on_any_matched_record_leaves_the_field_none() {
        let lines = vec![line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None))];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got.machine_uid, None);
    }

    #[test]
    fn host_samples_counted_only_inside_window_and_only_for_the_missions_machine() {
        let lines = vec![
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), Some("mac-1"))),
            line(rec("2023-11-14T10:01:00Z", darkmux_flow::FlowAction::DispatchComplete, Some("m1"), Some("s1"), Some("mac-1"))),
            line(rec("2023-11-14T10:00:30Z", darkmux_flow::FlowAction::MachineTelemetry, None, None, Some("mac-1"))),
            line(rec("2023-11-14T10:00:31Z", darkmux_flow::FlowAction::MachineTelemetry, None, None, Some("mac-2"))),
            line(rec("2023-11-14T09:59:00Z", darkmux_flow::FlowAction::MachineTelemetry, None, None, Some("mac-1"))),
            line(rec("2023-11-14T10:02:00Z", darkmux_flow::FlowAction::MachineTelemetry, None, None, Some("mac-1"))),
        ];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got.host_samples_in_window, 1);
    }

    #[test]
    fn wall_seconds_is_last_minus_first_ts_of_the_missions_own_records() {
        let lines = vec![
            line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:05:00Z", darkmux_flow::FlowAction::DispatchTurn, Some("m1"), Some("s1"), None)),
            line(rec("2023-11-14T10:10:00Z", darkmux_flow::FlowAction::DispatchComplete, Some("m1"), Some("s1"), None)),
        ];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got.wall_seconds, 600.0);
    }

    #[test]
    fn no_records_for_the_mission_is_an_honest_all_zero_block() {
        let lines = vec![line(rec("2023-11-14T10:00:00Z", darkmux_flow::FlowAction::DispatchStart, Some("other"), Some("s1"), None))];
        let got = aggregate_records_emitted(&lines, "m1", 0);
        assert_eq!(got, RecordsEmitted::default());
    }


    #[test]
    fn day_stem_round_trips_a_known_date() {
        assert_eq!(day_stem_to_epoch_days("2023-11-14"), Some(1_700_000_000 / 86_400));
    }


    fn write_day_jsonl(dir: &std::path::Path, stem: &str, lines: &[serde_json::Value]) {
        std::fs::create_dir_all(dir).unwrap();
        let mut text = String::new();
        for v in lines {
            text.push_str(&serde_json::to_string(v).unwrap());
            text.push('\n');
        }
        std::fs::write(dir.join(format!("{stem}.jsonl")), text).unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn the_day_file_window_never_scans_past_the_finalize_day() {
        let tmp = tempfile::TempDir::new().unwrap();
        write_day_jsonl(
            tmp.path(),
            "2023-11-14",
            &[serde_json::json!({
                "ts": "2023-11-14T10:00:00Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "dispatch.turn",
                "handle": "coder", "mission_id": "m1"
            })],
        );
        write_day_jsonl(
            tmp.path(),
            "2023-11-20",
            &[serde_json::json!({
                "ts": "2023-11-20T10:00:00Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "dispatch.turn",
                "handle": "coder", "mission_id": "m1"
            })],
        );

        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };
        let created_ts = darkmux_flow::parse_ts_utc("2023-11-14T00:00:00Z").unwrap() as u64;
        let finalize_secs = darkmux_flow::parse_ts_utc("2023-11-14T23:00:00Z").unwrap();
        let (emitted, searched) = records_emitted_for_mission("m1", created_ts, finalize_secs);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        assert_eq!(searched, vec!["2023-11-14".to_string()], "the future day file must not even be OPENED");
        assert_eq!(emitted.total_records, 1, "only the in-window day file's record counts");
    }

    #[test]
    #[serial_test::serial]
    fn foreign_missions_never_leak_into_the_disk_scan_result() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut lines = vec![serde_json::json!({
            "ts": "2023-11-14T10:00:00Z", "level": "info", "category": "work",
            "tier": "local", "stage": "dispatch", "action": "dispatch.start",
            "handle": "coder", "mission_id": "m1", "session_id": "s1"
        })];
        for i in 0..50 {
            lines.push(serde_json::json!({
                "ts": "2023-11-14T10:00:01Z", "level": "info", "category": "work",
                "tier": "local", "stage": "dispatch", "action": "dispatch.turn",
                "handle": "coder", "mission_id": format!("sibling-{i}"), "session_id": format!("s{i}")
            }));
        }
        write_day_jsonl(tmp.path(), "2023-11-14", &lines);
        // An undecodable line and a day that cannot be read cost only themselves. Why: #3988.
        let day = tmp.path().join("2023-11-14.jsonl");
        let torn = [b"\xff\xfe\n".as_slice(), &std::fs::read(&day).unwrap()].concat();
        std::fs::write(&day, torn).unwrap();
        std::fs::create_dir(tmp.path().join("2023-11-15.jsonl")).unwrap();

        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };
        let (emitted, _searched) = records_emitted_for_mission("m1", 1_700_000_000, 1_800_000_000);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
        assert_eq!(emitted.total_records, 1, "only m1's own record, none of the 50 siblings");
    }
}


#[cfg(test)]
mod disk_cost_check {
    use super::*;
    use std::io::Write;

    /// Prints the disk path's cost on a 60k-line day file; run with `--nocapture`. Why: #2426.
    #[test]
    #[serial_test::serial]
    fn records_emitted_for_mission_disk_cost_on_a_60k_line_day_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let day_file = tmp.path().join("2023-11-14.jsonl");
        {
            let mut f = std::fs::File::create(&day_file).unwrap();
            for i in 0..60_000u32 {
                let sec = i % 60;
                let ts = format!("2023-11-14T10:{:02}:{:02}Z", (i / 3600) % 60, sec);
                let (mission, action, session): (String, &str, String) = match i % 100 {
                    0 => ("m-cost".to_string(), "dispatch.start", "s-cost".to_string()),
                    1 => ("m-cost".to_string(), "dispatch.complete", "s-cost".to_string()),
                    2 => (String::new(), "machine.telemetry", String::new()),
                    n => (format!("other-mission-{}", n % 37), "dispatch.turn", format!("s-{}", n)),
                };
                let padding = "x".repeat(500);
                let line = if action == "machine.telemetry" {
                    format!(
                        r#"{{"ts":"{ts}","level":"info","category":"telemetry","tier":"local","stage":"dispatch","action":"machine.telemetry","handle":"host","machine_uid":"mac-cost","payload":{{"pad":"{padding}"}}}}"#
                    )
                } else {
                    format!(
                        r#"{{"ts":"{ts}","level":"info","category":"work","tier":"local","stage":"dispatch","action":"{action}","handle":"coder","mission_id":"{mission}","session_id":"{session}","machine_uid":"mac-cost","payload":{{"pad":"{padding}"}}}}"#
                    )
                };
                writeln!(f, "{line}").unwrap();
            }
        }
        let bytes = std::fs::metadata(&day_file).unwrap().len();

        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serialized via #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };

        let start = std::time::Instant::now();
        let (got, _searched) = records_emitted_for_mission("m-cost", 1_700_000_000, 1_800_000_000);
        let elapsed = start.elapsed();

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        println!(
            "#2421 round-2 cost check: records_emitted_for_mission over a {} byte / 60000 line day file              ({} records matched `m-cost`) took {:?}",
            bytes, got.total_records, elapsed
        );
        assert_eq!(got.total_records, 1200, "600 start + 600 complete for m-cost across the 60k lines");
    }
}

#[cfg(test)]
mod cost_check {
    use super::*;

    /// Prints the in-memory aggregation's cost on 60k lines; run with `--nocapture`. Why: #2421.
    #[test]
    fn aggregate_records_emitted_cost_on_60k_lines() {
        let mut lines: Vec<(FlowRecord, u64)> = Vec::with_capacity(60_000);
        for i in 0..60_000u32 {
            let sec = i % 60;
            let ts = format!("2023-11-14T10:{:02}:{:02}Z", (i / 3600) % 60, sec);
            let mission = if i % 10 == 0 { "sibling" } else { "m-cost" };
            let (action, session) = match i % 50 {
                0 => (darkmux_flow::FlowAction::DispatchStart, Some(format!("s{}", i / 50))),
                1 => (darkmux_flow::FlowAction::DispatchComplete, Some(format!("s{}", i / 50))),
                _ => (darkmux_flow::FlowAction::DispatchTurn, Some(format!("s{}", i / 50))),
            };
            lines.push((
                FlowRecord {
                    ts,
                    level: darkmux_flow::Level::Info,
                    category: darkmux_flow::Category::Work,
                    tier: darkmux_flow::Tier::Darkmux,
                    stage: darkmux_flow::Stage::Dispatch,
                    action,
                    handle: "coder".to_string(),
                    phase_id: None,
                    session_id: session,
                    execution_id: None,
                    source: None,
                    model: None,
                    reasoning: None,
                    mission_id: Some(mission.to_string()),
                    machine_id: None,
                    machine_uid: Some("mac-cost".to_string()),
                    prev_hash: None,
                    hash: None,
                    payload: None,
                },
                80,
            ));
        }
        let start = std::time::Instant::now();
        let got = aggregate_records_emitted(&lines, "m-cost", 0);
        let elapsed = start.elapsed();
        println!(
            "#2421 cost check: aggregate_records_emitted over {} lines ({} matched `m-cost`) took {:?}",
            lines.len(),
            got.total_records,
            elapsed
        );
        assert!(got.total_records > 0);
    }
}
