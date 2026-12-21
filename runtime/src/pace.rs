//! Host-driven pause file in the out dir: #2114. Why a torn read holds a live pause,
//! the heartbeat ceiling, and the guard against a future-dated stamp: #3894.

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// 15 minutes. Override via `DARKMUX_MAX_PAUSE_MS`.
pub const DEFAULT_MAX_PAUSE_MS: u64 = 900_000;

/// Every field defaulted, so a partial or forward-compatible file still parses.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PaceFile {
    #[serde(default)]
    pub pause: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    /// `None` (a hand-written file) reads as fresh; a writer re-stamps it to keep holding.
    #[serde(default)]
    pub written_at_ms: Option<u64>,
    /// A host-set turn delay, honored only while fresh by `pause_is_expired`, never the
    /// raw `is_expired`: #2774.
    #[serde(default)]
    pub turn_delay_ms: Option<u64>,
}

impl PaceFile {
    pub fn reason_or_default(&self) -> String {
        self.reason.clone().unwrap_or_else(|| "paused".to_string())
    }

    /// Covers only a stamp behind the reader; callers use `pause_is_expired`, which also
    /// guards a future-dated stamp: #3894.
    pub fn is_expired(&self, now_ms: u64, max_pause_ms: u64) -> bool {
        match self.written_at_ms {
            Some(written_at) => now_ms.saturating_sub(written_at) > max_pause_ms,
            None => false,
        }
    }
}

