//! (#2779) One test per shipped scenario. Each builds its governor config literally: `from_env()` would pin
//! the developer's shell, and [`the_shipped_defaults_match_config_access`] guards the restatement.

use super::*;
use crate::governor_tick::GovernorPair;
use crate::host_source::{parse_scenario, ScriptedSource};
use crate::power_policy::{BatteryEvent, BatteryGovernor, PowerPolicyConfig};
use crate::thermal_governor::{ThermalEvent, ThermalGovernor, ThermalGovernorConfig};

/// What `config_access`'s `thermal_*` accessors resolve to with no env and no `config.json`, restated literally.
fn shipped_defaults() -> ThermalGovernorConfig {
    ThermalGovernorConfig {
        enabled: true,
        pause_at: "serious".to_string(),
        resume_at: "fair".to_string(),
        resume_hold_ms: 60_000,
        max_pause_ms: 900_000,
        min_cpu_speed_limit_pct: 50,
        speed_limit_hold_samples: 3,
        duty_delay_ms: 15_000,
        ratchet_factor: 2,
        episode_threshold: 2,
        tier4_enabled: true,
    }
}

fn out_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn source(text: &str) -> ScriptedSource {
    ScriptedSource::new(
        parse_scenario(text).expect("a shipped scenario must parse"),
        std::path::PathBuf::from("<library>"),
    )
}

/// The battery floor is 0, so a thermal assertion can never be satisfied by a battery decision.
fn thermal_only(cfg: ThermalGovernorConfig) -> GovernorPair {
    GovernorPair::new(
        ThermalGovernor::new(cfg),
        BatteryGovernor::new(PowerPolicyConfig {
            min_battery_pct: 0,
            refuse_start_below_min: false,
            pause_running_below_min: false,
        }),
    )
}

fn reasons(driver: &ScenarioDriver) -> Vec<String> {
    driver.pace_instructions().into_iter().map(|(_, r, _)| r).collect()
}

fn thermal_event_names(driver: &ScenarioDriver) -> Vec<&'static str> {
    driver
        .thermal_events()
        .iter()
        .map(|(_, e)| match e {
            ThermalEvent::Paused { .. } => "Paused",
            ThermalEvent::Resumed { .. } => "Resumed",
            ThermalEvent::Breaker { .. } => "Breaker",
            ThermalEvent::DutyCycleEntered { .. } => "DutyCycleEntered",
            ThermalEvent::DutyCycleExited { .. } => "DutyCycleExited",
            ThermalEvent::OperatorHold { .. } => "OperatorHold",
        })
        .collect()
}


