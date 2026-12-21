//! (#2705) Battery: fast charge telemetry from `IOPSCopyPowerSourcesInfo` (~0.1 ms) and the ~4 ms `AppleSmartBattery` walk
//! only on the hourly health poll, recorded on change. No advice; both capacity ratios are labeled. Why: #2731.

use darkmux_flow::payload::ChargeState;

/// Absence of this node means the machine has no battery: not an error, not a zero.
pub const BATTERY_SERVICE_CLASS: &str = "AppleSmartBattery";

/// The gas gauge's "no estimate" sentinel: it reads absent, never zero minutes. Why: #2705.
pub const TIME_ESTIMATE_UNAVAILABLE: i64 = 65535;

/// Hourly plus once at daemon start, set by how fast the values move; a poll whose values match the last emits nothing.
/// Why: #2731.
pub const HEALTH_POLL_INTERVAL_MS: u64 = 60 * 60 * 1000;

/// A missing fact is never promoted to a state: `Held` needs on AC, not charging, not full, and current within
/// [`HELD_CURRENT_TOLERANCE_MA`]; anything short of that is `Unknown`.
pub fn charge_state_from(
    on_ac: bool,
    charging: bool,
    fully_charged: Option<bool>,
    current_ma: Option<i64>,
) -> ChargeState {
    if !on_ac {
        return ChargeState::Discharging;
    }
    if charging {
        return ChargeState::Charging;
    }
    match (fully_charged, current_ma) {
        (Some(true), _) => ChargeState::Full,
        (Some(false), Some(ma)) if ma.abs() <= HELD_CURRENT_TOLERANCE_MA => ChargeState::Held,
        _ => ChargeState::Unknown,
    }
}

/// Gauge noise, not an Apple-documented figure. Why: #3006.
pub const HELD_CURRENT_TOLERANCE_MA: i64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatterySample {
    /// A ratio, not one key: on Apple Silicon `CurrentCapacity` is already a percent over a constant 100, on Intel both
    /// are mAh.
    pub charge_pct: u8,
    /// Not the negation of `charging`: a laptop on AC at 100% reports `on_ac: true, charging: false`.
    pub on_ac: bool,
    pub charging: bool,
    pub state: ChargeState,
    /// `None` is the common case (on AC, charging, or the estimator settling), never zero.
    pub minutes_to_empty: Option<u32>,
}

/// Every field optional; `PartialEq` is what the edge detector compares, so a new field widens what counts as a change.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BatteryHealth {
    pub cycle_count: Option<u64>,
    pub design_capacity_mah: Option<u64>,
    /// Raw, recorded beside the nominal figure; neither is called "capacity". Why: #2731.
    pub raw_max_capacity_mah: Option<u64>,
    pub nominal_charge_capacity_mah: Option<u64>,
    /// Unreliable on Apple Silicon (reads "Check Battery" on a healthy pack): recorded as read, never shown as the
    /// condition; a UI shows [`Self::condition_word`]. Why: #2821.
    pub condition: Option<String>,
    /// (#2821) The authoritative condition: an empty string is a definite "no condition", distinct from `None` (key absent).
    pub health_condition: Option<String>,
    /// A failure override in [`Self::condition_word`] only: `0` never certifies "Normal" by itself. Why: #2821.
    pub permanent_failure_status: Option<i64>,
    pub temperature_c: Option<f64>,
    /// Read from the pack's own lifetime counters, so it survives restarts. Buckets stay unlabeled (Apple documents no
    /// band edges); the unit is hours, cross-checked against `total_operating_ms`. Why: #2731.
    pub time_at_soc_ms: Option<Vec<u64>>,
    pub total_operating_ms: Option<u64>,
}

impl BatteryHealth {
    /// An all-absent reading is no source, not a machine fact with every field null.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Labeled raw: it is not the figure macOS Settings displays. Why: #2731.
    pub fn raw_capacity_pct(&self) -> Option<f64> {
        capacity_pct(self.raw_max_capacity_mah, self.design_capacity_mah)
    }

    pub fn nominal_capacity_pct(&self) -> Option<f64> {
        capacity_pct(self.nominal_charge_capacity_mah, self.design_capacity_mah)
    }

