//! (#2779) The scenario driver: a scripted source fed through the live `GovernorPair::tick` at the sampler's
//! cadence. It proves the ladder, not the IOKit reading or that the pace file reaches a turn.

use crate::governor_tick::{GovernorPair, TickEvents};
use crate::host_source::{HostReading, HostSource, ScriptedSource};
use crate::power_policy::BatteryEvent;
use crate::thermal_governor::ThermalEvent;
use std::path::{Path, PathBuf};

/// The live dispatch sampler's own cadence (`TELEMETRY_SAMPLE_INTERVAL_MS`).
pub const DEFAULT_TICK_MS: u64 = 2000;

#[derive(Debug)]
pub struct TickRecord {
    pub at_ms: u64,
    pub reading: HostReading,
    pub events: TickEvents,
    pub pacer: Option<crate::budget::PacerEvent>,
    pub pace: Option<serde_json::Value>,
}

type PacerSeat<'a, 'c> =
    (&'a mut crate::budget::BudgetPacer, &'a crate::budget::BudgetCaller<'c>, &'a dyn crate::budget::BudgetEnv);

pub struct ScenarioDriver {
    source: ScriptedSource,
    pair: GovernorPair,
    tick_ms: u64,
    host_out: PathBuf,
    stop_file: Option<PathBuf>,
    at_ms: u64,
    ticks: Vec<TickRecord>,
}

impl ScenarioDriver {
    /// The source may be one a previous driver already advanced (see [`Self::into_source`]).
    pub fn new(source: ScriptedSource, pair: GovernorPair, host_out: &Path) -> Self {
        Self {
            source,
            pair,
            tick_ms: DEFAULT_TICK_MS,
            host_out: host_out.to_path_buf(),
            stop_file: None,
            at_ms: 0,
            ticks: Vec::new(),
        }
    }

    pub fn with_stop_file(mut self, path: &Path) -> Self {
        self.stop_file = Some(path.to_path_buf());
        self
    }

    pub fn with_tick_ms(mut self, tick_ms: u64) -> Self {
        assert!(tick_ms > 0, "a zero tick would never advance the scenario");
        self.tick_ms = tick_ms;
        self
    }

    /// Hands the advanced source back so a second dispatch's governor continues against the same machine: that is
    /// what makes the mission-scoped ratchet testable.
    pub fn into_source(self) -> ScriptedSource {
        self.source
    }

    pub fn tick(&mut self) -> &TickRecord {
        self.step(None)
    }

    /// In the live sampler's order: both governors, then the pacer. A scenario file carries host readings only,
    /// so `env` drives the pacer's window.
    pub fn tick_beside_pacer(
        &mut self,
        pacer: &mut crate::budget::BudgetPacer,
        caller: &crate::budget::BudgetCaller<'_>,
        env: &dyn crate::budget::BudgetEnv,
    ) -> &TickRecord {
        self.step(Some((pacer, caller, env)))
    }

    fn step(&mut self, pacer: Option<PacerSeat<'_, '_>>) -> &TickRecord {
        self.source.advance(self.tick_ms);
        self.at_ms = self.at_ms.saturating_add(self.tick_ms);
        let reading = self.source.read();
        let budget_pausing = pacer.as_ref().is_some_and(|(p, _, _)| p.is_pausing());
        let events =
            self.pair.tick(&reading, self.tick_ms, &self.host_out, self.stop_file.as_deref(), budget_pausing);
        let pacer = pacer.and_then(|(p, caller, env)| {
            p.on_tick(self.tick_ms, &self.host_out, &self.pair.other_pacing(), caller, env)
        });
        let pace = read_pace(&self.host_out);
        self.ticks.push(TickRecord { at_ms: self.at_ms, reading, events, pacer, pace });
        self.ticks.last().expect("just pushed")
    }

    pub fn run_for(&mut self, ms: u64) -> &mut Self {
        let target = self.at_ms.saturating_add(ms);
        while self.at_ms < target {
            self.tick();
        }
        self
    }