#[test]
#[serial_test::serial]
fn the_shipped_defaults_match_config_access() {
    // The one `#[serial]` test here: it clears every `DARKMUX_THERMAL_*` export so it compares only the defaults.
    struct Cleared(Vec<(&'static str, Option<String>)>);
    impl Drop for Cleared {
        fn drop(&mut self) {
            for (k, v) in &self.0 {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
    let keys = [
        "DARKMUX_THERMAL_ENABLED",
        "DARKMUX_THERMAL_PAUSE_AT",
        "DARKMUX_THERMAL_RESUME_AT",
        "DARKMUX_THERMAL_RESUME_HOLD_MS",
        "DARKMUX_THERMAL_MAX_PAUSE_MS",
        "DARKMUX_THERMAL_MIN_CPU_SPEED_LIMIT_PCT",
        "DARKMUX_THERMAL_SPEED_LIMIT_HOLD_SAMPLES",
        "DARKMUX_THERMAL_DUTY_DELAY_MS",
        "DARKMUX_THERMAL_RATCHET_FACTOR",
        "DARKMUX_THERMAL_EPISODE_THRESHOLD",
        "DARKMUX_THERMAL_TIER4_ENABLED",
    ];
    let _restore = Cleared(keys.iter().map(|k| (*k, std::env::var(k).ok())).collect());
    for k in keys {
        std::env::remove_var(k);
    }

    let d = shipped_defaults();
    let a = ThermalGovernorConfig::from_env().unwrap();
    assert_eq!(d.pause_at, a.pause_at);
    assert_eq!(d.resume_at, a.resume_at);
    assert_eq!(d.resume_hold_ms, a.resume_hold_ms);
    assert_eq!(d.max_pause_ms, a.max_pause_ms);
    assert_eq!(d.min_cpu_speed_limit_pct, a.min_cpu_speed_limit_pct);
    assert_eq!(d.speed_limit_hold_samples, a.speed_limit_hold_samples);
    assert_eq!(d.duty_delay_ms, a.duty_delay_ms);
    assert_eq!(d.ratchet_factor, a.ratchet_factor);
    assert_eq!(d.episode_threshold, a.episode_threshold);
    assert_eq!(d.tier4_enabled, a.tier4_enabled);
    assert_eq!(d.enabled, a.enabled);
}

#[test]
fn every_shipped_scenario_parses_and_none_is_silently_missing() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scenarios");
    let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
        .expect("scenarios dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".jsonl"))
        .collect();
    on_disk.sort();
    let mut embedded: Vec<String> = library::all().iter().map(|(n, _)| (*n).to_string()).collect();
    embedded.sort();
    assert_eq!(
        embedded, on_disk,
        "a scenario file added to the directory but never embedded is a fixture no test runs"
    );
    for (name, text) in library::all() {
        let frames = parse_scenario(text).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(!frames.is_empty(), "{name}");
    }
}


#[test]
fn nominal_throughout_never_engages_the_governor_at_all() {
    let out = out_dir();
    let mut d = ScenarioDriver::new(
        source(library::NOMINAL_THROUGHOUT),
        thermal_only(shipped_defaults()),
        out.path(),
    );
    d.run_to_end();

    assert!(d.ticks().len() > 250, "ten minutes at a 2s tick is ~300 samples");
    assert_eq!(thermal_event_names(&d), Vec::<&str>::new(), "tier 1 fires nothing");
    assert_eq!(d.pace_instructions(), Vec::new(), "an unengaged governor writes no instruction");
    assert!(
        !crate::pace_file::path(out.path()).exists(),
        "a cool machine must leave NO pace file — the runtime's own reader treats a present \
         file as an instruction"
    );
    let summary = d.pair().thermal.ladder_summary();
    assert_eq!(summary.serious_episodes, 0);
    assert_eq!(
        summary.current_duty_delay_ms,
        shipped_defaults().duty_delay_ms,
        "the delay must still be at base — nothing ratcheted"
    );
}


#[test]
fn sustained_fair_engages_the_duty_cycle_and_writes_a_real_turn_delay() {
    let out = out_dir();
    let mut d = ScenarioDriver::new(
        source(library::SUSTAINED_FAIR),
        thermal_only(shipped_defaults()),
        out.path(),
    );
    d.run_to_end();

    assert_eq!(
        thermal_event_names(&d),
        vec!["DutyCycleEntered"],
        "ten minutes at `fair` is ONE entry, not one event per sample, and never a pause"
    );
    let (at_ms, event) = d.thermal_events()[0].clone();
    assert_eq!(
        event,
        ThermalEvent::DutyCycleEntered { state: "fair".into(), delay_ms: 15_000 },
        "the delay written is the base one — nothing has ratcheted yet"
    );
    // 20_000 + 29*2_000 = 78_000, asserted as a window so a tick-cadence change reads as a shift, not a break.
    assert!(
        (76_000..=82_000).contains(&at_ms),
        "entry needs a CONTINUOUS resume_hold_ms (60s) inside the band, starting from the \
         first `fair` sample at 20s: {at_ms}ms"
    );

    assert_eq!(
        d.pace_instructions(),
        vec![(false, "thermal-duty-cycle".to_string(), Some(15_000))],
        "the pace file's THIRD state: not a pause, a per-turn delay"
    );
    // A governor that decided correctly and wrote nothing is the same outage as one that decided wrong.
    let pace = d.pace().expect("a duty cycle owns a pace instruction");
    assert_eq!(pace["turn_delay_ms"], serde_json::json!(15_000));
    assert_eq!(pace["pause"], serde_json::json!(false));
    assert_eq!(d.pair().thermal.ladder_summary().serious_episodes, 0);
}


#[test]
fn the_ratchet_doubles_never_resets_and_carries_across_a_dispatch_boundary() {
    let out = out_dir();
    let ladder = out.path().join("thermal-ladder.json");
    // Unbounded, so this isolates the ratchet: at the default of 2 the second episode reaches tier 4 first.
    let cfg = ThermalGovernorConfig { episode_threshold: 0, ..shipped_defaults() };

    let gov1 = ThermalGovernor::new(cfg.clone())
        .owned_by(Some("mission-a"))
        .seeded_from_mission(Some(&ladder));
    let mut d1 = ScenarioDriver::new(
        source(library::SERIOUS_RECOVER_SERIOUS),
        GovernorPair::new(gov1, BatteryGovernor::new(PowerPolicyConfig {
            min_battery_pct: 0,
            refuse_start_below_min: false,
            pause_running_below_min: false,
        })),
        out.path(),
    );
    // One tick short of the 380_000 frame boundary, so dispatch 2 gets the `serious` transition.
    d1.run_for(378_000);
    assert_eq!(
        thermal_event_names(&d1),
        vec!["DutyCycleEntered", "Paused", "Resumed"],
        "dispatch 1: base duty cycle, one `serious` episode, one recovery"
    );
    assert_eq!(d1.turn_delays(), vec![15_000, 30_000], "one recovery, one doubling");
    assert_eq!(d1.pair().thermal.ladder_summary().serious_episodes, 1);

    // A fresh governor, as a crawl's next unit gets, on the same source where dispatch 1 left it.
    let src = d1.into_source();
    let gov2 = ThermalGovernor::new(cfg).owned_by(Some("mission-a")).seeded_from_mission(Some(&ladder));
    assert_eq!(
        gov2.current_duty_delay_ms(),
        30_000,
        "a fresh governor must SEED from the mission's ratcheted delay, not restart at base"
    );
    assert_eq!(gov2.serious_episodes(), 1, "and from the mission's episode count");

    let mut d2 = ScenarioDriver::new(
        src,
        GovernorPair::new(gov2, BatteryGovernor::new(PowerPolicyConfig {
            min_battery_pct: 0,
            refuse_start_below_min: false,
            pause_running_below_min: false,
        })),
        out.path(),
    );
    d2.run_to_end();

    assert_eq!(
        thermal_event_names(&d2),
        vec!["Paused", "Resumed", "DutyCycleExited"],
        "dispatch 2: the second episode, its recovery, and the cool-down exit"
    );
    assert_eq!(
        d2.turn_delays(),
        vec![60_000],
        "the second recovery doubles the CARRIED 30s, not the base 15s — without the mission \
         seeding a 40-unit crawl would reset to 15s every unit and never compound"
    );
    assert_eq!(d2.pair().thermal.ladder_summary().serious_episodes, 2);
    assert_eq!(
        d2.pair().thermal.ladder_summary().current_duty_delay_ms,
        60_000,
        "the ratchet is one-way: cooling to nominal exits the duty cycle, it does not restore \
         the pre-doubling delay"
    );
}


#[test]
fn the_nth_serious_episode_holds_for_the_operator_and_nothing_cool_releases_it() {
    let out = out_dir();
    let stop = out.path().join("STOP");
    let mut d = ScenarioDriver::new(
        source(library::NTH_SERIOUS_OPERATOR_HOLD),
        thermal_only(shipped_defaults()),
        out.path(),
    )
    .with_stop_file(&stop);
    d.run_to_end();

    assert_eq!(
        thermal_event_names(&d),
        vec!["Paused", "Resumed", "OperatorHold"],
        "episode 1 is an ordinary pause; episode 2 — the shipped threshold — is terminal"
    );
    let hold = d.thermal_events().last().expect("three events above").1.clone();
    assert_eq!(hold, ThermalEvent::OperatorHold { state: "serious".into(), episode: 2 });

    assert_eq!(
        reasons(&d).last().map(String::as_str),
        Some("thermal-episode-limit"),
        "tier 4 has its OWN reason word: a flow reader must be able to tell `the count \
         escalated` from `the machine got critical`"
    );
    let pace = d.pace().expect("a hold owns the pace file");
    assert_eq!(pace["pause"], serde_json::json!(true));

    let stop_body = std::fs::read_to_string(&stop).expect("tier 4 drops the crawl STOP file");
    assert!(
        stop_body.contains("thermal-episode-limit"),
        "the STOP file is the artifact an operator opens FIRST — it must not say \
         `thermal-critical` for an event that was not critical: {stop_body}"
    );

    let after: Vec<_> = d
        .thermal_events()
        .into_iter()
        .filter(|(at, _)| *at > d.thermal_events().last().unwrap().0)
        .collect();
    assert!(after.is_empty(), "nothing releases a tier-4 hold automatically: {after:?}");
    assert_eq!(
        d.pace().unwrap()["pause"],
        serde_json::json!(true),
        "and the pace file is STILL a pause after the machine cooled — resume is the \
         operator's own --resume-from call"
    );
}

#[test]
fn the_tier_four_resume_hint_is_accepted_by_the_resume_gate_it_names() {
    // (#2774) The resume hint's round trip is pinned in `dispatch_internal_tests.rs`; this records the link.
    let src = include_str!("dispatch_internal_tests.rs");
    assert!(
        src.contains("validate_resume_checkpoint"),
        "the resume gate must stay exercised: tier 4's hint is only useful if the gate \
         accepts it"
    );
    assert!(
        src.contains("resume_hint_from_origin"),
        "the hint builder must stay exercised — a bare --resume-from <dir> was refused for \
         every dispatch, which is the defect that made this a review finding"
    );
}


#[test]
fn one_sustained_serious_stretch_is_exactly_one_episode() {
    let out = out_dir();
    // Unbounded threshold, so this measures the count rather than being cut short by tier 4.
    let mut d = ScenarioDriver::new(
        source(library::ONE_SUSTAINED_SERIOUS),
        thermal_only(ThermalGovernorConfig { episode_threshold: 0, ..shipped_defaults() }),
        out.path(),
    );
    d.run_to_end();

    let serious_samples =
        d.ticks().iter().filter(|t| t.reading.thermal.as_ref().is_some_and(|s| s.state == "serious")).count();
    assert!(serious_samples > 250, "the scenario must really spend hundreds of samples at `serious`: {serious_samples}");

    assert_eq!(
        d.pair().thermal.ladder_summary().serious_episodes,
        1,
        "an episode is a TRANSITION INTO a level, never a sample AT it — {serious_samples} \
         samples, one episode"
    );
    assert_eq!(
        thermal_event_names(&d),
        vec!["Paused", "Resumed"],
        "one entry, one exit: the hundreds of ticks in between are heartbeats, not events"
    );
}


#[test]
fn critical_trips_the_breaker_and_it_never_releases_itself() {
    let out = out_dir();
    let stop = out.path().join("STOP");
    let mut d = ScenarioDriver::new(
        source(library::CRITICAL_BREAKER),
        thermal_only(shipped_defaults()),
        out.path(),
    )
    .with_stop_file(&stop);
    d.run_to_end();

    assert_eq!(
        thermal_event_names(&d),
        vec!["Breaker"],
        "the breaker owns `critical`: it trips on the FIRST sample, with no hold, and the \
         two minutes of cool readings after it release nothing"
    );
    assert_eq!(
        d.thermal_events()[0].1,
        ThermalEvent::Breaker { state: "critical".into() }
    );
    assert_eq!(reasons(&d), vec!["thermal-critical".to_string()]);
    assert_eq!(d.pace().unwrap()["pause"], serde_json::json!(true));
    assert!(
        std::fs::read_to_string(&stop).expect("the breaker drops the STOP file").contains("thermal"),
        "a tripped breaker must stop the crawl dispatching further units"
    );
    assert_eq!(
        d.pair().thermal.ladder_summary().serious_episodes,
        0,
        "a breaker trip is not a `serious` EPISODE and must not be counted as one — the \
         episode ladder and the breaker are different mechanisms with different remedies"
    );
}

#[test]
fn a_critical_breaker_event_is_what_tier_five_s_eject_keys_on() {
    // The eject sweep is a shell-out no scenario can run: `eject_each`'s tests pin its semantics, and this pins
    // that the sampler's arm keys on `critical`, a wiring fact no test can reach.
    let src = include_str!("dispatch_internal.rs");
    assert!(
        src.contains("if state == \"critical\" {")
            && src.contains("tier5_eject_on_critical(&self.host_out, trip_wall,"),
        "the Breaker arm must still gate the tier-5 eject on the LITERAL `critical` state — \
         widening it to every breaker trigger would eject the machine's models on a \
         speed-limit proxy signal"
    );
}


#[test]
fn a_live_battery_pause_survives_a_thermal_duty_cycle() {
    let out = out_dir();
    // Pinned at the production cadence: a short test interval hides an overwrite inside a gap too brief to notice.
    let pair = GovernorPair::new(
        ThermalGovernor::new(shipped_defaults()),
        BatteryGovernor::new(PowerPolicyConfig {
            min_battery_pct: 50,
            refuse_start_below_min: true,
            pause_running_below_min: true,
        })
        .with_restamp_interval_ms(shipped_defaults().max_pause_ms / 4),
    );
    let mut d = ScenarioDriver::new(source(library::BATTERY_CRITICAL_THEN_FAIR), pair, out.path());
    d.run_to_end();

    // Both halves must fire, or every assertion below is vacuous.
    let battery = d.battery_events();
    assert_eq!(
        battery.iter().map(|(_, e)| e.clone()).collect::<Vec<_>>(),
        vec![BatteryEvent::Paused { charge_pct: 45, floor_pct: 50 }],
        "the charge drops below the floor exactly once and never comes back up"
    );
    let battery_paused_at = battery[0].0;
    let duty_at = d
        .thermal_events()
        .into_iter()
        .find(|(_, e)| matches!(e, ThermalEvent::DutyCycleEntered { .. }))
        .map(|(at, _)| at)
        .expect("the thermal duty cycle must engage, or the interaction is untested");
    assert!(duty_at > battery_paused_at, "the duty cycle must arrive ON TOP of a live battery pause");
    let heartbeats_after_duty = d.ticks().iter().filter(|t| t.at_ms > duty_at).count() as u64 * DEFAULT_TICK_MS;
    assert!(
        heartbeats_after_duty > 2 * (shipped_defaults().max_pause_ms / 4),
        "the duty cycle must run long enough for its own heartbeat to fire, or only its entry is tested"
    );

    // Every tick, not just the final state: the runtime polls on its own cadence, so one `pause: false` tick is a
    // turn taken below the floor.
    let held: Vec<&TickRecord> = d.ticks().iter().filter(|t| t.at_ms >= battery_paused_at).collect();
    let unpaused: Vec<u64> = held
        .iter()
        .filter(|t| {
            !t.pace.as_ref().is_some_and(|p| {
                p["pause"] == serde_json::json!(true)
                    && p["reason"] == serde_json::json!(crate::power_policy::PACE_REASON)
            })
        })
        .map(|t| t.at_ms)
        .collect();
    assert!(
        unpaused.is_empty(),
        "{} of {} ticks after the battery pause did not carry it (first at {:?} ms, last at {:?} ms). \
         A thermal duty cycle wrote `pause: false` over a live battery pause, and the run kept \
         working on a battery below the floor.",
        unpaused.len(),
        held.len(),
        unpaused.first(),
        unpaused.last()
    );
}

#[test]
fn a_battery_pause_holds_through_a_thermal_pause_and_resume_and_hands_back_the_duty_cycle() {
    let text = r#"
{"hold_ms": 10000, "thermal": {"state": "nominal"}, "battery": {"charge_pct": 45}}
{"hold_ms": 30000, "thermal": {"state": "serious"}, "battery": {"charge_pct": 45}}
{"hold_ms": 600000, "thermal": {"state": "fair"}, "battery": {"charge_pct": 45}}
{"hold_ms": 20000, "thermal": {"state": "fair"}, "battery": {"charge_pct": 80}}
"#;
    let out = out_dir();
    let pair = GovernorPair::new(
        ThermalGovernor::new(shipped_defaults()),
        BatteryGovernor::new(PowerPolicyConfig {
            min_battery_pct: 50,
            refuse_start_below_min: true,
            pause_running_below_min: true,
        })
        .with_restamp_interval_ms(shipped_defaults().max_pause_ms / 4),
    );
    let mut d = ScenarioDriver::new(source(text), pair, out.path());
    d.run_to_end();
    let names = thermal_event_names(&d);
    assert_eq!(names, vec!["Paused", "Resumed"], "thermal must pause, then resume into the duty cycle");
    assert!(d.pair().thermal.duty_cycle().is_some(), "the resume landed in the duty cycle");

    let below: Vec<&TickRecord> =
        d.ticks().iter().filter(|t| t.reading.battery.as_ref().is_some_and(|b| b.charge_pct < 50)).collect();
    let thermal_paused = |t: &TickRecord| t.pace.as_ref().is_some_and(|p| p["reason"] == "thermal");
    let wrong: Vec<u64> = below
        .iter()
        .filter(|t| {
            let paused = t.pace.as_ref().is_some_and(|p| p["pause"] == serde_json::json!(true));
            let battery = t.pace.as_ref().is_some_and(|p| p["reason"] == crate::power_policy::PACE_REASON);
            !paused || !(battery || thermal_paused(t))
        })
        .map(|t| t.at_ms)
        .collect();
    assert!(wrong.is_empty(), "{} of {} ticks below the floor were not paused: {wrong:?}", wrong.len(), below.len());
    let resumed_at = d.thermal_events().iter().find(|(_, e)| matches!(e, ThermalEvent::Resumed { .. })).unwrap().0;
    assert!(
        below.iter().filter(|t| t.at_ms >= resumed_at).all(|t| !thermal_paused(t)),
        "once thermal let go, the pause in force must be the battery's, not thermal's stale one"
    );

    assert!(matches!(d.battery_events().last(), Some((_, BatteryEvent::Resumed { .. }))));
    let last = d.pace().expect("pace file");
    assert_eq!(
        (last["pause"].as_bool(), last["reason"].as_str(), last["turn_delay_ms"].as_u64()),
        (Some(false), Some(crate::pace_file::THERMAL_DUTY_REASON), d.pair().thermal.duty_cycle().map(|(ms, _)| ms)),
        "the battery's release hands the run back to the duty cycle in force: {last}"
    );
}

/// The runtime polls on its own cadence, so a duty-cycle write between the governors and the pacer's re-hold is
/// a turn taken while the window is full.
#[test]
fn a_thermal_duty_cycle_never_writes_over_the_budget_pacers_pause() {
    use crate::host_source::HostSource;
    let out = out_dir();
    crate::pace_file::write(out.path(), true, crate::budget::PACE_REASON, "ep");
    let mut pair = thermal_only(shipped_defaults());
    let src = source(library::SUSTAINED_FAIR);
    let mut entered = false;
    for _ in 0..((shipped_defaults().max_pause_ms / 4) / DEFAULT_TICK_MS + 60) {
        src.advance(DEFAULT_TICK_MS);
        let ev = pair.tick(&src.read(), DEFAULT_TICK_MS, out.path(), None, true);
        entered |= matches!(ev.thermal, Some(ThermalEvent::DutyCycleEntered { .. }));
        assert_eq!(pace_on_disk(out.path())["reason"], crate::budget::PACE_REASON, "a duty-cycle write landed on the pacer's pause");
    }
    assert!(entered, "the duty cycle must engage, or nothing was tested");
    assert_eq!(pair.other_pacing().duty_cycle.map(|(ms, _)| ms), Some(15_000), "the pacer's release restores this");
}

#[test]
fn a_battery_release_never_writes_over_the_budget_pacers_pause() {
    use crate::host_source::HostSource;
    let text = r#"
{"hold_ms": 10000, "thermal": {"state": "nominal"}, "battery": {"charge_pct": 45}}
{"hold_ms": 10000, "thermal": {"state": "nominal"}, "battery": {"charge_pct": 80}}
"#;
    let out = out_dir();
    let mut pair = GovernorPair::new(
        ThermalGovernor::new(shipped_defaults()),
        BatteryGovernor::new(PowerPolicyConfig {
            min_battery_pct: 50,
            refuse_start_below_min: true,
            pause_running_below_min: true,
        })
        .with_restamp_interval_ms(shipped_defaults().max_pause_ms / 4),
    );
    let src = source(text);
    let mut resumed = false;
    for _ in 0..10 {
        src.advance(DEFAULT_TICK_MS);
        let ev = pair.tick(&src.read(), DEFAULT_TICK_MS, out.path(), None, true);
        resumed |= matches!(ev.battery, Some(BatteryEvent::Resumed { .. }));
        assert_eq!(pace_on_disk(out.path())["pause"], true, "a battery release landed on the pacer's pause");
    }
    assert!(resumed, "the charge must recover, or nothing was tested");
}


fn full_then_free_window() -> (crate::budget::BudgetPacer, crate::budget::tests::FakeEnv) {
    use crate::budget::tests::{budget, FakeEnv, T0};
    let env = FakeEnv::new(vec![(T0 - 10, 1_000_000)]);
    let pacer = crate::budget::BudgetPacer::new(budget(darkmux_types::BudgetPolicy::Wait, Some(1_000), None, None), None);
    (pacer, env)
}

fn pace_on_disk(dir: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(crate::pace_file::path(dir)).unwrap()).unwrap()
}

#[test]
fn the_budget_pacer_yields_to_a_live_battery_pause() {
    use crate::budget::tests::{solo_caller, T0};
    let out = out_dir();
    let pair = GovernorPair::new(
        ThermalGovernor::new(shipped_defaults()),
        BatteryGovernor::new(PowerPolicyConfig {
            min_battery_pct: 50,
            refuse_start_below_min: true,
            pause_running_below_min: true,
        })
        .with_restamp_interval_ms(20_000),
    );
    let mut d = ScenarioDriver::new(source(library::BATTERY_CRITICAL_THEN_FAIR), pair, out.path());
    d.run_for(30_000);
    assert_eq!(d.pace().expect("battery pause written")["reason"], crate::power_policy::PACE_REASON);
    assert!(d.pair().other_pacing().pausing, "the battery pause must read as a pause the pacer yields to");

    let (mut pacer, env) = full_then_free_window();
    let caller = solo_caller();
    let ev = pacer.on_tick(0, out.path(), &d.pair().other_pacing(), &caller, &env);
    assert!(matches!(ev, Some(crate::budget::PacerEvent::Paused { .. })), "{ev:?}");
    assert_eq!(pace_on_disk(out.path())["reason"], crate::power_policy::PACE_REASON, "a full window wrote over the battery pause");

    env.at(T0 + 86_400 + 1);
    let ev = pacer.on_tick(2_000, out.path(), &d.pair().other_pacing(), &caller, &env);
    assert!(matches!(ev, Some(crate::budget::PacerEvent::Resumed { .. })), "{ev:?}");
    let after = pace_on_disk(out.path());
    assert_eq!(
        (after["pause"].as_bool(), after["reason"].as_str()),
        (Some(true), Some(crate::power_policy::PACE_REASON)),
        "releasing the budget hold resumed a run that is still below the battery floor: {after}"
    );
}

#[test]
fn the_budget_pacer_release_restores_the_thermal_duty_cycle() {
    use crate::budget::tests::{solo_caller, T0};
    let out = out_dir();
    let mut d = ScenarioDriver::new(source(library::SUSTAINED_FAIR), thermal_only(shipped_defaults()), out.path());
    d.run_for(100_000);
    let duty = d.pair().other_pacing();
    assert_eq!(duty.duty_cycle.as_ref().map(|(ms, _)| *ms), Some(15_000), "the duty cycle must be in force: {duty:?}");
    assert!(!duty.pausing, "a duty cycle is not a pause");

    let (mut pacer, env) = full_then_free_window();
    let caller = solo_caller();
    let ev = pacer.on_tick(0, out.path(), &duty, &caller, &env);
    assert!(matches!(ev, Some(crate::budget::PacerEvent::Paused { .. })), "{ev:?}");
    assert_eq!(pace_on_disk(out.path())["pause"], true, "the pacer's own hold takes the file");

    env.at(T0 + 86_400 + 1);
    pacer.on_tick(2_000, out.path(), &duty, &caller, &env);
    let after = pace_on_disk(out.path());
    assert_eq!(
        (after["pause"].as_bool(), after["turn_delay_ms"].as_u64(), after["reason"].as_str()),
        (Some(false), Some(15_000), Some("thermal-duty-cycle")),
        "releasing dropped the thermal duty cycle's instruction: {after}"
    );
}


#[test]
fn pause_at_equal_to_resume_at_disarms_every_soft_tier_with_a_stated_reason() {
    let out = out_dir();
    let cfg = ThermalGovernorConfig { resume_at: "serious".to_string(), ..shipped_defaults() };
    let gov = ThermalGovernor::new(cfg.clone());

    let notes = gov.disarm_notes().to_vec();
    assert_eq!(notes.len(), 1, "one refusal, covering the whole soft ladder");
    assert_eq!(notes[0].tiers, "tiers 2, 3 and 4");
    assert!(
        notes[0].why.contains("not strictly more severe"),
        "the reason must name the CONFIG, not just say `disarmed`: {}",
        notes[0].why
    );
    assert!(!notes[0].remedy.is_empty(), "a disarm note with no remedy leaves the operator stuck");
    assert!(!gov.soft_tiers_armed());

    let mut d = ScenarioDriver::new(source(library::MIXED_READINGS), thermal_only(cfg), out.path());
    d.run_to_end();

    assert_eq!(
        thermal_event_names(&d),
        Vec::<&str>::new(),
        "a disarmed ladder must fire NOTHING — the failure this replaces manufactured an \
         episode per sample and reached a terminal hold in ~62s from a reading that never \
         changed"
    );
    assert_eq!(d.pair().thermal.ladder_summary().serious_episodes, 0);
    assert!(
        !crate::pace_file::path(out.path()).exists(),
        "and it must wedge no pace instruction at all"
    );
}

#[test]
fn resume_at_nominal_disarms_tier_two_alone_and_leaves_the_pause_ladder_running() {
    let out = out_dir();
    let cfg = ThermalGovernorConfig {
        resume_at: "nominal".to_string(),
        // Unbounded, so the `serious` stretch produces an observable
        // pause/resume rather than being cut short by tier 4.
        episode_threshold: 0,
        ..shipped_defaults()
    };
    let gov = ThermalGovernor::new(cfg.clone());
    let notes = gov.disarm_notes().to_vec();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].tiers, "tier 2", "the disarm is SCOPED — tiers 3 and 4 still run");
    assert!(
        notes[0].why.contains("never leave"),
        "the reason must name the measured failure: a permanent, ratcheting delay on a cold \
         machine: {}",
        notes[0].why
    );

    let mut d = ScenarioDriver::new(source(library::MIXED_READINGS), thermal_only(cfg), out.path());
    d.run_to_end();

    assert!(
        !thermal_event_names(&d).contains(&"DutyCycleEntered"),
        "tier 2 must never engage: every reading below pause_at is inside the band and none \
         is outside it, so the duty cycle could be entered and never exited"
    );
    assert_eq!(
        d.turn_delays(),
        Vec::<u64>::new(),
        "and no turn delay may ever reach the pace file — 900 samples of `nominal` yielding a \
         ratcheting 15s -> 300s per-turn delay is the measured defect"
    );
    assert!(
        thermal_event_names(&d).contains(&"Paused"),
        "tiers 3 and 4 are still armed: the `serious` stretch must still pause the run. A \
         test that only checked tier 2 was silent would pass on a config that disarmed \
         EVERYTHING."
    );
}


#[test]
fn a_gap_in_the_thermal_reading_is_neither_recovery_nor_a_new_episode() {
    let out = out_dir();
    let stop = out.path().join("STOP");
    let mut d = ScenarioDriver::new(
        source(library::READING_GAPS),
        // Unbounded episodes and pause, so only a genuine recovery can end the pause.
        thermal_only(ThermalGovernorConfig {
            episode_threshold: 0,
            max_pause_ms: 0,
            ..shipped_defaults()
        }),
        out.path(),
    )
    .with_stop_file(&stop);
    d.run_to_end();

    let gap_ticks = d.ticks().iter().filter(|t| t.reading.thermal.is_none()).count();
    assert!(gap_ticks > 50, "the scenario must really spend minutes with no reading: {gap_ticks}");

    assert_eq!(
        thermal_event_names(&d),
        vec!["Paused", "Resumed"],
        "two minutes of empty readings mid-pause must produce NO event: a gap is not \
         recovery (which would resume a run on a machine nobody can see), and not a new \
         episode (which would double-count one stretch of heat)"
    );
    assert_eq!(d.pair().thermal.ladder_summary().serious_episodes, 1);
    assert!(!d.stop_file_written(), "no breaker, no hold, so no crawl may be stopped");

    // The gap resets the hold rather than accumulating it.
    let (resumed_at, _) = d
        .thermal_events()
        .into_iter()
        .find(|(_, e)| matches!(e, ThermalEvent::Resumed { .. }))
        .expect("the final cool stretch resumes");
    assert!(
        resumed_at.saturating_sub(320_000) >= 56_000,
        "resume must wait for a full resume_hold_ms of CONTINUOUS cool readings inside the \
         last frame (which starts at 320s), not credit the gap: {resumed_at}ms"
    );
}


#[test]
fn a_state_flapping_at_the_threshold_never_resumes_on_accumulated_good_ticks() {
    let out = out_dir();
    let mut d = ScenarioDriver::new(
        source(library::FLAPPING_AT_THE_THRESHOLD),
        thermal_only(ThermalGovernorConfig {
            episode_threshold: 0,
            max_pause_ms: 0,
            ..shipped_defaults()
        }),
        out.path(),
    );
    d.run_to_end();

    let fair_samples =
        d.ticks().iter().filter(|t| t.reading.thermal.as_ref().is_some_and(|s| s.state == "fair")).count();
    assert!(
        fair_samples > 15,
        "the scenario must supply plenty of recovery-band readings, or there is nothing for \
         a broken hold to accumulate: {fair_samples}"
    );

    assert_eq!(
        thermal_event_names(&d),
        vec!["Paused", "Resumed"],
        "ONE pause, and exactly one resume — from the sustained cool tail. An accumulating \
         (rather than continuous) hold would have crossed resume_hold_ms on the flapping \
         `fair` samples alone and cleared the pause on a still-hot machine, and each \
         phantom recovery would have ratcheted the delay and counted an episode"
    );
    assert_eq!(
        d.pair().thermal.ladder_summary().serious_episodes,
        1,
        "a machine that crossed the threshold twenty times, once"
    );
    assert_eq!(
        d.pair().thermal.ladder_summary().current_duty_delay_ms,
        30_000,
        "exactly ONE ratchet — from the single genuine recovery, not from each flap. Twenty \
         phantom recoveries would have multiplied the base 15s by 2^20."
    );
    assert_eq!(
        d.turn_delays(),
        Vec::<u64>::new(),
        "and no turn delay reaches the pace file: the recovery lands on `nominal`, which is \
         Idle, not the duty cycle. The ratchet is carried, not applied."
    );
}


#[test]
fn a_lone_low_speed_sample_is_noise_and_a_sustained_one_trips_the_breaker() {
    let out = out_dir();
    let stop = out.path().join("STOP");
    let mut d = ScenarioDriver::new(
        source(library::SPEED_LIMIT_FLOOR),
        thermal_only(shipped_defaults()),
        out.path(),
    )
    .with_stop_file(&stop);
    d.run_to_end();

    assert!(
        d.ticks().iter().all(|t| t.reading.thermal.as_ref().is_some_and(|s| s.state == "nominal")),
        "the whole scenario reads `nominal`, so anything that fires here fired on the \
         SPEED-LIMIT signal and nothing else"
    );

    // The window excludes 64_000 on purpose: a `> 60_000` bound also passes with the healthy-sample streak reset
    // deleted, so only this pins frame 3's invariant.
    let first_event_at = d.thermal_events().first().map(|(at, _)| *at);
    assert!(
        matches!(first_event_at, Some(at) if (65_000..=67_000).contains(&at)),
        "a single sample below the floor is ordinary DVFS noise and must trip nothing, AND \
         the streak it left behind must RESET on the healthy samples that follow — otherwise \
         low samples scattered across an hour add up to a breaker trip. Trip on the third \
         CONSECUTIVE low sample (~66s), never the second (~64s): first event at \
         {first_event_at:?}"
    );
    assert_eq!(
        thermal_event_names(&d),
        vec!["Breaker"],
        "and the sustained stretch DOES trip it — a test that only proved the lone sample \
         was ignored would pass on a floor that was broken in the other direction"
    );
    assert_eq!(reasons(&d), vec!["thermal-critical".to_string()]);
    assert!(d.stop_file_written(), "a tripped breaker stops the crawl regardless of trigger");
}


#[test]
fn a_pause_that_outlasts_max_pause_ms_hands_off_to_the_breaker() {
    let out = out_dir();
    let stop = out.path().join("STOP");
    let mut d = ScenarioDriver::new(
        source(library::MAX_PAUSE_EXHAUSTED),
        thermal_only(ThermalGovernorConfig {
            max_pause_ms: 120_000,
            episode_threshold: 0,
            ..shipped_defaults()
        }),
        out.path(),
    )
    .with_stop_file(&stop);
    d.run_to_end();

    assert_eq!(
        thermal_event_names(&d),
        vec!["Paused", "Breaker"],
        "tier 3 rests, and past max_pause_ms it stops resting — a run must not park \
         indefinitely on a machine that is not recovering"
    );
    let (breaker_at, _) = d.thermal_events()[1].clone();
    let (paused_at, _) = d.thermal_events()[0].clone();
    assert!(
        (120_000..=126_000).contains(&(breaker_at - paused_at)),
        "the hand-off happens AT the configured bound, not early and not eventually: \
         {}ms after the pause",
        breaker_at - paused_at
    );
    assert!(d.stop_file_written());
}

#[test]
fn max_pause_ms_of_zero_means_unbounded_and_never_hands_off() {
    let out = out_dir();
    let stop = out.path().join("STOP");
    let mut d = ScenarioDriver::new(
        source(library::MAX_PAUSE_EXHAUSTED),
        // `0` is darkmux's unbounded convention at every bound; a bare `elapsed >= 0` tripped the breaker one tick in.
        thermal_only(ThermalGovernorConfig {
            max_pause_ms: 0,
            episode_threshold: 0,
            ..shipped_defaults()
        }),
        out.path(),
    )
    .with_stop_file(&stop);
    d.run_to_end();

    assert_eq!(
        thermal_event_names(&d),
        vec!["Paused"],
        "ten minutes of unbroken `serious` under an unbounded cap is one pause and nothing \
         else"
    );
    assert!(
        !d.stop_file_written(),
        "and NOTHING may stop the crawl: a STOP file nothing removes, written because a \
         bound read backwards, is the worst outcome of this knob"
    );
}


#[test]
fn the_terminal_hold_is_reachable_from_idle_as_well_as_from_the_duty_cycle() {
    let out = out_dir();
    let mut d = ScenarioDriver::new(
        source(library::NTH_SERIOUS_FROM_IDLE),
        thermal_only(shipped_defaults()),
        out.path(),
    );
    d.run_to_end();

    assert_eq!(thermal_event_names(&d), vec!["Paused", "Resumed", "OperatorHold"]);
    assert_eq!(
        d.turn_delays(),
        Vec::<u64>::new(),
        "recovering to `nominal` lands in IDLE, which owns no turn delay — the sibling \
         scenario recovers to `fair` and lands in the duty cycle instead. Both edges into \
         the terminal hold exist and both are walked."
    );
    assert_eq!(
        d.thermal_events().last().unwrap().1,
        ThermalEvent::OperatorHold { state: "serious".into(), episode: 2 }
    );
}


#[test]
fn a_state_name_this_build_does_not_know_is_breaker_class_not_nominal() {
    let out = out_dir();
    let mut d = ScenarioDriver::new(
        source(library::UNKNOWN_READING_STATE),
        thermal_only(shipped_defaults()),
        out.path(),
    );
    d.run_to_end();

    assert_eq!(
        thermal_event_names(&d),
        vec!["Breaker"],
        "a state the code cannot rank is not evidence the machine is cool. macOS can add \
         one at any release; reading it as mild would hide real thermal pressure exactly \
         when nobody is looking for it."
    );
    assert_eq!(
        d.thermal_events()[0].1,
        ThermalEvent::Breaker { state: "unknown-7".into() },
        "and the event carries the name VERBATIM, so the artifact says what was actually \
         reported rather than what darkmux guessed it meant"
    );
}


#[test]
fn the_authoring_template_is_itself_a_runnable_scenario() {
    let out = out_dir();
    let mut d = ScenarioDriver::new(
        source(library::TEMPLATE_ANNOTATED),
        GovernorPair::new(
            ThermalGovernor::new(ThermalGovernorConfig {
                resume_hold_ms: 20_000,
                ..shipped_defaults()
            }),
            BatteryGovernor::new(PowerPolicyConfig {
                min_battery_pct: 50,
                refuse_start_below_min: true,
                pause_running_below_min: true,
            })
            .with_restamp_interval_ms(20_000),
        ),
        out.path(),
    );
    d.run_to_end();

    // The template is what an operator copies, so it gets a test like any other.
    let names = thermal_event_names(&d);
    assert!(names.contains(&"DutyCycleEntered"), "the template must reach tier 2: {names:?}");
    assert!(names.contains(&"Paused"), "and tier 3: {names:?}");
    assert!(
        !d.battery_events().is_empty(),
        "and must exercise the battery half too — it is documented as independent of the \
         thermal half, which is only true if something reads it"
    );
    assert!(
        d.ticks().iter().any(|t| t.reading.thermal.is_none()),
        "and must contain the omitted-`thermal` frame the README describes as the probe-gap \
         reading, or the documentation describes a feature the template does not show"
    );
}


#[test]
fn an_unrecognized_state_token_in_the_config_disarms_the_whole_soft_ladder() {
    let out = out_dir();
    // (#2774) An unknown token once ranked above `critical`, arming the ladder with tiers 3 and 4 unreachable.
    let cfg = ThermalGovernorConfig { pause_at: "seroius".to_string(), ..shipped_defaults() };
    let gov = ThermalGovernor::new(cfg.clone());

    let notes = gov.disarm_notes().to_vec();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].tiers, "tiers 2, 3 and 4");
    assert!(notes[0].why.contains("seroius"), "the note must quote the typo back: {}", notes[0].why);
    assert!(
        notes[0].why.contains("nominal|fair|serious|critical"),
        "and list the valid values, or the operator cannot fix it: {}",
        notes[0].why
    );

    let mut d = ScenarioDriver::new(source(library::MIXED_READINGS), thermal_only(cfg), out.path());
    d.run_to_end();
    assert_eq!(thermal_event_names(&d), Vec::<&str>::new());
    assert!(!d.ever_wrote_a_pace_instruction(), "a typo must not pace the run either way");
    assert_eq!(d.pair().thermal.ladder_summary().serious_episodes, 0);
}