/// Read once at dispatch startup, like the other host-forwarded knobs.
pub fn max_pause_ms() -> u64 {
    std::env::var("DARKMUX_MAX_PAUSE_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_MAX_PAUSE_MS)
}

pub fn pace_file_path(out_dir: &Path) -> PathBuf {
    out_dir.join("pace.json")
}

/// The torn-read and future-stamp tolerances across polls: #3894.
#[derive(Default)]
pub struct PaceReader {
    warned_malformed: bool,
    /// Separate from `warned_malformed`, so each failure shape warns once.
    warned_malformed_while_paused: bool,
    /// `None` once the file goes missing: a delete releases immediately.
    last_good: Option<PaceFile>,
    /// The future stamp already granted its one grace interval; a different stamp gets
    /// its own.
    future_skew_grace_used: Option<u64>,
}

impl PaceReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Absent releases immediately; malformed holds a cached pause for one more poll,
    /// and `max_pause_ms` still expires a dead writer: #3894.
    pub fn read(&mut self, out_dir: &Path) -> Option<PaceFile> {
        let path = pace_file_path(out_dir);
        let contents = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => {
                self.last_good = None;
                self.warned_malformed = false;
                self.warned_malformed_while_paused = false;
                return None;
            }
        };
        match serde_json::from_str::<PaceFile>(&contents) {
            Ok(pace) => {
                // A valid write clears both warn states.
                self.warned_malformed = false;
                self.warned_malformed_while_paused = false;
                self.last_good = Some(pace.clone());
                Some(pace)
            }
            Err(e) => {
                if let Some(cached) = self.last_good.clone().filter(|p| p.pause) {
                    if !self.warned_malformed_while_paused {
                        eprintln!(
                            "darkmux-runtime: ⚠ malformed pace file at {}: {e} (was paused — \
                             holding the last-known pause state for this interval rather than \
                             releasing; a dead writer still expires via max_pause_ms)",
                            path.display()
                        );
                        self.warned_malformed_while_paused = true;
                    }
                    return Some(cached);
                }
                if !self.warned_malformed {
                    eprintln!(
                        "darkmux-runtime: ⚠ malformed pace file at {}: {e} (ignoring, treating as no pause)",
                        path.display()
                    );
                    self.warned_malformed = true;
                }
                None
            }
        }
    }

    /// A stamp more than `max_pause_ms` in the future gets one poll of grace, then
    /// expires if it repeats unchanged: #3894.
    pub fn pause_is_expired(&mut self, pace: &PaceFile, now_ms: u64, max_pause_ms: u64) -> bool {
        if pace.is_expired(now_ms, max_pause_ms) {
            self.future_skew_grace_used = None;
            return true;
        }
        let future_skew_ms = pace
            .written_at_ms
            .map(|written_at| written_at.saturating_sub(now_ms))
            .unwrap_or(0);
        if future_skew_ms > max_pause_ms {
            if self.future_skew_grace_used == pace.written_at_ms {
                true
            } else {
                // A first sighting, or a stamp that moved forward: a live writer's heartbeat.
                self.future_skew_grace_used = pace.written_at_ms;
                false
            }
        } else {
            self.future_skew_grace_used = None;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_file_reads_as_none() {
        let ws = tempfile::tempdir().unwrap();
        let mut reader = PaceReader::new();
        assert_eq!(reader.read(ws.path()), None);
    }

    #[test]
    fn valid_pause_file_parses() {
        let out_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            pace_file_path(out_dir.path()),
            r#"{"pause": true, "reason": "thermal", "state": "hot"}"#,
        )
        .unwrap();
        let mut reader = PaceReader::new();
        let pace = reader.read(out_dir.path()).unwrap();
        assert!(pace.pause);
        assert_eq!(pace.reason.as_deref(), Some("thermal"));
        assert_eq!(pace.state.as_deref(), Some("hot"));
    }

    #[test]
    fn turn_delay_ms_parses_when_present_and_defaults_to_none() {
        let out_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            pace_file_path(out_dir.path()),
            r#"{"pause": false, "reason": "thermal-duty-cycle", "state": "fair", "turn_delay_ms": 15000}"#,
        )
        .unwrap();
        let mut reader = PaceReader::new();
        let pace = reader.read(out_dir.path()).unwrap();
        assert!(!pace.pause, "a duty-cycle instruction is NOT a pause");
        assert_eq!(pace.turn_delay_ms, Some(15_000));

        // A file with no `turn_delay_ms` parses as `None`.
        std::fs::write(pace_file_path(out_dir.path()), r#"{"pause": true}"#).unwrap();
        let plain = reader.read(out_dir.path()).unwrap();
        assert_eq!(plain.turn_delay_ms, None);
    }

    #[test]
    fn malformed_file_is_ignored_not_fatal() {
        let out_dir = tempfile::tempdir().unwrap();
        std::fs::write(pace_file_path(out_dir.path()), "{not json").unwrap();
        let mut reader = PaceReader::new();
        assert_eq!(reader.read(out_dir.path()), None);
    }

    #[test]
    fn reason_or_default_falls_back() {
        let pace = PaceFile { pause: true, reason: None, state: None, written_at_ms: None, turn_delay_ms: None };
        assert_eq!(pace.reason_or_default(), "paused");
    }

    #[test]
    fn no_timestamp_never_expires() {
        let pace = PaceFile { pause: true, reason: None, state: None, written_at_ms: None, turn_delay_ms: None };
        assert!(!pace.is_expired(1_000_000_000, 900_000));
    }

    #[test]
    fn fresh_timestamp_is_not_expired() {
        let pace = PaceFile {
            pause: true,
            reason: None,
            state: None,
            written_at_ms: Some(1_000_000_000),
            turn_delay_ms: None,
        };
        assert!(!pace.is_expired(1_000_000_000 + 899_999, 900_000));
    }

    #[test]
    fn stale_timestamp_past_max_pause_is_expired() {
        let pace = PaceFile {
            pause: true,
            reason: None,
            state: None,
            written_at_ms: Some(1_000_000_000),
            turn_delay_ms: None,
        };
        assert!(pace.is_expired(1_000_000_000 + 900_001, 900_000));
    }

    #[test]
    fn clock_skew_does_not_underflow_into_false_expiry() {
        // Writer ahead of the reader: `saturating_sub` must not wrap.
        let pace = PaceFile {
            pause: true,
            reason: None,
            state: None,
            written_at_ms: Some(2_000_000),
            turn_delay_ms: None,
        };
        assert!(!pace.is_expired(1_000_000, 900_000));
    }

    #[test]
    fn a_fresh_re_stamp_keeps_it_paused_regardless_of_reason() {
        // No hold-forever flag: a re-stamped pause stays unexpired.
        let pace = PaceFile {
            pause: true,
            reason: Some("thermal-critical".into()),
            state: None,
            written_at_ms: Some(5_000_000),
            turn_delay_ms: None,
        };
        assert!(
            !pace.is_expired(5_000_000 + 1_000, 900_000),
            "a stamp re-written well inside max_pause_ms stays fresh, whatever the reason"
        );
    }

    #[test]
    fn a_stale_stamp_expires_regardless_of_reason() {
        // No reason string exempts a pause from the ceiling.
        let pace = PaceFile {
            pause: true,
            reason: Some("thermal-critical".into()),
            state: None,
            written_at_ms: Some(1_000_000_000),
            turn_delay_ms: None,
        };
        assert!(pace.is_expired(1_000_000_000 + 900_001, 900_000));
    }


    #[test]
    fn malformed_read_while_previously_paused_holds_the_cached_pause() {
        let out_dir = tempfile::tempdir().unwrap();
        let mut reader = PaceReader::new();
        std::fs::write(
            pace_file_path(out_dir.path()),
            r#"{"pause": true, "reason": "thermal", "written_at_ms": 1000}"#,
        )
        .unwrap();
        let first = reader.read(out_dir.path()).unwrap();
        assert!(first.pause);

        // A torn read.
        std::fs::write(pace_file_path(out_dir.path()), "{not json").unwrap();
        let held = reader.read(out_dir.path());
        assert_eq!(
            held,
            Some(PaceFile {
                pause: true,
                reason: Some("thermal".into()),
                state: None,
                written_at_ms: Some(1000),
                turn_delay_ms: None,
            }),
            "a malformed read while previously paused must return the CACHED pace file, not None"
        );
    }

    #[test]
    fn malformed_read_with_no_prior_pause_still_returns_none() {
        let out_dir = tempfile::tempdir().unwrap();
        let mut reader = PaceReader::new();
        std::fs::write(pace_file_path(out_dir.path()), "{not json").unwrap();
        assert_eq!(reader.read(out_dir.path()), None);
    }

    #[test]
    fn malformed_read_after_a_non_paused_cache_returns_none() {
        // The last good state was not paused, so there is nothing to hold.
        let out_dir = tempfile::tempdir().unwrap();
        let mut reader = PaceReader::new();
        std::fs::write(pace_file_path(out_dir.path()), r#"{"pause": false}"#).unwrap();
        reader.read(out_dir.path()).unwrap();
        std::fs::write(pace_file_path(out_dir.path()), "{not json").unwrap();
        assert_eq!(reader.read(out_dir.path()), None);
    }

    #[test]
    fn deleting_the_file_releases_a_cached_pause_immediately() {
        // A delete is a deliberate release, not a read race.
        let out_dir = tempfile::tempdir().unwrap();
        let mut reader = PaceReader::new();
        std::fs::write(pace_file_path(out_dir.path()), r#"{"pause": true}"#).unwrap();
        reader.read(out_dir.path()).unwrap();
        std::fs::remove_file(pace_file_path(out_dir.path())).unwrap();
        assert_eq!(reader.read(out_dir.path()), None);
    }

    #[test]
    fn a_valid_write_after_a_held_malformed_read_clears_the_tolerance_state() {
        let out_dir = tempfile::tempdir().unwrap();
        let mut reader = PaceReader::new();
        std::fs::write(pace_file_path(out_dir.path()), r#"{"pause": true}"#).unwrap();
        reader.read(out_dir.path()).unwrap();
        std::fs::write(pace_file_path(out_dir.path()), "{not json").unwrap();
        reader.read(out_dir.path()).unwrap();
        std::fs::write(pace_file_path(out_dir.path()), r#"{"pause": false}"#).unwrap();
        let resumed = reader.read(out_dir.path()).unwrap();
        assert!(!resumed.pause, "a fresh valid write must be reflected, not the stale cache");
    }


    #[test]
    fn a_stamp_far_in_the_future_holds_for_one_interval_then_expires() {
        let mut reader = PaceReader::new();
        let pace = PaceFile {
            pause: true,
            reason: Some("thermal".into()),
            state: None,
            written_at_ms: Some(10_000_000), // way ahead of now_ms below
            turn_delay_ms: None,
        };
        let now_ms = 1_000_000;
        let max_pause_ms = 900_000;

        assert!(
            !reader.pause_is_expired(&pace, now_ms, max_pause_ms),
            "first sighting of a future-dated stamp gets one grace interval, not an instant expiry"
        );
        assert!(
            reader.pause_is_expired(&pace, now_ms, max_pause_ms),
            "the SAME anomaly seen again must expire — grace is one-time, not infinite hold"
        );
    }

    #[test]
    fn a_moderately_future_stamp_within_max_pause_ms_is_not_flagged() {
        let mut reader = PaceReader::new();
        let pace = PaceFile {
            pause: true,
            reason: None,
            state: None,
            written_at_ms: Some(1_000_100), // 100ms ahead
            turn_delay_ms: None,
        };
        assert!(!reader.pause_is_expired(&pace, 1_000_000, 900_000));
        assert!(!reader.pause_is_expired(&pace, 1_000_000, 900_000), "stays fine on repeat polls too");
    }

    #[test]
    fn a_live_writer_advancing_its_future_stamp_never_trips_twice_in_a_row() {
        // A writer ahead by a constant amount re-stamps a new value each poll: never expires.
        let mut reader = PaceReader::new();
        let now_ms = 1_000_000;
        let max_pause_ms = 900_000;
        for step in 0..5u64 {
            let pace = PaceFile {
                pause: true,
                reason: None,
                state: None,
                written_at_ms: Some(now_ms + max_pause_ms + 1 + step),
                turn_delay_ms: None,
            };
            assert!(
                !reader.pause_is_expired(&pace, now_ms, max_pause_ms),
                "step {step}: a fresh future-dated stamp each poll must not expire"
            );
        }
    }

    #[test]
    fn past_expiry_takes_priority_and_resets_future_skew_grace() {
        let mut reader = PaceReader::new();
        let future = PaceFile {
            pause: true,
            reason: None,
            state: None,
            written_at_ms: Some(10_000_000),
            turn_delay_ms: None,
        };
        assert!(!reader.pause_is_expired(&future, 1_000_000, 900_000));

        // A stale past stamp expires by the ordinary rule, whatever the grace state.
        let stale = PaceFile {
            pause: true,
            reason: None,
            state: None,
            written_at_ms: Some(1_000_000),
            turn_delay_ms: None,
        };
        assert!(reader.pause_is_expired(&stale, 1_000_000 + 900_001, 900_000));
    }
}
