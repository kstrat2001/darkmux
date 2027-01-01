//! (#2112) Power posture from no-sudo `pmset` spawns, reusing [`super::thermal`] for the thermal half. Each field
//! degrades to `None` on its own. Why: #1292.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::thermal::{self, ThermalSample};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSource {
    Ac,
    Battery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThermalEmergency {
    /// Verbatim, so the operator can grep the same line back out of `pmset -g log`.
    pub at: String,
    /// `false` both when the emergency is old and when `at` does not parse; `at` stays either way.
    pub within_24h: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PowerPosture {
    pub source: Option<PowerSource>,
    /// Present even on AC power: the last known charge level.
    pub battery_pct: Option<u8>,
    pub low_power_mode: Option<bool>,
    /// `true` only when the `pmset -g` spawn failed; `None` with `false` is a healthy Mac without the feature.
    /// Why: #1665.
    pub low_power_mode_unreadable: bool,
    /// `cpu_speed_limit_pct: 100` means no cap recorded.
    pub thermal: Option<ThermalSample>,
    pub recent_thermal_emergency: Option<ThermalEmergency>,
    /// `true` only when the log was wanted and could not be read: no emergency seen is not none. Why: #3782.
    pub thermal_log_unreadable: bool,
}

impl PowerPosture {
    /// `None` is a log that could not be read.
    pub fn note_thermal_log(&mut self, log: Option<&str>, now: SystemTime) {
        self.thermal_log_unreadable = log.is_none();
        self.recent_thermal_emergency = log.and_then(|log| find_recent_thermal_emergency(log, now));
    }
}

/// An unrecognized state sorts past `critical`; `None` means no sample at all, not severity, so a refusal reads it as
/// "don't refuse" and the log-scan gate as "nothing to scan for". Why: #2112.
pub fn severity(p: &PowerPosture) -> Option<usize> {
    p.thermal
        .as_ref()
        .map(|t| thermal::THERMAL_STATES.iter().position(|s| *s == t.state).unwrap_or(thermal::THERMAL_STATES.len()))
}

pub fn parse_power_source(ps_text: &str) -> Option<PowerSource> {
    let first = ps_text.lines().next()?;
    if first.contains("'AC Power'") {
        Some(PowerSource::Ac)
    } else if first.contains("'Battery Power'") {
        Some(PowerSource::Battery)
    } else {
        None
    }
}

/// Absent on a machine with no battery.
pub fn parse_battery_pct(ps_text: &str) -> Option<u8> {
    let line = ps_text.lines().find(|l| l.contains("InternalBattery"))?;
    let digits: String = line
        .split_once(')')
        .map(|(_, rest)| rest)
        .unwrap_or(line)
        .chars()
        .take_while(|c| c.is_ascii_digit() || c.is_whitespace())
        .collect();
    digits.trim().parse().ok()
}

/// Two key names for two macOS eras: boolean `lowpowermode`, and the Energy Mode dial `powermode` where `1` is Low
/// Power. Whichever is present decides.
pub fn parse_low_power_mode(pmset_g_text: &str) -> Option<bool> {
    for line in pmset_g_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("lowpowermode") {
            return rest.trim().chars().next().map(|c| c == '1');
        }
    }
    for line in pmset_g_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("powermode") {
            return rest.trim().chars().next().map(|c| c == '1');
        }
    }
    None
}

/// Also the `tail -n` bound at the spawn, so a multi-MB log never crosses into this process; the scan only asks
/// "did this happen recently". Why: #2112.
pub const THERMAL_LOG_LINE_CAP: usize = 20_000;

/// Matched case-insensitively on the substring alone: the surrounding sentence has changed across macOS releases.
const THERMAL_EMERGENCY_NEEDLE: &str = "thermal emergency";