    /// (#2821) Permanent failure overrides to "Service Battery"; else an empty `health_condition` is "Normal", a word passes
    /// through verbatim, and an unreadable one is `None`, never "Normal".
    pub fn condition_word(&self) -> Option<String> {
        if let Some(pfs) = self.permanent_failure_status {
            if pfs != 0 {
                return Some("Service Battery".to_string());
            }
        }
        match self.health_condition.as_deref() {
            Some("") => Some("Normal".to_string()),
            Some(word) => Some(word.to_string()),
            None => None,
        }
    }
}

fn capacity_pct(numerator: Option<u64>, design: Option<u64>) -> Option<f64> {
    let (n, d) = (numerator?, design?);
    if d == 0 {
        return None;
    }
    Some(((n as f64 / d as f64) * 1000.0).round() / 10.0)
}

/// Clamped to 0-100: the gauge can read slightly over max right after a full charge (#2706's floor compares it).
pub fn charge_pct_from(current: Option<i64>, max: Option<i64>) -> Option<u8> {
    let (c, m) = (current?, max?);
    if m <= 0 || c < 0 {
        return None;
    }
    Some(((c.saturating_mul(100) / m).clamp(0, 100)) as u8)
}

/// Zero is absent too: the gauge reports `0` while the estimator settles after a power transition. Why: #2705.
pub fn minutes_to_empty_from(raw: Option<i64>, on_ac: bool, charging: bool) -> Option<u32> {
    if on_ac || charging {
        return None;
    }
    let v = raw?;
    if v <= 0 || v >= TIME_ESTIMATE_UNAVAILABLE {
        return None;
    }
    Some(v as u32)
}

/// One hour, the unit the battery's lifetime counters count in.
pub const HOUR_MS: u64 = 3_600_000;