#[test]
fn pause_at_critical_disarms_the_pause_tiers_and_leaves_the_duty_cycle_running() {
    let out = out_dir();
    // `critical` is the breaker's own reading, so no soft-tier reading can reach a pause threshold there.
    let cfg = ThermalGovernorConfig { pause_at: "critical".to_string(), ..shipped_defaults() };
    let gov = ThermalGovernor::new(cfg.clone());
    let notes = gov.disarm_notes().to_vec();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].tiers, "tiers 3 and 4", "scoped: tier 2 still runs");

    let mut d = ScenarioDriver::new(source(library::MIXED_READINGS), thermal_only(cfg), out.path());
    d.run_to_end();
    let names = thermal_event_names(&d);
    assert!(names.contains(&"DutyCycleEntered"), "tier 2 is armed and must engage: {names:?}");
    assert!(
        !names.contains(&"Paused") && !names.contains(&"OperatorHold"),
        "and the `serious` stretch must NOT pause — the tier that would have is disarmed, \
         which is precisely what the note says: {names:?}"
    );
    assert_eq!(d.pair().thermal.ladder_summary().serious_episodes, 0);
}

#[test]
fn a_disabled_governor_decides_nothing_at_all() {
    let out = out_dir();
    let stop = out.path().join("STOP");
    let mut d = ScenarioDriver::new(
        source(library::MIXED_READINGS),
        thermal_only(ThermalGovernorConfig { enabled: false, ..shipped_defaults() }),
        out.path(),
    )
    .with_stop_file(&stop);
    d.run_to_end();

    assert_eq!(thermal_event_names(&d), Vec::<&str>::new());
    assert!(
        !d.ever_wrote_a_pace_instruction() && !d.pace_file_exists(),
        "`enabled: false` is the operator switching the feature OFF — it must write no \
         instruction at any point, not merely end with the file cleared"
    );
    assert!(!d.stop_file_written(), "and must never stop a crawl");
}