    pub fn run_to_end(&mut self) -> &mut Self {
        let span = self.source.span_ms();
        while self.source.now_ms() < span {
            self.tick();
        }
        self
    }

    pub fn source_now_ms(&self) -> u64 {
        self.source.now_ms()
    }

    pub fn span_ms(&self) -> u64 {
        self.source.span_ms()
    }

    pub fn ticks(&self) -> &[TickRecord] {
        &self.ticks
    }

    pub fn pair(&self) -> &GovernorPair {
        &self.pair
    }

    pub fn pair_mut(&mut self) -> &mut GovernorPair {
        &mut self.pair
    }

    pub fn thermal_events(&self) -> Vec<(u64, ThermalEvent)> {
        self.ticks
            .iter()
            .filter_map(|t| t.events.thermal.clone().map(|e| (t.at_ms, e)))
            .collect()
    }

    pub fn battery_events(&self) -> Vec<(u64, BatteryEvent)> {
        self.ticks
            .iter()
            .filter_map(|t| t.events.battery.clone().map(|e| (t.at_ms, e)))
            .collect()
    }

    pub fn pace(&self) -> Option<&serde_json::Value> {
        self.ticks.last().and_then(|t| t.pace.as_ref())
    }

    // (#2774) The inversions that shipped looked like nothing happened, so the absences are named methods.

    /// Stronger than checking the file at the end: a governor that paced and then cleared leaves `pause: false`.
    pub fn ever_wrote_a_pace_instruction(&self) -> bool {
        self.ticks.iter().any(|t| t.pace.is_some())
    }

    /// A cool machine must leave none: the runtime's reader treats a present file as an instruction.
    pub fn pace_file_exists(&self) -> bool {
        crate::pace_file::path(&self.host_out).exists()
    }

    /// A STOP file stops a whole mission dispatching further units, and nothing removes it.
    pub fn stop_file_written(&self) -> bool {
        self.stop_file.as_ref().is_some_and(|p| p.exists())
    }

    pub fn stop_file_body(&self) -> Option<String> {
        std::fs::read_to_string(self.stop_file.as_ref()?).ok()
    }

    /// Consecutive identical instructions collapse, so a heartbeat re-stamp is not a new entry.
    pub fn pace_instructions(&self) -> Vec<(bool, String, Option<u64>)> {
        let mut out: Vec<(bool, String, Option<u64>)> = Vec::new();
        for t in &self.ticks {
            let Some(p) = t.pace.as_ref() else { continue };
            let entry = (
                p.get("pause").and_then(|v| v.as_bool()).unwrap_or(false),
                p.get("reason").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                p.get("turn_delay_ms").and_then(|v| v.as_u64()),
            );
            if out.last() != Some(&entry) {
                out.push(entry);
            }
        }
        out
    }

    pub fn turn_delays(&self) -> Vec<u64> {
        let mut out: Vec<u64> = Vec::new();
        for (_, _, delay) in self.pace_instructions() {
            if let Some(d) = delay {
                if out.last() != Some(&d) {
                    out.push(d);
                }
            }
        }
        out
    }
}

fn read_pace(host_out: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(crate::pace_file::path(host_out)).ok()?;
    serde_json::from_str(&text).ok()
}