/// Pure: no I/O, and the caller supplies `now`.
pub fn find_recent_thermal_emergency(log_text: &str, now: SystemTime) -> Option<ThermalEmergency> {
    // (#2112) Every matching line, newest-first: a wrapped line with no timestamp must not end the search.
    let at = log_text
        .lines()
        .rev()
        .take(THERMAL_LOG_LINE_CAP)
        .filter(|l| l.to_ascii_lowercase().contains(THERMAL_EMERGENCY_NEEDLE))
        .filter_map(timestamp_prefix)
        .next()?;
    let within_24h = seconds_since(&at, now).map(|secs| secs <= 24 * 3600).unwrap_or(false);
    Some(ThermalEmergency { at, within_24h })
}

fn timestamp_prefix(line: &str) -> Option<String> {
    let mut parts = line.split_whitespace();
    let date = parts.next()?;
    let time = parts.next()?;
    let offset = parts.next()?;
    if date.len() == 10 && time.len() == 8 && (offset.starts_with('+') || offset.starts_with('-')) {
        Some(format!("{date} {time} {offset}"))
    } else {
        None
    }
}

fn seconds_since(timestamp: &str, now: SystemTime) -> Option<u64> {
    let epoch = u64::try_from(pmset_timestamp_epoch(timestamp)?).ok()?;
    let event = UNIX_EPOCH + Duration::from_secs(epoch);
    now.duration_since(event).ok().map(|d| d.as_secs())
}

