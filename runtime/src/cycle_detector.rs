//! Flags a tool call repeated within a sliding window, edge-triggered and warn-only:
//! #418. An unbroken repeat of call and result ends the dispatch: #3707.

use std::collections::VecDeque;

pub const DEFAULT_WINDOW_SIZE: usize = 10;

/// Appearances of one hash within the window before warning.
pub const DEFAULT_WARN_THRESHOLD: usize = 3;

/// Warn-only, no bail: #418.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CycleSignal {
    /// Edge-triggered: later repeats at or above the threshold return `None`.
    Suspected {
        tool_name: String,
        canonical_args: String,
        count: usize,
        window_size: usize,
    },
}

#[derive(Debug)]
pub struct CycleDetector {
    window: VecDeque<String>,
    window_size: usize,
    warn_threshold: usize,
    /// Quiet until the hash drops out of the window and re-crosses the threshold.
    warned: std::collections::HashSet<String>,
}

impl CycleDetector {
    pub fn new() -> Self {
        Self::with_thresholds(DEFAULT_WINDOW_SIZE, DEFAULT_WARN_THRESHOLD)
    }

    pub fn with_thresholds(window_size: usize, warn_threshold: usize) -> Self {
        Self {
            window: VecDeque::with_capacity(window_size),
            window_size,
            warn_threshold,
            warned: std::collections::HashSet::new(),
        }
    }

    pub fn record(&mut self, tool_name: &str, raw_args: &str) -> Option<CycleSignal> {
        let canonical = canonical_args(tool_name, raw_args);
        let hash = format!("{tool_name}|{canonical}");

        if self.window.len() >= self.window_size {
            let dropped = self.window.pop_front();
            // A hash that drops out of the window may warn again.
            if let Some(d) = dropped.as_ref() {
                if !self.window.contains(d) {
                    self.warned.remove(d);
                }
            }
        }
        self.window.push_back(hash.clone());

        let count = self.window.iter().filter(|h| **h == hash).count();

        if count >= self.warn_threshold && !self.warned.contains(&hash) {
            self.warned.insert(hash.clone());
            return Some(CycleSignal::Suspected {
                tool_name: tool_name.to_string(),
                canonical_args: canonical,
                count,
                window_size: self.window_size,
            });
        }
        None
    }
}

impl Default for CycleDetector {
    fn default() -> Self {
        Self::new()
    }
}

/// Counted in turns, because the warning reaches the model only at the next turn.
/// Why ten, and the known limit on an unchanging poll: #3894.
pub const UNBROKEN_REPEAT_LIMIT: usize = 10;

/// The edge-triggered warning alone never ends such a run; any other call or a
/// different result restarts the streak: #3707.
#[derive(Debug, Default)]
pub struct UnbrokenRepeat {
    last: Option<u64>,
    last_turn: u32,
    first_turn: u32,
    streak: usize,
}

impl UnbrokenRepeat {
    pub fn new() -> Self {
        Self::default()
    }

    /// The turn the current streak started on.
    pub fn began_on(&self) -> u32 {
        self.first_turn
    }

    /// Returns the streak only on the turn that brings it to [`UNBROKEN_REPEAT_LIMIT`].
    pub fn record(&mut self, turn: u32, tool_name: &str, raw_args: &str, result: &str) -> Option<usize> {
        use std::hash::{Hash, Hasher};
        let args = same_call_args(tool_name, raw_args);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (tool_name, args, result).hash(&mut h);
        let key = h.finish();
        let next_turn = self.last == Some(key) && turn != self.last_turn;
        self.streak = match (self.last == Some(key), next_turn) {
            (true, true) => self.streak + 1,
            (true, false) => self.streak,
            (false, _) => 1,
        };
        if self.streak == 1 {
            self.first_turn = turn;
        }
        self.last = Some(key);
        self.last_turn = turn;
        (next_turn && self.streak == UNBROKEN_REPEAT_LIMIT).then_some(self.streak)
    }
}

/// A series of different edits to one file is work, so an edit keeps its full arguments: #3707.
pub fn same_call_args(tool_name: &str, raw_args: &str) -> String {
    if matches!(tool_name, "edit" | "write") {
        return raw_args.to_string();
    }
    canonical_args(tool_name, raw_args)
}