/// Heartbeat and blind ceiling follow `max_pause_ms` the way production derives both.
fn battery_at_floor_50(max_pause_ms: u64) -> BatteryGovernor {
    let ceiling = if max_pause_ms == 0 { darkmux_types::config_access::THERMAL_MAX_PAUSE_MS_DEFAULT } else { max_pause_ms };
    BatteryGovernor::new(PowerPolicyConfig { min_battery_pct: 50, refuse_start_below_min: true, pause_running_below_min: true })
        .with_restamp_interval_ms((ceiling / 4).max(1))
        .with_blind_ceiling_ms(ceiling)
}

#[test]
fn the_pacer_holds_across_a_duty_cycle_and_a_battery_pause_and_hands_back_the_duty_cycle() {
    use crate::budget::tests::{solo_caller, T0};
    let out = out_dir();
    let pair = GovernorPair::new(ThermalGovernor::new(shipped_defaults()), battery_at_floor_50(shipped_defaults().max_pause_ms));
    let mut d = ScenarioDriver::new(source(library::PACER_HOLDS_ACROSS_DUTY_AND_BATTERY), pair, out.path());
    let (mut pacer, env) = full_then_free_window();
    let caller = solo_caller();
    let free_at = d.span_ms() - 20_000;
    let mut held_paused = 0;
    while d.source_now_ms() < d.span_ms() {
        if d.source_now_ms() >= free_at {
            env.at(T0 + 86_400 + 1);
        }
        crate::pace_file::write_log::take(out.path());
        let t = d.tick_beside_pacer(&mut pacer, &caller, &env);
        let writes = crate::pace_file::write_log::take(out.path());
        if pacer.is_pausing() {
            held_paused += 1;
            assert!(
                writes.iter().all(|w| w.pause),
                "at {} ms a release was written over the pacer's live pause: {writes:?}",
                t.at_ms
            );
            assert_eq!(t.pace.as_ref().map(|p| p["pause"].clone()), Some(serde_json::json!(true)), "at {} ms", t.at_ms);
        }
    }
    assert!(held_paused > 200, "the pacer must hold for most of the run, or nothing was tested");
    let names = thermal_event_names(&d);
    assert_eq!(names, vec!["DutyCycleEntered"], "the duty cycle engaged under the pacer and stayed");
    let battery: Vec<_> = d.battery_events().into_iter().map(|(_, e)| e).collect();
    assert!(
        matches!(battery.as_slice(), [BatteryEvent::Paused { .. }, BatteryEvent::Resumed { .. }]),
        "the battery paused and let go under the pacer: {battery:?}"
    );
    assert!(
        d.ticks().iter().any(|t| matches!(t.pacer, Some(crate::budget::PacerEvent::Resumed { .. }))),
        "the window must free, or the pacer's release is untested"
    );
    let last = d.pace().expect("pace file");
    assert_eq!(
        (last["pause"].as_bool(), last["reason"].as_str(), last["turn_delay_ms"].as_u64()),
        (Some(false), Some(crate::pace_file::THERMAL_DUTY_REASON), Some(15_000)),
        "the pacer's release hands the run back to the duty cycle in force: {last}"
    );
}


