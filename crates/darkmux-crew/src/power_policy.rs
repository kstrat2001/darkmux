//! (#2706) The battery-charge policy: refuse to start below the operator's floor, pause a run in flight that crosses
//! it. A machine with no battery is never gated: `None` returns the inert answer before any config read.

use crate::host_probe::BatterySample;
use std::path::Path;

pub const FLOOR_FIELD: &str = "power.min_battery_pct";
pub const START_POLICY_FIELD: &str = "power.refuse_start_below_min";
pub const INFLIGHT_POLICY_FIELD: &str = "power.pause_running_below_min";

/// Opaque text the runtime echoes back, so a battery pause is honored as a thermal one is.
pub const PACE_REASON: &str = "battery";

/// Resolved once per decision point: the env tier is live per access in `config_access`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerPolicyConfig {
    pub min_battery_pct: u8,
    pub refuse_start_below_min: bool,
    pub pause_running_below_min: bool,
}

impl PowerPolicyConfig {
    pub fn from_env() -> Self {
        Self {
            min_battery_pct: darkmux_types::config_access::power_min_battery_pct(),
            refuse_start_below_min: darkmux_types::config_access::power_refuse_start_below_min(),
            pause_running_below_min: darkmux_types::config_access::power_pause_running_below_min(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerRefusal {
    pub observed_pct: u8,
    pub floor_pct: u8,
    pub policy_field: &'static str,
}

impl PowerRefusal {
    /// Names the observation, the floor, both config fields and `--force`; carries no advice. Why: #2706.
    pub fn message(&self) -> String {
        format!(
            "refusing to start: battery is at {}% and {FLOOR_FIELD} is {}%. This machine's own \
             config asked for this ({} = true). To start anyway: `darkmux config set {} false`, \
             lower `darkmux config set {FLOOR_FIELD} <pct>`, or pass `--force` to this launch.",
            self.observed_pct, self.floor_pct, self.policy_field, self.policy_field
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartDecision {
    Proceed,
    Refuse(PowerRefusal),
}

/// `charge < floor`: a charge exactly at the floor starts.
pub fn start_decision(battery: Option<&BatterySample>, cfg: &PowerPolicyConfig) -> StartDecision {
    let Some(b) = battery else {
        return StartDecision::Proceed;
    };
    if !cfg.refuse_start_below_min {
        return StartDecision::Proceed;
    }
    if b.charge_pct >= cfg.min_battery_pct {
        return StartDecision::Proceed;
    }
    StartDecision::Refuse(PowerRefusal {
        observed_pct: b.charge_pct,
        floor_pct: cfg.min_battery_pct,
        policy_field: START_POLICY_FIELD,
    })
}

/// The heartbeat re-stamp is not an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatteryEvent {
    Paused { charge_pct: u8, floor_pct: u8 },
    Resumed { charge_pct: u8, floor_pct: u8 },
    /// Emitted at most once per governor; the run continues.
    PauseUnsupported { charge_pct: u8, floor_pct: u8 },
    /// Once per failure episode, so a probe that never comes back is reported (#3074).
    ProbeFailing { held_pct: u8 },
    /// (#3074) A hold built on a charge nobody can read is released at the blind ceiling.
    ProbeCeiling { held_pct: u8 },
}

impl BatteryEvent {
    /// `None` for [`Self::PauseUnsupported`], which has its own record; the blind probe events are `Warn` (#3074).
    pub fn rest_decision(&self) -> Option<(darkmux_flow::Level, String, bool)> {
        use darkmux_flow::Level::{Info, Warn};
        match *self {
            Self::Paused { charge_pct, floor_pct } => Some((Info, format!("{charge_pct}% (floor {floor_pct}%)"), true)),
            Self::Resumed { charge_pct, floor_pct } => Some((Info, format!("{charge_pct}% (floor {floor_pct}%)"), false)),
            Self::ProbeFailing { held_pct } => Some((Warn, format!("battery probe failing; holding at {held_pct}%"), true)),
            Self::ProbeCeiling { held_pct } => {
                Some((Warn, format!("battery probe failing at the pause ceiling; releasing the hold at {held_pct}%"), false))
            }
            Self::PauseUnsupported { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Paused,
}

/// Defers to an actual thermal pause (`is_pausing`, never `is_pacing`: a duty cycle is not a pause) and re-asserts the
/// tick after. A release follows `pace_file`'s rule. Why: #2774, #3638.
pub struct BatteryGovernor {
    config: PowerPolicyConfig,
    state: State,
    /// Drives only the unconditional re-assert after thermal takes the file; a release reads the others' live state.
    pace_owned: bool,
    pause_supported: bool,
    announced_unsupported: bool,
    ms_since_stamp: u64,
    last_known_pct: u8,
    restamp_interval_ms: u64,
    blind_ms: u64,
    /// The runtime's own pause ceiling (`thermal_max_pause_ms`); `0` is unbounded (#3074).
    blind_ceiling_ms: u64,
    probe_failing_reported: bool,
}

impl BatteryGovernor {
    /// A quarter of the runtime's staleness ceiling, `thermal_max_pause_ms()`, which applies to every pause whatever its
    /// reason; a pause that stops re-stamping releases itself. Why: #2114.
    pub fn new(config: PowerPolicyConfig) -> Self {
        Self {
            config,
            state: State::Idle,
            pace_owned: false,
            pause_supported: true,
            announced_unsupported: false,
            ms_since_stamp: 0,
            last_known_pct: 0,
            restamp_interval_ms: (darkmux_types::config_access::thermal_max_pause_ms() / 4).max(1),
            blind_ms: 0,
            blind_ceiling_ms: darkmux_types::config_access::thermal_max_pause_ms(),
            probe_failing_reported: false,
        }
    }

    /// `false` refuses to pause and says so once, rather than park a run that cannot come back.
    #[must_use]
    pub fn pause_supported(mut self, supported: bool) -> Self {
        self.pause_supported = supported;
        self
    }

    /// Test-only: the cadence is injected so a test does not depend on `DARKMUX_THERMAL_MAX_PAUSE_MS` or the operator's config.
    #[cfg(test)]
    pub fn with_restamp_interval_ms(mut self, ms: u64) -> Self {
        self.restamp_interval_ms = ms;
        self
    }

    #[cfg(test)]
    pub fn with_blind_ceiling_ms(mut self, ms: u64) -> Self {
        self.blind_ceiling_ms = ms;
        self
    }

    pub fn is_pacing(&self) -> bool {
        self.state == State::Paused
    }

    /// `battery: None` decides nothing; only a held pause keeps its heartbeat (#3074). `thermal_pausing` is `is_pausing`,
    /// the one condition this governor stands down for.
    pub fn on_sample(
        &mut self,
        battery: Option<&BatterySample>,
        elapsed_ms: u64,
        host_out: &Path,
        thermal_pausing: bool,
    ) -> Option<BatteryEvent> {
        self.on_sample_beside(battery, elapsed_ms, host_out, thermal_pausing, &crate::pace_file::OtherPacing::default())
    }

    /// What the other writers hold apart from a thermal pause; a release writes nothing over the pacer. Why: #3638.
    pub fn on_sample_beside(
        &mut self,
        battery: Option<&BatterySample>,
        elapsed_ms: u64,
        host_out: &Path,
        thermal_pausing: bool,
        others: &crate::pace_file::OtherPacing,
    ) -> Option<BatteryEvent> {
        // A machine with no battery never reaches a config read; an absent reading only keeps a held pause alive (#3074).
        let Some(b) = battery else {
            return self.hold_pause_without_reading(elapsed_ms, host_out, thermal_pausing, others);
        };
        self.blind_ms = 0;
        self.probe_failing_reported = false;
        if !self.config.pause_running_below_min {
            return None;
        }
        self.last_known_pct = b.charge_pct;

        if thermal_pausing {
            self.ms_since_stamp = self.ms_since_stamp.saturating_add(elapsed_ms);
            self.pace_owned = false;
            return None;
        }

        let below = b.charge_pct < self.config.min_battery_pct;
        match self.state {
            State::Idle if below => self.enter_pause(b.charge_pct, host_out),
            State::Idle => None,
            State::Paused if !below => {
                self.state = State::Idle;
                self.release(host_out, others);
                Some(BatteryEvent::Resumed {
                    charge_pct: b.charge_pct,
                    floor_pct: self.config.min_battery_pct,
                })
            }
            State::Paused => {
                // A pause that stops being re-stamped is a pause the runtime releases.
                self.ms_since_stamp = self.ms_since_stamp.saturating_add(elapsed_ms);
                if self.restamp_due() {
                    self.write_pause(host_out);
                }
                None
            }
        }
    }

    fn enter_pause(&mut self, charge_pct: u8, host_out: &Path) -> Option<BatteryEvent> {
        let floor_pct = self.config.min_battery_pct;
        if !self.pause_supported {
            if std::mem::replace(&mut self.announced_unsupported, true) {
                return None;
            }
            return Some(BatteryEvent::PauseUnsupported { charge_pct, floor_pct });
        }
        self.state = State::Paused;
        self.write_pause(host_out);
        Some(BatteryEvent::Paused { charge_pct, floor_pct })
    }

    fn restamp_due(&self) -> bool {
        !self.pace_owned || self.ms_since_stamp >= self.restamp_interval_ms
    }

    /// (#3074) A held pause keeps its heartbeat at the last known charge; only a reading above the floor or the blind ceiling
    /// releases it.
    fn hold_pause_without_reading(
        &mut self,
        elapsed_ms: u64,
        host_out: &Path,
        thermal_pausing: bool,
        others: &crate::pace_file::OtherPacing,
    ) -> Option<BatteryEvent> {
        if self.state != State::Paused {
            return None;
        }
        self.ms_since_stamp = self.ms_since_stamp.saturating_add(elapsed_ms);
        self.blind_ms = self.blind_ms.saturating_add(elapsed_ms);
        let held_pct = self.last_known_pct;
        if self.blind_ceiling_ms != 0 && self.blind_ms >= self.blind_ceiling_ms {
            self.state = State::Idle;
            if !thermal_pausing {
                self.release(host_out, others);
            }
            self.pace_owned = false;
            return Some(BatteryEvent::ProbeCeiling { held_pct });
        }
        if thermal_pausing {
            self.pace_owned = false;
        } else if self.restamp_due() {
            self.write_pause(host_out);
        }
        if std::mem::replace(&mut self.probe_failing_reported, true) {
            return None;
        }
        Some(BatteryEvent::ProbeFailing { held_pct })
    }

    fn release(&mut self, host_out: &Path, others: &crate::pace_file::OtherPacing) {
        crate::pace_file::release(host_out, others, PACE_REASON, &format!("{}%", self.last_known_pct));
        self.ms_since_stamp = 0;
        self.pace_owned = false;
    }

    /// `state` carries the charge reading, which the runtime echoes into its `runtime.rest` events.
    fn write_pause(&mut self, host_out: &Path) {
        crate::pace_file::write(host_out, true, PACE_REASON, &format!("{}%", self.last_known_pct));
        self.ms_since_stamp = 0;
        self.pace_owned = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(floor: u8, refuse_start: bool, pause_running: bool) -> PowerPolicyConfig {
        PowerPolicyConfig {
            min_battery_pct: floor,
            refuse_start_below_min: refuse_start,
            pause_running_below_min: pause_running,
        }
    }

    fn at(pct: u8) -> BatterySample {
        BatterySample { charge_pct: pct, on_ac: false, charging: false, state: crate::host_probe::ChargeState::Discharging, minutes_to_empty: Some(90) }
    }


    #[test]
    fn a_machine_with_no_battery_starts_regardless_of_config() {
        for floor in [0, 1, 50, 99, 100] {
            assert_eq!(
                start_decision(None, &cfg(floor, true, true)),
                StartDecision::Proceed,
                "floor={floor}: a desktop must start regardless of the gate"
            );
        }
    }

    #[test]
    fn a_machine_with_no_battery_never_pauses_regardless_of_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true));
        for _ in 0..5 {
            assert_eq!(g.on_sample(None, 2_000, dir.path(), false), None);
        }
        assert!(!g.is_pacing(), "an absent reading must not move the state machine");
        assert!(
            !crate::pace_file::path(dir.path()).exists(),
            "a machine with no battery must never have a pace file written for it"
        );
    }

    #[test]
    fn a_machine_with_no_battery_is_not_read_as_full_either() {
        let c = cfg(50, true, true);
        assert_eq!(start_decision(None, &c), StartDecision::Proceed);
        assert!(
            matches!(start_decision(Some(&at(49)), &c), StartDecision::Refuse(_)),
            "the gate is live on this config — so `Proceed` for `None` is inertness, not a \
             disabled gate"
        );
    }


    #[test]
    fn charge_exactly_at_the_floor_starts() {
        assert_eq!(
            start_decision(Some(&at(50)), &cfg(50, true, true)),
            StartDecision::Proceed,
            "a MINIMUM of 50 means 50 is acceptable"
        );
    }

    #[test]
    fn one_percent_below_the_floor_refuses() {
        let d = start_decision(Some(&at(49)), &cfg(50, true, true));
        let StartDecision::Refuse(r) = d else { panic!("must refuse: {d:?}") };
        assert_eq!(r.observed_pct, 49);
        assert_eq!(r.floor_pct, 50);
        assert_eq!(r.policy_field, START_POLICY_FIELD);
    }

    #[test]
    fn one_percent_above_the_floor_starts() {
        assert_eq!(start_decision(Some(&at(51)), &cfg(50, true, true)), StartDecision::Proceed);
    }

    #[test]
    fn the_start_policy_off_lets_a_drained_machine_start() {
        assert_eq!(
            start_decision(Some(&at(1)), &cfg(50, false, true)),
            StartDecision::Proceed,
            "refuse_start_below_min=false is the operator's documented way to allow runs under \
             the threshold"
        );
    }

    #[test]
    fn the_two_policies_are_independent() {
        assert!(matches!(start_decision(Some(&at(10)), &cfg(50, true, false)), StartDecision::Refuse(_)));
        assert_eq!(start_decision(Some(&at(10)), &cfg(50, false, true)), StartDecision::Proceed);
    }


    #[test]
    fn the_refusal_names_the_charge_the_floor_and_the_field() {
        let msg = PowerRefusal { observed_pct: 31, floor_pct: 50, policy_field: START_POLICY_FIELD }
            .message();
        assert!(msg.contains("31%"), "the OBSERVATION must be named: {msg}");
        assert!(msg.contains("50%"), "the FLOOR must be named: {msg}");
        assert!(msg.contains(FLOOR_FIELD), "the field carrying the floor must be named: {msg}");
        assert!(msg.contains(START_POLICY_FIELD), "the field that enabled the policy must be named: {msg}");
    }

    #[test]
    fn the_refusal_gives_no_advice_about_the_battery() {
        let msg = PowerRefusal { observed_pct: 31, floor_pct: 50, policy_field: START_POLICY_FIELD }
            .message()
            .to_lowercase();
        for banned in ["unhealthy", "degrad", "plug in", "charge the", "recommend", "should set", "we suggest"] {
            assert!(
                !msg.contains(banned),
                "darkmux reports the numbers and does not advise: {banned:?} in {msg:?}"
            );
        }
    }


    fn pace_json(dir: &Path) -> serde_json::Value {
        let raw = std::fs::read_to_string(crate::pace_file::path(dir)).expect("pace file exists");
        serde_json::from_str(&raw).expect("valid pace JSON")
    }

    #[test]
    fn an_in_flight_run_crossing_the_floor_pauses_when_the_policy_is_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true));
        assert_eq!(g.on_sample(Some(&at(55)), 2_000, dir.path(), false), None, "above the floor: nothing");
        assert!(!crate::pace_file::path(dir.path()).exists(), "no pace file until a pause fires");

        let ev = g.on_sample(Some(&at(49)), 2_000, dir.path(), false);
        assert_eq!(ev, Some(BatteryEvent::Paused { charge_pct: 49, floor_pct: 50 }));
        let v = pace_json(dir.path());
        assert_eq!(v["pause"], true);
        assert_eq!(v["reason"], PACE_REASON);
        assert_eq!(v["state"], "49%", "the artifact says how much charge was left, not just that something paused");
        assert!(g.is_pacing());
    }

    #[test]
    fn an_in_flight_run_crossing_the_floor_does_nothing_when_the_policy_is_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, false));
        for pct in [49, 20, 5, 1] {
            assert_eq!(
                g.on_sample(Some(&at(pct)), 2_000, dir.path(), false),
                None,
                "pause_running_below_min=false lets the run finish"
            );
        }
        assert!(!crate::pace_file::path(dir.path()).exists());
        assert!(!g.is_pacing());
    }

    #[test]
    fn a_paused_run_resumes_when_charge_returns_and_the_pause_is_cleared() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true));
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        assert_eq!(pace_json(dir.path())["pause"], true);

        let ev = g.on_sample(Some(&at(50)), 2_000, dir.path(), false);
        assert_eq!(ev, Some(BatteryEvent::Resumed { charge_pct: 50, floor_pct: 50 }));
        assert_eq!(pace_json(dir.path())["pause"], false, "the hold must actually be released");
        assert!(!g.is_pacing());
    }

    #[test]
    fn a_held_pause_keeps_being_restamped_or_the_runtime_releases_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true)).with_restamp_interval_ms(10_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        let first = pace_json(dir.path())["written_at_ms"].as_u64().expect("stamped");

        for _ in 0..4 {
            assert_eq!(g.on_sample(Some(&at(40)), 2_000, dir.path(), false), None, "holding is not an event");
        }
        assert_eq!(
            pace_json(dir.path())["written_at_ms"].as_u64(),
            Some(first),
            "no re-stamp before the interval comes due"
        );

        std::thread::sleep(std::time::Duration::from_millis(2));
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        let restamped = pace_json(dir.path())["written_at_ms"].as_u64().expect("stamped");
        assert!(restamped >= first, "the stamp must advance, not go backwards");
        assert_eq!(pace_json(dir.path())["pause"], true, "a re-stamp holds the pause, it does not flip it");
    }

    #[test]
    fn a_run_type_that_cannot_resume_refuses_to_pause_and_says_so_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true)).pause_supported(false);
        assert_eq!(
            g.on_sample(Some(&at(40)), 2_000, dir.path(), false),
            Some(BatteryEvent::PauseUnsupported { charge_pct: 40, floor_pct: 50 })
        );
        assert!(
            !crate::pace_file::path(dir.path()).exists(),
            "it must not park a run in a state it cannot leave"
        );
        assert!(!g.is_pacing());
        for _ in 0..3 {
            assert_eq!(
                g.on_sample(Some(&at(35)), 2_000, dir.path(), false),
                None,
                "said once — repeating it every tick is noise on a stream this feature keeps quiet"
            );
        }
    }


    #[test]
    fn the_battery_governor_stands_down_while_thermal_holds_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true));
        assert_eq!(
            g.on_sample(Some(&at(40)), 2_000, dir.path(), true),
            None,
            "thermal is the more severe condition and owns the file"
        );
        assert!(
            !crate::pace_file::path(dir.path()).exists(),
            "the battery governor must not write while thermal holds a real pause"
        );
    }

    #[test]
    fn the_battery_governor_reasserts_on_the_first_tick_after_thermal_lets_go() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true)).with_restamp_interval_ms(u64::MAX);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        assert_eq!(pace_json(dir.path())["reason"], PACE_REASON);

        g.on_sample(Some(&at(40)), 2_000, dir.path(), true);
        crate::pace_file::write(dir.path(), false, "thermal", "nominal");
        assert_eq!(pace_json(dir.path())["pause"], false);

        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        let v = pace_json(dir.path());
        assert_eq!(v["pause"], true, "still below the floor — the battery hold must come back");
        assert_eq!(v["reason"], PACE_REASON);
    }

    #[test]
    fn a_battery_resume_never_clears_a_live_thermal_pause() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true));
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        crate::pace_file::write(dir.path(), true, "thermal-critical", "critical");
        assert_eq!(g.on_sample(Some(&at(90)), 2_000, dir.path(), true), None);
        let v = pace_json(dir.path());
        assert_eq!(v["pause"], true, "a battery recovery must not release a thermal hold");
        assert_eq!(v["reason"], "thermal-critical");
    }

    #[test]
    fn a_battery_resume_writes_the_release_a_yielding_thermal_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true));
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), true);
        crate::pace_file::write(dir.path(), true, "thermal", "serious");
        let duty = crate::pace_file::OtherPacing { pausing: false, duty_cycle: Some((15_000, "fair".into())) };
        let ev = g.on_sample_beside(Some(&at(90)), 2_000, dir.path(), false, &duty);
        assert!(matches!(ev, Some(BatteryEvent::Resumed { .. })), "{ev:?}");
        let v = pace_json(dir.path());
        assert_eq!(
            (v["pause"].as_bool(), v["reason"].as_str(), v["turn_delay_ms"].as_u64()),
            (Some(false), Some(crate::pace_file::THERMAL_DUTY_REASON), Some(15_000)),
            "the release lets the run go AND restores the duty cycle in force: {v}"
        );
    }

    #[test]
    fn a_battery_resume_never_clears_the_budget_pacers_live_pause() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true));
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        let pacer = crate::pace_file::OtherPacing { pausing: true, duty_cycle: None };
        let ev = g.on_sample_beside(Some(&at(90)), 2_000, dir.path(), false, &pacer);
        assert!(matches!(ev, Some(BatteryEvent::Resumed { .. })), "{ev:?}");
        assert_eq!(pace_json(dir.path())["pause"], true, "the pacer still holds the run");
    }

    #[test]
    fn the_ceiling_release_restores_the_duty_cycle_and_spares_the_pacer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true)).with_restamp_interval_ms(1).with_blind_ceiling_ms(2_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        let pacer = crate::pace_file::OtherPacing { pausing: true, duty_cycle: None };
        assert_eq!(g.on_sample_beside(None, 2_000, dir.path(), false, &pacer), Some(BatteryEvent::ProbeCeiling { held_pct: 40 }));
        assert_eq!(pace_json(dir.path())["pause"], true, "the pacer still holds the run");

        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true)).with_restamp_interval_ms(1).with_blind_ceiling_ms(2_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        let duty = crate::pace_file::OtherPacing { pausing: false, duty_cycle: Some((15_000, "fair".into())) };
        assert_eq!(g.on_sample_beside(None, 2_000, dir.path(), false, &duty), Some(BatteryEvent::ProbeCeiling { held_pct: 40 }));
        let v = pace_json(dir.path());
        assert_eq!((v["pause"].as_bool(), v["turn_delay_ms"].as_u64()), (Some(false), Some(15_000)), "{v}");
    }

    #[test]
    fn an_absent_reading_mid_pause_is_not_evidence_the_charge_recovered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true));
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        assert!(g.is_pacing());
        assert_eq!(
            g.on_sample(None, 2_000, dir.path(), false),
            Some(BatteryEvent::ProbeFailing { held_pct: 40 }),
            "a held pause on a failed probe is reported, not decided"
        );
        assert!(g.is_pacing(), "a probe that failed this tick must not resume the run");
        assert_eq!(pace_json(dir.path())["pause"], true);
    }

    #[test]
    fn a_failing_probe_keeps_restamping_a_held_pause_at_the_last_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true)).with_restamp_interval_ms(10_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        let first = pace_json(dir.path())["written_at_ms"].as_u64().expect("stamped");

        for _ in 0..4 {
            g.on_sample(None, 2_000, dir.path(), false);
        }
        assert_eq!(pace_json(dir.path())["written_at_ms"].as_u64(), Some(first), "not due yet");

        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(g.on_sample(None, 2_000, dir.path(), false), None, "past the one report, holding is quiet");
        let after = pace_json(dir.path());
        assert!(after["written_at_ms"].as_u64().expect("stamped") > first, "the failed probe still re-stamps");
        assert_eq!(after["pause"], true);
        assert_eq!(after["state"], "40%", "the last reading is held");
        assert!(g.is_pacing());
    }

    #[test]
    fn a_failing_probe_while_idle_writes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true)).with_restamp_interval_ms(1);
        g.on_sample(Some(&at(80)), 2_000, dir.path(), false);
        assert_eq!(g.on_sample(None, 2_000, dir.path(), false), None);
        assert!(!crate::pace_file::path(dir.path()).exists());
    }

    #[test]
    fn a_failing_probe_does_not_take_the_file_back_from_thermal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true)).with_restamp_interval_ms(1);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        crate::pace_file::write(dir.path(), true, "thermal", "hot");
        assert_eq!(g.on_sample(None, 2_000, dir.path(), true), Some(BatteryEvent::ProbeFailing { held_pct: 40 }));
        assert_eq!(pace_json(dir.path())["reason"], "thermal", "thermal's hold stays untouched");
    }

    #[test]
    fn a_failing_probe_warns_once_per_episode_naming_the_held_charge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true))
            .with_restamp_interval_ms(10_000)
            .with_blind_ceiling_ms(1_000_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        assert_eq!(
            g.on_sample(None, 2_000, dir.path(), false),
            Some(BatteryEvent::ProbeFailing { held_pct: 40 }),
            "the first blind tick reports"
        );
        for _ in 0..3 {
            assert_eq!(g.on_sample(None, 2_000, dir.path(), false), None, "the rest of the episode is quiet");
        }
        assert_eq!(g.on_sample(Some(&at(41)), 2_000, dir.path(), false), None);
        assert_eq!(
            g.on_sample(None, 2_000, dir.path(), false),
            Some(BatteryEvent::ProbeFailing { held_pct: 41 })
        );
    }

    #[test]
    fn a_probe_that_never_recovers_releases_the_pause_at_the_ceiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true))
            .with_restamp_interval_ms(2_500)
            .with_blind_ceiling_ms(10_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        for tick in 1..=4 {
            let ev = g.on_sample(None, 2_000, dir.path(), false);
            assert!(!matches!(ev, Some(BatteryEvent::ProbeCeiling { .. })), "tick {tick}: 8s is under the ceiling");
        }
        assert!(g.is_pacing());
        assert_eq!(
            g.on_sample(None, 2_000, dir.path(), false),
            Some(BatteryEvent::ProbeCeiling { held_pct: 40 }),
            "10s of blindness reaches the ceiling"
        );
        assert!(!g.is_pacing(), "the hold is released");
        assert_eq!(pace_json(dir.path())["pause"], false);
        assert_eq!(g.on_sample(None, 2_000, dir.path(), false), None, "released means quiet, not re-held");
        assert!(!g.is_pacing());
    }

    #[test]
    fn a_zero_ceiling_never_releases_a_blind_hold() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true))
            .with_restamp_interval_ms(2_500)
            .with_blind_ceiling_ms(0);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        for _ in 0..1_000 {
            let ev = g.on_sample(None, 2_000, dir.path(), false);
            assert!(!matches!(ev, Some(BatteryEvent::ProbeCeiling { .. })));
        }
        assert!(g.is_pacing());
    }

    #[test]
    fn a_reading_restarts_the_blind_clock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true))
            .with_restamp_interval_ms(2_500)
            .with_blind_ceiling_ms(10_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        for _ in 0..4 {
            g.on_sample(None, 2_000, dir.path(), false);
        }
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        for _ in 0..4 {
            g.on_sample(None, 2_000, dir.path(), false);
        }
        assert!(g.is_pacing(), "8s blind after a reading is under the ceiling");
    }

    #[test]
    fn the_ceiling_does_not_clear_a_pause_thermal_holds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true))
            .with_restamp_interval_ms(1)
            .with_blind_ceiling_ms(4_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        crate::pace_file::write(dir.path(), true, "thermal", "hot");
        g.on_sample(None, 2_000, dir.path(), true);
        assert_eq!(g.on_sample(None, 2_000, dir.path(), true), Some(BatteryEvent::ProbeCeiling { held_pct: 40 }));
        assert_eq!(pace_json(dir.path())["reason"], "thermal");
        assert_eq!(pace_json(dir.path())["pause"], true);
    }

    #[test]
    fn the_ceiling_reached_as_thermal_takes_over_leaves_thermals_hold() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut g = BatteryGovernor::new(cfg(50, true, true))
            .with_restamp_interval_ms(1)
            .with_blind_ceiling_ms(2_000);
        g.on_sample(Some(&at(40)), 2_000, dir.path(), false);
        crate::pace_file::write(dir.path(), true, "thermal", "hot");
        assert_eq!(g.on_sample(None, 2_000, dir.path(), true), Some(BatteryEvent::ProbeCeiling { held_pct: 40 }));
        assert!(!g.is_pacing());
        assert_eq!(pace_json(dir.path())["reason"], "thermal");
        assert_eq!(pace_json(dir.path())["pause"], true, "thermal's hold must survive the battery release");
    }

    #[test]
    fn the_blind_ceiling_is_derived_from_the_runtime_max_pause() {
        let g = BatteryGovernor::new(cfg(50, true, true));
        assert_eq!(g.blind_ceiling_ms, darkmux_types::config_access::thermal_max_pause_ms());
    }

    #[test]
    fn every_battery_event_but_the_unsupported_one_reports_as_a_rest() {
        let rest = |e: BatteryEvent| e.rest_decision().expect("a rest");
        let (level, state, pause) = rest(BatteryEvent::Paused { charge_pct: 45, floor_pct: 50 });
        assert!(matches!(level, darkmux_flow::Level::Info) && pause, "{state}");
        assert_eq!(state, "45% (floor 50%)");
        let (level, state, pause) = rest(BatteryEvent::Resumed { charge_pct: 52, floor_pct: 50 });
        assert!(matches!(level, darkmux_flow::Level::Info) && !pause, "{state}");
        assert_eq!(state, "52% (floor 50%)");
        let (level, state, pause) = rest(BatteryEvent::ProbeFailing { held_pct: 40 });
        assert!(matches!(level, darkmux_flow::Level::Warn) && pause);
        assert_eq!(state, "battery probe failing; holding at 40%");
        let (level, state, pause) = rest(BatteryEvent::ProbeCeiling { held_pct: 40 });
        assert!(matches!(level, darkmux_flow::Level::Warn) && !pause);
        assert!(state.contains("40%"), "{state}");
        assert!(BatteryEvent::PauseUnsupported { charge_pct: 5, floor_pct: 50 }.rest_decision().is_none());
    }
}