/// Parsed in-process, so the scan does no I/O and works on Linux (GNU `date` has no `-j`). Why: #2112.
fn pmset_timestamp_epoch(timestamp: &str) -> Option<i64> {
    let mut parts = timestamp.split_whitespace();
    let (date, time, offset) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let [year, month, day] = three_fields(date, '-')?;
    let [hour, minute, second] = three_fields(time, ':')?;
    let offset_seconds = utc_offset_seconds(offset)?;
    if !is_real_date(year, month, day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let local = days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second;
    Some(local - offset_seconds)
}

fn digits(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn three_fields(s: &str, sep: char) -> Option<[i64; 3]> {
    let mut it = s.split(sep).map(digits);
    let v = [it.next()??, it.next()??, it.next()??];
    it.next().is_none().then_some(v)
}

fn utc_offset_seconds(offset: &str) -> Option<i64> {
    // Checked before byte slicing: a multi-byte character would split and panic.
    if !offset.is_ascii() || offset.len() != 5 {
        return None;
    }
    let sign = match offset.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, minutes) = (digits(&offset[1..3])?, digits(&offset[3..5])?);
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

fn is_real_date(year: i64, month: i64, day: i64) -> bool {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let month_days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    (1..=12).contains(&month) && (1..=month_days[(month - 1) as usize]).contains(&day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::process::Command;
    use std::sync::OnceLock;

    fn run(cmd: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(cmd).args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Bounded at the spawn (`pmset` takes no line-count flag) and cached per process, since the ~0.8s read does not
    /// change between calls seconds apart. Why: #2112.
    fn thermal_log_bounded() -> Option<String> {
        static CACHE: OnceLock<Option<String>> = OnceLock::new();
        CACHE
            .get_or_init(|| {
                // (#2112) `pipefail`, so a broken `pmset` fails rather than reading as "no emergency"; empty stdout is `None` too,
                // since a real log always prints its header.
                let out = Command::new("sh")
                    .arg("-c")
                    .arg(format!("set -o pipefail; pmset -g log | tail -n {THERMAL_LOG_LINE_CAP}"))
                    .output()
                    .ok()?;
                if !out.status.success() {
                    return None;
                }
                let text = String::from_utf8_lossy(&out.stdout).into_owned();
                if text.trim().is_empty() {
                    None
                } else {
                    Some(text)
                }
            })
            .clone()
    }

    /// Scans `pmset -g log` (~0.8s) only when asked, when thermal is already `fair` or worse, or when on battery or Low
    /// Power Mode. Why: #2112.
    fn sample_impl(always_scan_thermal_log: bool) -> PowerPosture {
        let ps_text = run("pmset", &["-g", "ps"]);
        let source = ps_text.as_deref().and_then(parse_power_source);
        let battery_pct = ps_text.as_deref().and_then(parse_battery_pct);
        // (#1665) Kept raw so a failed spawn and a missing key stay distinct.
        let pmset_g_text = run("pmset", &["-g"]);
        let low_power_mode = pmset_g_text.as_deref().and_then(parse_low_power_mode);
        let low_power_mode_unreadable = pmset_g_text.is_none();
        // (#2779) `read` only: a one-shot reading must not advance a scenario's cursor.
        let thermal = crate::host_source::current().read().thermal;
        let mut posture = PowerPosture {
            source,
            battery_pct,
            low_power_mode,
            low_power_mode_unreadable,
            thermal,
            recent_thermal_emergency: None,
            thermal_log_unreadable: false,
        };
        let should_scan_log = always_scan_thermal_log
            || severity(&posture).map(|s| s >= 1).unwrap_or(false)
            || matches!(posture.source, Some(PowerSource::Battery))
            || posture.low_power_mode == Some(true);
        if should_scan_log {
            posture.note_thermal_log(thermal_log_bounded().as_deref(), SystemTime::now());
        }
        posture
    }

    /// Always scans `pmset -g log`, to name a recent thermal emergency whatever the current state.
    pub fn sample() -> PowerPosture {
        sample_impl(true)
    }

    /// Skips the `pmset -g log` scan unless thermal is already `fair` or worse. Why: #2112.
    pub fn sample_for_preflight() -> PowerPosture {
        sample_impl(false)
    }
}

#[cfg(target_os = "macos")]
pub use imp::{sample, sample_for_preflight};

#[cfg(not(target_os = "macos"))]
pub fn sample() -> PowerPosture {
    PowerPosture {
        source: None,
        battery_pct: None,
        low_power_mode: None,
        low_power_mode_unreadable: false,
        thermal: None,
        recent_thermal_emergency: None,
        thermal_log_unreadable: false,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn sample_for_preflight() -> PowerPosture {
    sample()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS_AC: &str = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=35258467)\t100%; charged; 0:00 remaining present: true\n";
    const PS_BATTERY: &str =
        "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=35258467)\t42%; discharging; 3:10 remaining present: true\n";

    #[test]
    fn parses_ac_and_battery_source() {
        assert_eq!(parse_power_source(PS_AC), Some(PowerSource::Ac));
        assert_eq!(parse_power_source(PS_BATTERY), Some(PowerSource::Battery));
        assert_eq!(parse_power_source("garbage"), None);
    }

    #[test]
    fn parses_battery_percent_from_either_state() {
        assert_eq!(parse_battery_pct(PS_AC), Some(100));
        assert_eq!(parse_battery_pct(PS_BATTERY), Some(42));
        assert_eq!(parse_battery_pct("Now drawing from 'AC Power'\n"), None, "no battery line at all");
    }

    #[test]
    fn low_power_mode_reads_the_legacy_boolean_key() {
        let text = " standby              1\n lowpowermode         1\n womp                 1\n";
        assert_eq!(parse_low_power_mode(text), Some(true));
        let off = " standby              1\n lowpowermode         0\n";
        assert_eq!(parse_low_power_mode(off), Some(false));
    }

    #[test]
    fn low_power_mode_falls_back_to_the_unified_powermode_dial() {
        let text = " standby              1\n powermode            1\n womp                 1\n";
        assert_eq!(parse_low_power_mode(text), Some(true));
        let high = " standby              1\n powermode            2\n";
        assert_eq!(parse_low_power_mode(high), Some(false));
    }

    #[test]
    fn low_power_mode_absent_when_neither_key_appears() {
        let text = " standby              1\n hibernatemode        3\n";
        assert_eq!(parse_low_power_mode(text), None);
    }

    const LOG_FIXTURE: &str = "\
2026-07-10 22:35:32 +0800 Assertions          \tSummary- ...\n\
2026-07-10 22:55:40 +0800 ThermalEvent        \tIgnored DarkWake thermal emergency signal TCPKeepAlive=active\n\
2026-07-10 23:16:05 +0800 Sleep               \tEntering Sleep state due to 'Dark Wake Thermal Emergency': ...\n\
2026-07-11 07:09:50 +0800 Sleep               \tEntering Sleep state due to 'Dark Wake Thermal Emergency': ...\n\
2026-07-11 07:25:00 +0800 Wake                \tDarkWake from Deep Idle\n";

    #[test]
    fn finds_the_most_recent_thermal_emergency_line() {
        let last_at = SystemTime::UNIX_EPOCH
            + Duration::from_secs(seconds_since_epoch_for_test("2026-07-11 07:09:50 +0800") + 3600);
        let found = find_recent_thermal_emergency(LOG_FIXTURE, last_at).expect("a thermal emergency line exists");
        assert_eq!(found.at, "2026-07-11 07:09:50 +0800", "must pick the LAST match, not the first");
        assert!(found.within_24h);
    }

    #[test]
    fn a_thermal_emergency_older_than_24h_is_named_but_not_flagged_recent() {
        let far_future = SystemTime::UNIX_EPOCH
            + Duration::from_secs(seconds_since_epoch_for_test("2026-07-11 07:09:50 +0800") + 48 * 3600);
        let found = find_recent_thermal_emergency(LOG_FIXTURE, far_future).expect("still finds it");
        assert!(!found.within_24h, "48h later must not read as recent");
    }

    /// Why: #3782.
    #[test]
    fn a_log_that_could_not_be_read_is_not_a_log_with_no_emergency() {
        let mut p = PowerPosture {
            source: None,
            battery_pct: None,
            low_power_mode: None,
            low_power_mode_unreadable: false,
            thermal: None,
            recent_thermal_emergency: None,
            thermal_log_unreadable: false,
        };
        p.note_thermal_log(None, SystemTime::now());
        assert!(p.thermal_log_unreadable && p.recent_thermal_emergency.is_none());
        p.note_thermal_log(Some("a header\n"), SystemTime::now());
        assert!(!p.thermal_log_unreadable && p.recent_thermal_emergency.is_none());
        p.note_thermal_log(Some(LOG_FIXTURE), SystemTime::now());
        assert!(!p.thermal_log_unreadable && p.recent_thermal_emergency.is_some());
    }

    #[test]
    fn no_thermal_emergency_line_is_a_clean_none() {
        let clean = "2026-07-11 07:25:00 +0800 Wake                \tDarkWake from Deep Idle\n";
        assert!(find_recent_thermal_emergency(clean, SystemTime::now()).is_none());
    }

    #[test]
    fn ignored_signal_lines_also_match_the_case_insensitive_needle() {
        // "Ignored ... thermal emergency signal" lines count too: #1292 lists both kinds.
        let only_ignored = "2026-08-28 02:36:45 +0800 ThermalEvent        \tIgnored DarkWake thermal emergency signal TCPKeepAlive=active\n";
        assert!(find_recent_thermal_emergency(only_ignored, SystemTime::now()).is_some());
    }

    #[test]
    fn a_continuation_line_with_no_timestamp_does_not_hide_an_older_real_emergency() {
        let log = "\
2026-07-10 23:16:05 +0800 Sleep               \tEntering Sleep state due to 'Dark Wake Thermal Emergency': ...\n\
                            continued thermal emergency detail with no leading timestamp\n";
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds_since_epoch_for_test("2026-07-10 23:16:05 +0800") + 60);
        let found = find_recent_thermal_emergency(log, now).expect("must fall through to the timestamped match");
        assert_eq!(found.at, "2026-07-10 23:16:05 +0800");
    }

    /// Computed outside this crate (BSD `date -j -f` and Python agree), so the oracle is not the parser under test.
    fn seconds_since_epoch_for_test(ts: &str) -> u64 {
        match ts {
            "2026-07-11 07:09:50 +0800" => 1_783_724_990,
            "2026-07-10 23:16:05 +0800" => 1_783_696_565,
            other => panic!("no precomputed epoch for fixture timestamp {other:?}"),
        }
    }

    #[test]
    fn pmset_timestamps_parse_to_unix_seconds() {
        assert_eq!(pmset_timestamp_epoch("2026-07-11 07:09:50 +0800"), Some(1_783_724_990));
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:16:05 +0800"), Some(1_783_696_565));
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:09:50 +0000"), Some(1_783_724_990));
        assert_eq!(pmset_timestamp_epoch("2026-07-10 18:39:50 -0430"), Some(1_783_724_990));
        assert_eq!(pmset_timestamp_epoch("1970-01-01 00:00:00 +0000"), Some(0));
        assert_eq!(pmset_timestamp_epoch("2024-02-29 00:00:00 +0000"), Some(1_709_164_800));
        assert_eq!(pmset_timestamp_epoch("2026-02-29 00:00:00 +0000"), None);
        assert_eq!(pmset_timestamp_epoch("2026-13-01 00:00:00 +0000"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 24:00:00 +0000"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:16:05 0800"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:16:05"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:16 +0800"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:16:05 +0800 trailing"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:16:05 +08000"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:16:05 +0é0"), None);
        assert_eq!(pmset_timestamp_epoch("2026-+7-10 23:16:05 +0800"), None);
        assert_eq!(pmset_timestamp_epoch("2000-02-29 00:00:00 +0000"), Some(951_782_400));
        assert_eq!(pmset_timestamp_epoch("2100-02-29 00:00:00 +0000"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 23:59:59 +2359"), Some(1_783_641_659));
        assert_eq!(pmset_timestamp_epoch("2026-07-10 00:00:00 -2359"), Some(1_783_727_940));
        assert_eq!(pmset_timestamp_epoch("2026-07-10 25:00:00 +0000"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 00:61:00 +0000"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 00:00:61 +0000"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 00:00:00 +2500"), None);
        assert_eq!(pmset_timestamp_epoch("2026-07-10 00:00:00 +0061"), None);
    }

    #[test]
    fn severity_ranks_every_named_state_and_treats_unrecognized_as_past_critical() {
        let at = |state: &str| {
            severity(&PowerPosture {
                source: None,
                battery_pct: None,
                low_power_mode: None,
                low_power_mode_unreadable: false,
                thermal: Some(ThermalSample { state: state.into(), cpu_speed_limit_pct: 100 }),
                recent_thermal_emergency: None,
                thermal_log_unreadable: false,
            })
        };
        assert_eq!(at("nominal"), Some(0));
        assert_eq!(at("fair"), Some(1));
        assert_eq!(at("serious"), Some(2));
        assert_eq!(at("critical"), Some(3));
        assert_eq!(at("apocalyptic"), Some(4), "unrecognized state must sort PAST critical, not be dropped");
    }

    #[test]
    fn severity_is_none_when_there_is_no_thermal_sample_at_all() {
        let p = PowerPosture {
            source: None,
            battery_pct: None,
            low_power_mode: None,
            low_power_mode_unreadable: false,
            thermal: None,
            recent_thermal_emergency: None,
            thermal_log_unreadable: false,
        };
        assert_eq!(severity(&p), None, "unreadable thermal (e.g. Intel Mac) must not read as any known severity");
    }

    // Characterizes `sh`'s own pipefail semantics, which `imp::thermal_log_bounded` relies on.
    #[cfg(target_os = "macos")]
    #[test]
    fn pipefail_makes_a_missing_upstream_command_fail_the_whole_pipeline() {
        let missing_cmd = "definitely-not-a-real-command-darkmux-2112-review";

        let without_pipefail = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{missing_cmd} | tail -n 1"))
            .output()
            .expect("sh must run");
        assert!(
            without_pipefail.status.success(),
            "sanity: without pipefail, `tail` on empty stdin succeeds even though the upstream command doesn't exist"
        );

        let with_pipefail = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("set -o pipefail; {missing_cmd} | tail -n 1"))
            .output()
            .expect("sh must run");
        assert!(
            !with_pipefail.status.success(),
            "pipefail must propagate the missing upstream command's failure through the pipeline"
        );
    }
}