/// Deterministic (splitmix64), so the fuzz runs the same histories on every machine.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Critical rarely, since the breaker is terminal.
fn random_history(rng: &mut SplitMix, ticks: u64) -> String {
    let mut text = String::new();
    let mut left = ticks;
    while left > 0 {
        let n = (1 + rng.below(40)).min(left);
        left -= n;
        let thermal = match rng.below(100) {
            0..=29 => r#", "thermal": {"state": "nominal"}"#,
            30..=59 => r#", "thermal": {"state": "fair"}"#,
            60..=81 => r#", "thermal": {"state": "serious"}"#,
            82..=83 => r#", "thermal": {"state": "critical"}"#,
            _ => "",
        };
        let battery = match rng.below(5) {
            0 | 1 => r#", "battery": {"charge_pct": 45}"#,
            2 | 3 => r#", "battery": {"charge_pct": 80}"#,
            _ => "",
        };
        text.push_str(&format!("{{\"hold_ms\": {}{thermal}{battery}}}\n", n * DEFAULT_TICK_MS));
    }
    text
}

struct FuzzTick {
    at_ms: u64,
    before: [bool; 3],
    after: [bool; 3],
    writes: Vec<crate::pace_file::write_log::Write>,
    pace: Option<serde_json::Value>,
    duty_delay: Option<u64>,
}