/// What makes two calls the same for cycle detection, per tool: #483. Why an edit
/// refactor of one file can trip the warning: #3894.
pub fn canonical_args(tool_name: &str, raw_args: &str) -> String {
    let parsed: serde_json::Value = match serde_json::from_str(raw_args) {
        Ok(v) => v,
        Err(_) => return raw_args.to_string(),
    };
    let Some(obj) = parsed.as_object() else {
        return raw_args.to_string();
    };
    let keep: &[&str] = match tool_name {
        // Different ranges of one file are paging, not a cycle: #483.
        "read" => &["path", "offset", "limit"],
        "edit" | "write" => &["path"],
        "bash" => &["command"],
        "search" => &["pattern", "path"],
        _ => return raw_args.to_string(),
    };
    let mut filtered = serde_json::Map::new();
    for k in keep {
        if let Some(v) = obj.get(*k) {
            filtered.insert(k.to_string(), v.clone());
        }
    }
    // The standalone build's key order: #3112.
    crate::key_order::sorted(serde_json::Value::Object(filtered)).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn canonical_read_keeps_path_and_range() {
        // #483: distinct ranges of one file are not a cycle.
        let a = canonical_args("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        let b = canonical_args("read", r#"{"path":"/x.ts","offset":100,"limit":200}"#);
        assert_ne!(a, b, "reads of different ranges must NOT be canonically equal (#483)");
        let c = canonical_args("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        assert_eq!(a, c, "re-reading the identical range is still a cycle");
        assert!(a.contains("/x.ts"));
        let d = canonical_args("read", r#"{"path":"/x.ts","offset":1,"limit":50,"max_bytes":999}"#);
        assert_eq!(a, d, "max_bytes is noise; dropped from the canonical form");
    }

    #[test]
    fn canonical_read_distinguishes_paths() {
        let a = canonical_args("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        let b = canonical_args("read", r#"{"path":"/y.ts","offset":1,"limit":50}"#);
        assert_ne!(a, b, "different paths must produce different canonical forms");
    }

    #[test]
    fn canonical_bash_keeps_full_command() {
        let a = canonical_args("bash", r#"{"command":"ls -la","timeout_seconds":30}"#);
        let b = canonical_args("bash", r#"{"command":"ls -la","timeout_seconds":60}"#);
        assert_eq!(a, b, "timeout_seconds is noise; command is the cycle discriminator");

        let c = canonical_args("bash", r#"{"command":"pwd"}"#);
        assert_ne!(a, c, "different commands must distinguish");
    }

    #[test]
    fn canonical_edit_keeps_path_drops_edits_array() {
        let a = canonical_args("edit", r#"{"path":"/x.ts","edits":[{"old_string":"a","new_string":"b"}]}"#);
        let b = canonical_args("edit", r#"{"path":"/x.ts","edits":[{"old_string":"c","new_string":"d"}]}"#);
        assert_eq!(a, b, "different edit attempts on the same file are a cycle");
    }

    #[test]
    fn canonical_search_keeps_pattern_and_path() {
        let a = canonical_args("search", r#"{"pattern":"TODO","path":"/src","max_results":10}"#);
        let b = canonical_args("search", r#"{"pattern":"TODO","path":"/src","max_results":50}"#);
        assert_eq!(a, b, "max_results is noise; pattern+path is the discriminator");

        let c = canonical_args("search", r#"{"pattern":"FIXME","path":"/src"}"#);
        assert_ne!(a, c, "different patterns must distinguish");
    }

    #[test]
    fn canonical_unknown_tool_falls_back_to_raw_args() {
        // An unknown tool keeps every field.
        let a = canonical_args("future-tool", r#"{"foo":1,"bar":2}"#);
        let b = canonical_args("future-tool", r#"{"foo":1,"bar":3}"#);
        assert_ne!(a, b);
    }

    #[test]
    fn canonical_malformed_json_falls_back_to_raw() {
        let raw = "not valid json {";
        let canonical = canonical_args("read", raw);
        assert_eq!(canonical, raw, "malformed args fall back so we don't crash");
    }


    #[test]
    fn detector_does_not_fire_under_threshold() {
        let mut d = CycleDetector::with_thresholds(10, 3);
        assert!(d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#).is_none());
        assert!(d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#).is_none());
    }

    #[test]
    fn detector_fires_when_third_occurrence_crosses_threshold() {
        let mut d = CycleDetector::with_thresholds(10, 3);
        d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        let signal = d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        let Some(CycleSignal::Suspected { tool_name, count, window_size, .. }) = signal else {
            panic!("expected Suspected, got {signal:?}");
        };
        assert_eq!(tool_name, "read");
        assert_eq!(count, 3);
        assert_eq!(window_size, 10);
    }

    #[test]
    fn detector_does_not_fire_on_distinct_range_reads() {
        // #483: paging through a large file must not warn.
        let mut d = CycleDetector::with_thresholds(10, 3);
        assert!(d.record("read", r#"{"path":"/big.ts","offset":0,"limit":100}"#).is_none());
        assert!(d.record("read", r#"{"path":"/big.ts","offset":100,"limit":100}"#).is_none());
        assert!(d.record("read", r#"{"path":"/big.ts","offset":200,"limit":100}"#).is_none());
        assert!(d.record("read", r#"{"path":"/big.ts","offset":300,"limit":100}"#).is_none());
    }

    #[test]
    fn detector_edge_triggers_does_not_warn_repeatedly() {
        let mut d = CycleDetector::with_thresholds(10, 3);
        d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        let first = d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        assert!(first.is_some(), "first crossing should fire");
        // Already warned: silent.
        let second = d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        assert!(second.is_none(), "edge-triggered detector must not fire repeatedly");
        let third = d.record("read", r#"{"path":"/x.ts","offset":1,"limit":50}"#);
        assert!(third.is_none());
    }

    #[test]
    fn detector_isolates_per_tool_and_per_canonical_form() {
        let mut d = CycleDetector::with_thresholds(10, 3);
        d.record("read", r#"{"path":"/a.ts","offset":1,"limit":50}"#);
        d.record("read", r#"{"path":"/b.ts","offset":1,"limit":50}"#);
        d.record("read", r#"{"path":"/c.ts","offset":1,"limit":50}"#);
        d.record("bash", r#"{"command":"ls"}"#);
    }

    #[test]
    fn detector_re_arms_when_hash_drops_out_of_window() {
        let mut d = CycleDetector::with_thresholds(5, 3);
        d.record("read", r#"{"path":"/x.ts","offset":1}"#);
        d.record("read", r#"{"path":"/x.ts","offset":1}"#);
        let first = d.record("read", r#"{"path":"/x.ts","offset":1}"#);
        assert!(first.is_some());

        // Five distinct calls evict /x.ts from the window.
        d.record("bash", r#"{"command":"ls"}"#);
        d.record("bash", r#"{"command":"pwd"}"#);
        d.record("bash", r#"{"command":"date"}"#);
        d.record("bash", r#"{"command":"whoami"}"#);
        d.record("bash", r#"{"command":"echo hi"}"#);

        // /x.ts re-enters and warns again.
        d.record("read", r#"{"path":"/x.ts","offset":1}"#);
        d.record("read", r#"{"path":"/x.ts","offset":1}"#);
        let re_fire = d.record("read", r#"{"path":"/x.ts","offset":1}"#);
        assert!(re_fire.is_some(), "detector must re-arm after hash drops out of window");
    }

    #[test]
    fn detector_window_size_one_fires_immediately_on_repeat() {
        let mut d = CycleDetector::with_thresholds(1, 1);
        let first = d.record("read", r#"{"path":"/x.ts"}"#);
        assert!(first.is_some(), "window=1 + threshold=1 fires on first call");
        // Window of one: each call evicts the last, so it re-arms and fires again.
        let second = d.record("read", r#"{"path":"/x.ts"}"#);
        assert!(second.is_some());
    }

    #[test]
    fn detector_doesnt_double_count_within_threshold_check() {
        let mut d = CycleDetector::with_thresholds(10, 3);
        let first = d.record("read", r#"{"path":"/x.ts"}"#);
        assert!(first.is_none(), "single call must not fire (count=1, threshold=3)");
        let second = d.record("read", r#"{"path":"/x.ts"}"#);
        assert!(second.is_none(), "two calls must not fire (count=2, threshold=3)");
    }

    #[test]
    fn detector_handles_malformed_args_gracefully() {
        let mut d = CycleDetector::with_thresholds(10, 3);
        // Malformed args fall back to the raw string, so identical ones still trip.
        d.record("read", "garbage");
        d.record("read", "garbage");
        let signal = d.record("read", "garbage");
        assert!(signal.is_some(), "identical malformed args should still cycle-detect");
    }

    #[test]
    fn detector_default_construction() {
        let d = CycleDetector::default();
        assert_eq!(d.window_size, DEFAULT_WINDOW_SIZE);
        assert_eq!(d.warn_threshold, DEFAULT_WARN_THRESHOLD);
    }


    /// A production trace that fired cycle detection 10 times in 100 turns (Beat 48).
    #[test]
    fn fixture_beat48_run1_test_iteration_loop_fires_cycle_detector() {
        let raw = include_str!(
            "../tests/fixtures/cycle-traces/beat48-run1-read-edit-bash-test-iteration.jsonl"
        );
        let mut detector = CycleDetector::new();
        let mut fired = 0usize;
        let mut tool_calls = 0usize;
        for line in raw.lines() {
            if line.is_empty() {
                continue;
            }
            let event: serde_json::Value = serde_json::from_str(line)
                .expect("fixture lines must parse as JSON");
            let event_type = event["type"].as_str().unwrap_or("");
            if event_type == "tool.completed" {
                tool_calls += 1;
                let tool_name = event["tool_name"].as_str().unwrap_or("");
                // The fixture carries no raw args; synthesize the canonical fields.
                let synth_args = match tool_name {
                    "read" | "edit" | "write" => {
                        r#"{"path":"/workspace/test/tokenRotation.test.js"}"#
                    }
                    "bash" => {
                        r#"{"command":"cd /workspace && npm test -- test/tokenRotation.test.js"}"#
                    }
                    _ => "{}",
                };
                if detector.record(tool_name, synth_args).is_some() {
                    fired += 1;
                }
            }
        }
        assert!(
            fired >= 1,
            "fixture must reproduce at least one cycle-suspected fire (got {fired} fires across {tool_calls} tool calls)"
        );
    }


    #[test]
    fn an_identical_call_and_result_repeated_unbroken_reaches_the_limit_once() {
        let mut r = UnbrokenRepeat::new();
        for turn in 1..UNBROKEN_REPEAT_LIMIT as u32 {
            assert_eq!(r.record(turn, "bash", r#"{"command":"grep -rn x src"}"#, "same"), None, "turn {turn} is under the limit");
        }
        let at = UNBROKEN_REPEAT_LIMIT as u32;
        assert_eq!(r.record(at, "bash", r#"{"command":"grep -rn x src"}"#, "same"), Some(UNBROKEN_REPEAT_LIMIT));
        assert_eq!(r.record(at, "bash", r#"{"command":"grep -rn x src"}"#, "same"), None, "a duplicate in the firing turn does not fire again");
        assert_eq!(r.record(at + 1, "bash", r#"{"command":"grep -rn x src"}"#, "same"), None, "it fires once");
    }

    #[test]
    fn any_other_call_in_between_restarts_the_streak() {
        // edit, test, edit, test: the test command repeats, never unbroken.
        let mut r = UnbrokenRepeat::new();
        for turn in 0..(UNBROKEN_REPEAT_LIMIT as u32 * 3) {
            assert_eq!(r.record(turn * 2, "bash", r#"{"command":"cargo test"}"#, "1 failed"), None);
            assert_eq!(r.record(turn * 2 + 1, "edit", r#"{"path":"src/a.rs"}"#, "ok"), None);
        }
    }

    #[test]
    fn the_same_call_with_a_changing_result_is_not_a_repeat() {
        // Polling that progresses is work, not a loop.
        let mut r = UnbrokenRepeat::new();
        for turn in 0..(UNBROKEN_REPEAT_LIMIT as u32 * 3) {
            assert_eq!(r.record(turn, "bash", r#"{"command":"cat status"}"#, &format!("step {turn}")), None);
        }
    }

    #[test]
    fn identical_calls_within_one_turn_count_once() {
        // Duplicates within one turn must not end the run before the warning arrives.
        let mut r = UnbrokenRepeat::new();
        for _ in 0..(UNBROKEN_REPEAT_LIMIT * 3) {
            assert_eq!(r.record(1, "read", r#"{"path":"a","offset":1,"limit":5}"#, "same"), None);
        }
        for turn in 2..UNBROKEN_REPEAT_LIMIT as u32 {
            assert_eq!(r.record(turn, "read", r#"{"path":"a","offset":1,"limit":5}"#, "same"), None, "turn {turn}");
        }
        assert_eq!(r.record(UNBROKEN_REPEAT_LIMIT as u32, "read", r#"{"path":"a","offset":1,"limit":5}"#, "same"), Some(UNBROKEN_REPEAT_LIMIT));
    }

    #[test]
    fn different_edits_to_one_file_are_not_a_repeat() {
        let mut r = UnbrokenRepeat::new();
        for i in 0..(UNBROKEN_REPEAT_LIMIT as u32 * 3) {
            let args = format!(r#"{{"path":"src/a.rs","old_string":"v{i}","new_string":"v{}"}}"#, i + 1);
            assert_eq!(r.record(i, "edit", &args, "Edited src/a.rs"), None, "edit {i}");
        }
    }

    #[test]
    fn a_repeat_streak_compares_canonical_args() {
        // Whitespace and key order in the JSON are not a different call.
        let mut r = UnbrokenRepeat::new();
        let mut last = None;
        for turn in 0..UNBROKEN_REPEAT_LIMIT as u32 {
            let args = if turn % 2 == 0 { r#"{"path":"a","offset":1,"limit":5}"# } else { r#"{ "limit": 5, "offset": 1, "path": "a" }"# };
            last = r.record(turn, "read", args, "same");
        }
        assert_eq!(last, Some(UNBROKEN_REPEAT_LIMIT));
    }
}