/// (#2779) The shipped scenario library: each file is a defect that actually shipped. Embedded so a
/// scenario cannot be silently deleted out from under an assertion.
pub mod library {
    pub const NOMINAL_THROUGHOUT: &str = include_str!("../scenarios/nominal-throughout.jsonl");
    pub const SUSTAINED_FAIR: &str = include_str!("../scenarios/sustained-fair.jsonl");
    /// Spans a dispatch boundary: the ratchet doubles, never resets, and carries across dispatches.
    pub const SERIOUS_RECOVER_SERIOUS: &str = include_str!("../scenarios/serious-recover-serious.jsonl");
    pub const NTH_SERIOUS_OPERATOR_HOLD: &str =
        include_str!("../scenarios/nth-serious-operator-hold.jsonl");
    pub const ONE_SUSTAINED_SERIOUS: &str = include_str!("../scenarios/one-sustained-serious.jsonl");
    pub const CRITICAL_BREAKER: &str = include_str!("../scenarios/critical-breaker.jsonl");
    /// The battery pause must survive the thermal duty cycle.
    pub const BATTERY_CRITICAL_THEN_FAIR: &str =
        include_str!("../scenarios/battery-critical-then-fair.jsonl");
    /// No governor's release may land on the pacer's pause, and the pacer's release hands back the duty cycle.
    pub const PACER_HOLDS_ACROSS_DUTY_AND_BATTERY: &str =
        include_str!("../scenarios/pacer-holds-across-duty-and-battery.jsonl");
    pub const MIXED_READINGS: &str = include_str!("../scenarios/mixed-readings.jsonl");
    /// A gap in the OS reading is neither recovery nor a new episode.
    pub const READING_GAPS: &str = include_str!("../scenarios/reading-gaps.jsonl");
    pub const FLAPPING_AT_THE_THRESHOLD: &str =
        include_str!("../scenarios/flapping-at-the-threshold.jsonl");
    /// The breaker's second trigger: a sustained CPU speed cap while the thermal state stays `nominal`.
    pub const SPEED_LIMIT_FLOOR: &str = include_str!("../scenarios/speed-limit-floor.jsonl");
    /// Tier 3 hands off to the breaker at `max_pause_ms` rather than resting forever.
    pub const MAX_PAUSE_EXHAUSTED: &str = include_str!("../scenarios/max-pause-exhausted.jsonl");
    pub const NTH_SERIOUS_FROM_IDLE: &str = include_str!("../scenarios/nth-serious-from-idle.jsonl");
    /// A state name this build does not know is breaker-class, never silently `nominal`.
    pub const UNKNOWN_READING_STATE: &str = include_str!("../scenarios/unknown-reading-state.jsonl");
    /// The annotated template an operator copies to author a new scenario (see this directory's `README.md`).
    pub const TEMPLATE_ANNOTATED: &str = include_str!("../scenarios/template-annotated.jsonl");

    pub fn all() -> &'static [(&'static str, &'static str)] {
        &[
            ("nominal-throughout.jsonl", NOMINAL_THROUGHOUT),
            ("sustained-fair.jsonl", SUSTAINED_FAIR),
            ("serious-recover-serious.jsonl", SERIOUS_RECOVER_SERIOUS),
            ("nth-serious-operator-hold.jsonl", NTH_SERIOUS_OPERATOR_HOLD),
            ("one-sustained-serious.jsonl", ONE_SUSTAINED_SERIOUS),
            ("critical-breaker.jsonl", CRITICAL_BREAKER),
            ("battery-critical-then-fair.jsonl", BATTERY_CRITICAL_THEN_FAIR),
            ("pacer-holds-across-duty-and-battery.jsonl", PACER_HOLDS_ACROSS_DUTY_AND_BATTERY),
            ("mixed-readings.jsonl", MIXED_READINGS),
            ("reading-gaps.jsonl", READING_GAPS),
            ("flapping-at-the-threshold.jsonl", FLAPPING_AT_THE_THRESHOLD),
            ("speed-limit-floor.jsonl", SPEED_LIMIT_FLOOR),
            ("max-pause-exhausted.jsonl", MAX_PAUSE_EXHAUSTED),
            ("nth-serious-from-idle.jsonl", NTH_SERIOUS_FROM_IDLE),
            ("unknown-reading-state.jsonl", UNKNOWN_READING_STATE),
            ("template-annotated.jsonl", TEMPLATE_ANNOTATED),
        ]
    }
}

#[cfg(test)]
#[path = "host_scenario_tests.rs"]
mod tests;