/// A: no release while a writer held its pause; B and C: the file says pause iff a writer pauses; D: otherwise
/// the duty cycle's delay; E: a held pause was written within the staleness ceiling.
fn check_fuzz_tick(t: &FuzzTick, last_write_at: u64, ceiling_ms: u64, label: &str) {
    let held_throughout = (0..3).any(|i| t.before[i] && t.after[i]);
    let any_pausing = t.after.iter().any(|p| *p);
    let paused = t.pace.as_ref().is_some_and(|p| p["pause"] == serde_json::json!(true));
    let delay = t.pace.as_ref().and_then(|p| p["turn_delay_ms"].as_u64());
    let at = format!("{label} at {} ms (thermal, battery, pacer) {:?} -> {:?}", t.at_ms, t.before, t.after);
    assert!(!(held_throughout && t.writes.iter().any(|w| !w.pause)), "A: a release over a live pause, {at}: {:?}", t.writes);
    assert!(!any_pausing || paused, "B: a writer pauses but the file does not, {at}: {:?}", t.pace);
    assert!(any_pausing || !paused, "C: nobody pauses but the file does, {at}: {:?}", t.pace);
    assert!(any_pausing || delay == t.duty_delay, "D: turn delay {delay:?}, duty cycle {:?}, {at}", t.duty_delay);
    assert!(!any_pausing || t.at_ms - last_write_at < ceiling_ms, "E: a held pause went stale, {at}, last write {last_write_at} ms");
}