pub fn parse_time_at_soc(bytes: &[u8]) -> Option<Vec<u32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    Some(bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod imp {
    use super::{BatteryHealth, BatterySample, BATTERY_SERVICE_CLASS};
    use crate::host_probe::iokit;
    use std::ffi::c_void;

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> *const c_void;
        fn IOPSCopyPowerSourcesList(blob: *const c_void) -> *const c_void;
        fn IOPSGetPowerSourceDescription(blob: *const c_void, ps: *const c_void) -> *const c_void;
    }

    /// Published only by an internal battery, which is what [`with_internal_power_source`] selects on.
    const K_HEALTH: &str = "BatteryHealth";
    /// (#2821) The authoritative condition key: see [`BatteryHealth::health_condition`].
    const K_HEALTH_CONDITION: &str = "BatteryHealthCondition";
    const K_CURRENT_CAPACITY: &str = "Current Capacity";
    const K_MAX_CAPACITY: &str = "Max Capacity";
    const K_IS_CHARGING: &str = "Is Charging";
    const K_IS_CHARGED: &str = "Is Charged";
    const K_CURRENT: &str = "Current";
    const K_POWER_SOURCE_STATE: &str = "Power Source State";
    const K_TIME_TO_EMPTY: &str = "Time to Empty";
    /// Compared verbatim; an unrecognized future value reads as not on AC.
    const V_AC_POWER: &str = "AC Power";

    /// UPSs and accessories are listed too; callers recognize the internal battery by its `BatteryHealth` key.
    fn with_internal_power_source<T>(
        mut f: impl FnMut(iokit::CFDictionaryRef) -> Option<T>,
    ) -> Option<T> {
        // SAFETY: `blob`/`list` are owned CF objects released on every exit
        // path; `IOPSGetPowerSourceDescription` returns a BORROWED
        // dictionary valid while `blob` lives, so it is only read before
        // either release. Every accessor type-checks before dereferencing.
        unsafe {
            let blob = IOPSCopyPowerSourcesInfo();
            if blob.is_null() {
                return None;
            }
            let list = IOPSCopyPowerSourcesList(blob);
            if list.is_null() {
                iokit::release(blob);
                return None;
            }
            let mut found = None;
            for i in 0..iokit::array_count(list) {
                let ps = iokit::array_at(list, i);
                if ps.is_null() {
                    continue;
                }
                let desc = IOPSGetPowerSourceDescription(blob, ps);
                if desc.is_null() || iokit::dict_string(desc, K_HEALTH).is_none() {
                    continue;
                }
                found = f(desc);
                if found.is_some() {
                    break;
                }
            }
            iokit::release(list);
            iokit::release(blob);
            found
        }
    }

    /// `None` with no battery, or with no usable capacity pair.
    pub fn sample() -> Option<BatterySample> {
        with_internal_power_source(|desc| {
            // SAFETY: `desc` is a live CFDictionary for the duration of the
            // callback, and every accessor type-checks before dereferencing.
            unsafe {
                let charge_pct = super::charge_pct_from(
                    iokit::dict_i64(desc, K_CURRENT_CAPACITY),
                    iokit::dict_i64(desc, K_MAX_CAPACITY),
                )?;
                let on_ac = iokit::dict_string(desc, K_POWER_SOURCE_STATE)
                    .map(|s| s == V_AC_POWER)
                    .unwrap_or(false);
                let charging = iokit::dict_bool(desc, K_IS_CHARGING).unwrap_or(false);
                Some(BatterySample {
                    charge_pct,
                    on_ac,
                    charging,
                    state: super::charge_state_from(
                        on_ac,
                        charging,
                        iokit::dict_bool(desc, K_IS_CHARGED),
                        iokit::dict_i64(desc, K_CURRENT),
                    ),
                    // IOPS reports `-1` while settling where `AppleSmartBattery` reports 65535; `minutes_to_empty_from` rejects both.
                    minutes_to_empty: super::minutes_to_empty_from(
                        iokit::dict_i64(desc, K_TIME_TO_EMPTY),
                        on_ac,
                        charging,
                    ),
                })
            }
        })
    }

    fn reported_condition() -> Option<String> {
        // SAFETY: see `with_internal_power_source` — `desc` is live for the
        // callback and `dict_string` type-checks.
        with_internal_power_source(|desc| unsafe { iokit::dict_string(desc, K_HEALTH) })
    }

    /// (#2821) `Some("")` is a definite answer, distinct from `None`.
    fn reported_health_condition() -> Option<String> {
        // SAFETY: see `with_internal_power_source` — `desc` is live for the
        // callback and `dict_string` type-checks.
        with_internal_power_source(|desc| unsafe { iokit::dict_string(desc, K_HEALTH_CONDITION) })
    }

    /// Pays for the ~4 ms `AppleSmartBattery` walk, once an hour: cycle count and the raw counters exist nowhere else.
    /// Why: #2731.
    pub fn health() -> Option<BatteryHealth> {
        let mut out: Option<BatteryHealth> = None;
        iokit::for_each_service(BATTERY_SERVICE_CLASS, |props| {
            if out.is_some() {
                return;
            }
            // SAFETY: `props` is a live CFDictionary for the duration of the
            // callback (`for_each_service` releases it after we return), and
            // every accessor type-checks before dereferencing.
            unsafe {
                let lifetime = iokit::dict_dict(props, "BatteryData")
                    .and_then(|bd| iokit::dict_dict(bd, "LifetimeData"));
                out = Some(BatteryHealth {
                    cycle_count: iokit::dict_i64(props, "CycleCount").filter(|n| *n >= 0).map(|n| n as u64),
                    design_capacity_mah: iokit::dict_i64(props, "DesignCapacity")
                        .filter(|n| *n > 0)
                        .map(|n| n as u64),
                    raw_max_capacity_mah: iokit::dict_i64(props, "AppleRawMaxCapacity")
                        .filter(|n| *n > 0)
                        .map(|n| n as u64),
                    nominal_charge_capacity_mah: iokit::dict_i64(props, "NominalChargeCapacity")
                        .filter(|n| *n > 0)
                        .map(|n| n as u64),
                    condition: None,
                    health_condition: None,
                    // (#2821) Read straight, no `>= 0` filter: a negative value here is a fact to keep.
                    permanent_failure_status: iokit::dict_i64(props, "PermanentFailureStatus"),
                    temperature_c: iokit::dict_i64(props, "Temperature").map(|n| n as f64 / 100.0),
                    time_at_soc_ms: lifetime
                        .and_then(|ld| iokit::dict_bytes(ld, "TimeAtHighSoc"))
                        .and_then(|b| super::parse_time_at_soc(&b))
                        .map(|hours| hours.into_iter().map(|h| u64::from(h) * super::HOUR_MS).collect()),
                    total_operating_ms: lifetime
                        .and_then(|ld| iokit::dict_i64(ld, "TotalOperatingTime"))
                        .filter(|n| *n >= 0)
                        .map(|hours| hours as u64 * super::HOUR_MS),
                });
            }
        });
        let mut h = out?;
        h.condition = reported_condition();
        h.health_condition = reported_health_condition();
        (!h.is_empty()).then_some(h)
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use imp::{health, sample};

/// Off Apple Silicon macOS the charge facts come from `darkmux_platform`, with the same [`charge_state_from`] rules.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub fn sample() -> Option<BatterySample> {
    darkmux_platform::current().battery().map(sample_from_reading)
}

/// Unused in a macOS build (its IOKit probe builds samples directly), hence the allow.
#[allow(dead_code)]
fn sample_from_reading(r: darkmux_platform::BatteryReading) -> BatterySample {
    BatterySample {
        charge_pct: r.charge_pct,
        on_ac: r.on_ac,
        charging: r.charging,
        state: charge_state_from(r.on_ac, r.charging, r.fully_charged, r.current_ma),
        minutes_to_empty: r.minutes_to_empty,
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub fn health() -> Option<BatteryHealth> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_platform_battery_reading_takes_the_macs_charge_state_rules() {
        let r = |on_ac, charging, fully_charged, current_ma| darkmux_platform::BatteryReading {
            charge_pct: 80,
            on_ac,
            charging,
            fully_charged,
            current_ma,
            minutes_to_empty: None,
        };
        assert_eq!(sample_from_reading(r(true, false, Some(true), Some(0))).state, ChargeState::Full);
        assert_eq!(sample_from_reading(r(true, false, Some(false), Some(0))).state, ChargeState::Held);
        assert_eq!(sample_from_reading(r(true, true, Some(false), Some(900))).state, ChargeState::Charging);
        assert_eq!(sample_from_reading(r(false, false, Some(false), Some(-900))).state, ChargeState::Discharging);
        assert_eq!(sample_from_reading(r(true, false, Some(false), Some(0))).charge_pct, 80);
    }

    #[test]
    fn charge_state_table() {
        use ChargeState::*;
        // (on_ac, charging, fully_charged, current_ma, expected)
        type Row = (bool, bool, Option<bool>, Option<i64>, ChargeState);
        let table: [Row; 10] = [
            (true, false, Some(false), Some(0), Held),
            (true, false, Some(false), Some(-10), Held),
            (true, true, Some(false), Some(1500), Charging),
            (false, false, Some(false), Some(-900), Discharging),
            (true, false, Some(true), Some(0), Full),
            (true, false, None, Some(0), Unknown),
            (true, false, Some(false), None, Unknown),
            (true, false, Some(false), Some(-800), Unknown),
            (true, false, Some(false), Some(11), Unknown),
            (true, false, None, None, Unknown),
        ];
        for (ac, ch, full, ma, want) in table {
            assert_eq!(charge_state_from(ac, ch, full, ma), want, "ac={ac} charging={ch} full={full:?} ma={ma:?}");
        }
    }

    #[test]
    fn charge_percent_is_the_ratio_so_it_works_on_both_architectures() {
        assert_eq!(charge_pct_from(Some(100), Some(100)), Some(100));
        assert_eq!(charge_pct_from(Some(42), Some(100)), Some(42));
        assert_eq!(charge_pct_from(Some(2824), Some(5648)), Some(50));
    }

    #[test]
    fn charge_percent_is_absent_rather_than_a_division_by_nothing() {
        assert_eq!(charge_pct_from(Some(50), None), None, "no denominator, no percent");
        assert_eq!(charge_pct_from(None, Some(100)), None);
        assert_eq!(charge_pct_from(Some(50), Some(0)), None, "must not divide by zero");
        assert_eq!(charge_pct_from(Some(-1), Some(100)), None);
    }

    #[test]
    fn charge_percent_clamps_a_gauge_reading_past_its_own_max() {
        assert_eq!(charge_pct_from(Some(103), Some(100)), Some(100));
    }


    #[test]
    fn condition_word_case_healthy_empty_condition_reads_normal() {
        let h = BatteryHealth {
            health_condition: Some(String::new()),
            permanent_failure_status: Some(0),
            condition: Some("Check Battery".to_string()),
            ..Default::default()
        };
        assert_eq!(h.condition_word().as_deref(), Some("Normal"), "must not trust the stale raw condition word");
    }

    #[test]
    fn condition_word_case_service_recommended_string_passes_through_verbatim() {
        let h = BatteryHealth {
            health_condition: Some("Service Recommended".to_string()),
            permanent_failure_status: Some(0),
            ..Default::default()
        };
        assert_eq!(h.condition_word().as_deref(), Some("Service Recommended"));
    }

    #[test]
    fn condition_word_case_permanent_failure_overrides_to_service_battery() {
        let h = BatteryHealth {
            health_condition: Some("Permanent Battery Failure".to_string()),
            permanent_failure_status: Some(3),
            ..Default::default()
        };
        assert_eq!(h.condition_word().as_deref(), Some("Service Battery"));
    }

    #[test]
    fn condition_word_case_permanent_failure_overrides_even_with_empty_health_condition() {
        let h = BatteryHealth {
            health_condition: Some(String::new()),
            permanent_failure_status: Some(1),
            ..Default::default()
        };
        assert_eq!(h.condition_word().as_deref(), Some("Service Battery"));
    }

    #[test]
    fn condition_word_case_sources_absent_is_none_not_normal() {
        let h = BatteryHealth {
            health_condition: None,
            permanent_failure_status: None,
            condition: Some("Good".to_string()),
            ..Default::default()
        };
        assert_eq!(
            h.condition_word(),
            None,
            "no computed verdict without the signal it is derived from — never silently \"Normal\""
        );
    }

    #[test]
    fn condition_word_permanent_failure_status_alone_never_certifies_normal() {
        let h = BatteryHealth { health_condition: None, permanent_failure_status: Some(0), ..Default::default() };
        assert_eq!(h.condition_word(), None);
    }

    #[test]
    fn time_to_empty_is_absent_on_ac_and_while_charging() {
        assert_eq!(minutes_to_empty_from(Some(180), true, false), None, "on AC there is no discharge to estimate");
        assert_eq!(minutes_to_empty_from(Some(180), false, true), None, "charging is not emptying");
        assert_eq!(minutes_to_empty_from(Some(180), false, false), Some(180));
    }

    #[test]
    fn time_to_empty_reads_absent_not_zero_for_every_no_estimate_case() {
        assert_eq!(
            minutes_to_empty_from(Some(TIME_ESTIMATE_UNAVAILABLE), false, false),
            None,
            "the 65535 sentinel must read absent"
        );
        assert_eq!(minutes_to_empty_from(Some(70000), false, false), None, "anything past the sentinel too");
        assert_eq!(minutes_to_empty_from(Some(0), false, false), None, "the settling-window zero must read absent");
        assert_eq!(minutes_to_empty_from(None, false, false), None);
    }

    #[test]
    fn both_capacity_readings_are_recorded_and_differ_on_the_reference_machine() {
        let h = BatteryHealth {
            design_capacity_mah: Some(6249),
            raw_max_capacity_mah: Some(5648),
            nominal_charge_capacity_mah: Some(5800),
            ..Default::default()
        };
        assert_eq!(h.raw_capacity_pct(), Some(90.4));
        assert_eq!(h.nominal_capacity_pct(), Some(92.8));
        assert_ne!(
            h.raw_capacity_pct(),
            h.nominal_capacity_pct(),
            "the two readings differ materially — recording only one would pick a side"
        );
    }

    #[test]
    fn a_capacity_reading_with_no_denominator_is_absent() {
        let h = BatteryHealth { raw_max_capacity_mah: Some(5648), ..Default::default() };
        assert_eq!(h.raw_capacity_pct(), None);
        let zero = BatteryHealth {
            raw_max_capacity_mah: Some(5648),
            design_capacity_mah: Some(0),
            ..Default::default()
        };
        assert_eq!(zero.raw_capacity_pct(), None, "must not divide by zero");
    }

    #[test]
    fn time_at_soc_parses_the_reference_machines_blob_to_hours() {
        // Captured from `ioreg -r -c AppleSmartBattery`; four 56-character rows, so a mangled paste is visible.
        let hex = concat!(
            "000000000e0000005407000059020000000000000000000000000000",
            "000000000d0000000900000002000000000000000000000000000000",
            "00000000470000002300000002000000000000000000000000000000",
            "00000000d706000073020000b4000000000000000000000000000000",
        );
        assert_eq!(hex.len(), 224, "112 bytes = 28 u32 counters; a short literal is a bad paste");
        let bytes: Vec<u8> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("valid hex"))
            .collect();
        let buckets = parse_time_at_soc(&bytes).expect("a whole number of u32s");
        assert_eq!(buckets.len(), 28);
        let total: u64 = buckets.iter().map(|b| *b as u64).sum();
        assert_eq!(total, 5181, "the sum is what gives the buckets their unit");
        let operating_time_hours = 5178u64;
        assert!(
            total.abs_diff(operating_time_hours) < 10,
            "buckets ({total}) must reconcile with TotalOperatingTime ({operating_time_hours}) — \
             if this drifts, the hours claim in the module doc is no longer grounded"
        );
    }

    #[test]
    fn an_unrecognized_blob_shape_is_absent_rather_than_a_parsed_prefix() {
        assert_eq!(parse_time_at_soc(&[]), None, "empty is not an array of zero counters");
        assert_eq!(parse_time_at_soc(&[1, 2, 3]), None, "not a whole number of u32s");
        assert_eq!(parse_time_at_soc(&[1, 2, 3, 4, 5]), None);
        assert_eq!(parse_time_at_soc(&[1, 0, 0, 0]), Some(vec![1]));
    }

    #[test]
    fn an_all_absent_health_reading_is_empty_and_not_worth_recording() {
        assert!(BatteryHealth::default().is_empty());
        assert!(!BatteryHealth { cycle_count: Some(26), ..Default::default() }.is_empty());
    }

    #[test]
    fn the_health_poll_cadence_is_hourly() {
        // A recorded knob (#2705): it rides into the emitted payload.
        assert_eq!(HEALTH_POLL_INTERVAL_MS, 3_600_000);
    }

    /// Skips on a machine with no battery (CI's macOS runners are VMs); asserts ranges only.
    #[test]
    fn the_live_charge_reading_is_internally_consistent() {
        let Some(b) = sample() else { return };
        assert!(b.charge_pct <= 100, "charge must be a percent: {b:?}");
        if let Some(mins) = b.minutes_to_empty {
            assert!(mins > 0, "an estimate of zero must have read as absent instead: {b:?}");
            assert!((mins as i64) < TIME_ESTIMATE_UNAVAILABLE, "the sentinel must have read as absent: {b:?}");
            assert!(!b.on_ac && !b.charging, "a time-to-EMPTY estimate on AC is a contradiction: {b:?}");
        }
    }

    #[test]
    fn the_live_health_reading_carries_both_capacity_ratios_and_a_condition() {
        let Some(h) = health() else { return };
        assert!(!h.is_empty(), "a health reading that resolved must not be all-absent");
        if let Some(pct) = h.raw_capacity_pct() {
            assert!(pct > 0.0 && pct <= 120.0, "raw capacity ratio out of any plausible range: {h:?}");
        }
        if let Some(pct) = h.nominal_capacity_pct() {
            assert!(pct > 0.0 && pct <= 120.0, "nominal capacity ratio out of any plausible range: {h:?}");
        }
        if let Some(c) = &h.cycle_count {
            assert!(*c < 100_000, "cycle count out of any plausible range: {c}");
        }
        if let Some(t) = h.temperature_c {
            assert!(
                (-20.0..=80.0).contains(&t),
                "battery temperature {t}C is outside any plausible range — the hundredths-of-a-degree \
                 conversion is the thing to check"
            );
        }
        if let Some(buckets) = &h.time_at_soc_ms {
            let total: u64 = buckets.iter().sum();
            if let Some(op) = h.total_operating_ms {
                assert!(
                    total.abs_diff(op) < op / 4 + 24 * HOUR_MS,
                    "the TimeAtHighSoc buckets ({total}) must reconcile with TotalOperatingTime \
                     ({op}) — that reconciliation is the ONLY grounding for the claim that these \
                     counters are in hours, so if it stops holding the doc is wrong, not the test"
                );
            }
        }
    }

    /// Skips on a machine with no battery.
    #[test]
    fn battery_probe_cost_is_negligible() {
        if sample().is_none() {
            return;
        }
        let start = std::time::Instant::now();
        for _ in 0..10 {
            let _ = sample();
        }
        let per_sample_ms = start.elapsed().as_secs_f64() * 1000.0 / 10.0;
        eprintln!("battery charge sample: {per_sample_ms:.3} ms (mean of 10)");
        assert!(
            per_sample_ms < 50.0,
            "one charge sample took {per_sample_ms:.2} ms — the in-process read this module \
             exists to provide should be ~1 ms; a regression here means it stopped being one \
             registry walk"
        );
    }
}