/// Counted so the fuzz cannot quietly stop meeting the overlaps it exists for.
fn fuzz_overlaps(t: &FuzzTick, seen: &mut std::collections::BTreeMap<&'static str, u64>) {
    let [thermal, battery, pacer] = t.after;
    let duty = t.duty_delay.is_some();
    let battery_let_go = t.before[1] && !battery;
    for (name, hit) in [
        ("duty cycle under a battery pause", duty && battery),
        ("duty cycle under a pacer pause", duty && pacer),
        ("thermal pause over a battery pause", thermal && battery),
        ("thermal pause over a pacer pause", thermal && pacer),
        ("battery pause beside a pacer pause", battery && pacer),
        ("battery release under a pacer pause", battery_let_go && pacer),
        ("battery release into a duty cycle", battery_let_go && duty && !pacer && !thermal),
    ] {
        if hit {
            *seen.entry(name).or_default() += 1;
        }
    }
}

fn fuzz_one(
    seed: u64,
    cfg: &ThermalGovernorConfig,
    with_pacer: bool,
    ticks: u64,
    seen: &mut std::collections::BTreeMap<&'static str, u64>,
) {
    use crate::budget::tests::{solo_caller, T0};
    let label = format!("seed {seed}, max_pause_ms {}, tier4 {}, pacer {with_pacer}", cfg.max_pause_ms, cfg.tier4_enabled);
    let mut rng = SplitMix(seed);
    let out = out_dir();
    let pair = GovernorPair::new(ThermalGovernor::new(cfg.clone()), battery_at_floor_50(cfg.max_pause_ms));
    let mut d = ScenarioDriver::new(source(&random_history(&mut rng, ticks)), pair, out.path());
    let (mut pacer, env) = full_then_free_window();
    let caller = solo_caller();
    let ceiling_ms = if cfg.max_pause_ms == 0 { darkmux_types::config_access::THERMAL_MAX_PAUSE_MS_DEFAULT } else { cfg.max_pause_ms };
    let (mut full, mut last_write_at) = (true, 0);
    crate::pace_file::write_log::take(out.path());
    for _ in 0..ticks {
        if rng.below(25) == 0 {
            full = !full;
            env.at(if full { T0 } else { T0 + 86_400 + 1 });
        }
        let states = |d: &ScenarioDriver, p: &crate::budget::BudgetPacer| {
            [d.pair().thermal.is_pausing(), d.pair().battery.is_pacing(), with_pacer && p.is_pausing()]
        };
        let before = states(&d, &pacer);
        let (at_ms, pace) = {
            let t = if with_pacer { d.tick_beside_pacer(&mut pacer, &caller, &env) } else { d.tick() };
            (t.at_ms, t.pace.clone())
        };
        let writes = crate::pace_file::write_log::take(out.path());
        if !writes.is_empty() {
            last_write_at = at_ms;
        }
        let duty_delay = d.pair().thermal.duty_cycle().map(|(ms, _)| ms);
        let t = FuzzTick { at_ms, before, after: states(&d, &pacer), writes, pace, duty_delay };
        check_fuzz_tick(&t, last_write_at, ceiling_ms, &label);
        fuzz_overlaps(&t, seen);
    }
}

/// The reviewer's fuzz of PR #3638, on fixed seeds so the run is the same on every machine.
#[test]
fn every_tick_of_random_histories_keeps_the_pace_file_rule() {
    let configs = [
        shipped_defaults(),
        ThermalGovernorConfig { tier4_enabled: false, ..shipped_defaults() },
        ThermalGovernorConfig { max_pause_ms: 3_600_000, ..shipped_defaults() },
    ];
    let mut seen = std::collections::BTreeMap::new();
    for seed in 0..FUZZ_SEEDS {
        for cfg in &configs {
            for with_pacer in [false, true] {
                fuzz_one(seed, cfg, with_pacer, FUZZ_TICKS, &mut seen);
            }
        }
    }
    assert_eq!(seen.len(), 7, "every overlap must be met, or part of the rule went untested: {seen:?}");
    assert!(seen.values().all(|n| *n >= 3), "each overlap must be met more than by accident: {seen:?}");
}

const FUZZ_SEEDS: u64 = 40;
const FUZZ_TICKS: u64 = 400;
