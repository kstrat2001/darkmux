//! Mission pre-flight: power-posture warnings, the thermal refusal and the battery floor, read through `darkmux doctor`'s probe.
//! Known gap: the `sleep_assertion` field on the mission start record is deferred. Why: #2112, #2138.

use anyhow::{bail, Result};
use darkmux_crew::host_probe::{power_posture, BatterySample};
use darkmux_crew::power_policy::{self, PowerPolicyConfig, StartDecision};
use darkmux_types::style;

fn force_requested(params: &[String]) -> bool {
    params.iter().any(|p| matches!(p.split_once('='), Some(("force", v)) if v.eq_ignore_ascii_case("true")))
}

/// Samples via `sample_for_preflight`, which skips the ~0.8s `pmset -g log` scan below fair. Why: #2112.
pub fn check_power_posture(params: &[String]) -> Result<()> {
    let force = force_requested(params);
    let p = power_posture::sample_for_preflight();
    evaluate(&p, force)?;
    // The in-process battery probe, not `battery_pct`: only it tells no battery from a failed spawn.
    // `read` only: a one-shot gate must not advance a scenario's cursor. Why: #2706, #2779.
    evaluate_battery_floor(
        darkmux_crew::host_source::current().read().battery.as_ref(),
        &PowerPolicyConfig::from_env(),
        force,
    )
}

/// `battery: None` (no battery) always proceeds; that rule lives in `power_policy::start_decision`. Why: #2706.
fn evaluate_battery_floor(
    battery: Option<&BatterySample>,
    cfg: &PowerPolicyConfig,
    force: bool,
) -> Result<()> {
    let StartDecision::Refuse(refusal) = power_policy::start_decision(battery, cfg) else {
        return Ok(());
    };
    if force {
        eprintln!(
            "{}",
            style::warn(&format!(
                "--force set: starting anyway at {}% battery ({} is {}%)",
                refusal.observed_pct,
                power_policy::FLOOR_FIELD,
                refusal.floor_pct
            ))
        );
        return Ok(());
    }
    bail!("{}", refusal.message());
}

fn evaluate(p: &power_posture::PowerPosture, force: bool) -> Result<()> {
    if let Some(power_posture::PowerSource::Battery) = p.source {
        let pct = p.battery_pct.map(|n| format!(" ({n}%)")).unwrap_or_default();
        eprintln!(
            "{}",
            style::warn(&format!(
                "on battery power{pct} — sustained local dispatch throttles and drains the battery"
            ))
        );
    }
    if p.low_power_mode == Some(true) {
        eprintln!("{}", style::warn("Low Power Mode is on — local inference throughput is roughly halved"));
    }

    // A `None` severity never refuses. Why: #2112.
    let severity = power_posture::severity(p);
    if let (Some(t), Some(sev)) = (&p.thermal, severity) {
        if sev >= 1 {
            eprintln!(
                "{}",
                style::warn(&format!("thermal state: {} (CPU speed capped at {}%)", t.state, t.cpu_speed_limit_pct))
            );
        }
    }

    // Scanned only at fair or worse, or on battery or Low Power Mode: a cooled, plugged-in machine's recent
    // emergency is reported by `darkmux doctor`, not here. Why: #2112.
    if let Some(e) = &p.recent_thermal_emergency {
        if e.within_24h {
            eprintln!(
                "{}",
                style::warn(&format!(
                    "a thermal-emergency forced sleep occurred at {} — within the last 24h",
                    e.at
                ))
            );
        }
    }

    if severity.unwrap_or(0) >= 2 {
        let state_name = p.thermal.as_ref().map(|t| t.state.as_str()).unwrap_or("unknown");
        if force {
            eprintln!(
                "{}",
                style::warn(&format!("--force set: starting anyway despite thermal state \"{state_name}\""))
            );
            return Ok(());
        }
        // Names the real commands that accept `--force`. Why: #2112.
        bail!(
            "refusing to start: thermal state is \"{state_name}\": this machine is already thermally \
             stressed and a sustained mission would make it worse. Run `darkmux mission launch <config-id> \
             --force` (or `darkmux mission launch crawl --force`) to start anyway, or let the machine \
             cool first."
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn force_requested_reads_the_synthetic_param() {
        assert!(force_requested(&["force=true".to_string()]));
        assert!(!force_requested(&["force=false".to_string()]));
        assert!(!force_requested(&["dry_run=true".to_string()]));
        assert!(!force_requested(&[]));
    }

    #[test]
    fn force_requested_is_case_insensitive_on_the_value() {
        assert!(force_requested(&["force=TRUE".to_string()]));
    }


    use darkmux_crew::host_probe::power_posture::PowerPosture;
    use darkmux_crew::host_probe::thermal::ThermalSample;

    fn posture_at(state: Option<&str>) -> PowerPosture {
        PowerPosture {
            source: None,
            battery_pct: None,
            low_power_mode: None,
            low_power_mode_unreadable: false,
            thermal: state.map(|s| ThermalSample { state: s.into(), cpu_speed_limit_pct: 100 }),
            recent_thermal_emergency: None,
            thermal_log_unreadable: false,
        }
    }

    #[test]
    fn nominal_and_fair_never_refuse_regardless_of_force() {
        for state in ["nominal", "fair"] {
            for force in [false, true] {
                assert!(
                    evaluate(&posture_at(Some(state)), force).is_ok(),
                    "state={state} force={force} must not refuse"
                );
            }
        }
    }

    #[test]
    fn serious_and_critical_refuse_without_force() {
        for state in ["serious", "critical"] {
            let err = evaluate(&posture_at(Some(state)), false)
                .expect_err(&format!("state={state} without --force must refuse"));
            assert!(err.to_string().contains(state), "{err}");
        }
    }

    #[test]
    fn serious_and_critical_proceed_with_force() {
        for state in ["serious", "critical"] {
            assert!(evaluate(&posture_at(Some(state)), true).is_ok(), "state={state} with --force must proceed");
        }
    }

    #[test]
    fn an_unrecognized_future_thermal_state_refuses_like_critical() {
        assert!(evaluate(&posture_at(Some("apocalyptic")), false).is_err());
        assert!(evaluate(&posture_at(Some("apocalyptic")), true).is_ok());
    }

    #[test]
    fn no_thermal_sample_at_all_never_refuses() {
        // An unreadable thermal state must stay below the refusal floor.
        assert!(evaluate(&posture_at(None), false).is_ok());
    }

    #[test]
    fn the_refusal_message_names_the_real_recovery_commands() {
        let err = evaluate(&posture_at(Some("critical")), false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("mission launch <config-id> --force"), "{msg}");
        assert!(msg.contains("mission launch crawl --force"), "{msg}");
    }

    // The battery-charge gate. Why: #2706.

    fn power_cfg(floor: u8, refuse_start: bool) -> PowerPolicyConfig {
        PowerPolicyConfig {
            min_battery_pct: floor,
            refuse_start_below_min: refuse_start,
            // Irrelevant to the start decision; the two knobs are separate.
            pause_running_below_min: true,
        }
    }

    fn battery_at(pct: u8) -> BatterySample {
        BatterySample { charge_pct: pct, on_ac: false, charging: false, state: darkmux_crew::host_probe::ChargeState::Discharging, minutes_to_empty: Some(90) }
    }

    #[test]
    fn a_machine_with_no_battery_is_never_gated_by_the_pre_flight() {
        // The always-on hub is a desktop: absence read as 0% would refuse every launch there.
        for floor in [0, 50, 100] {
            assert!(
                evaluate_battery_floor(None, &power_cfg(floor, true), false).is_ok(),
                "floor={floor}: a machine with no battery must start"
            );
        }
    }

    #[test]
    fn the_pre_flight_gate_is_live_so_no_battery_is_inertness_not_a_dead_gate() {
        // Absence read as 100% would disable the gate; the same config refuses a real low reading.
        let cfg = power_cfg(50, true);
        assert!(evaluate_battery_floor(None, &cfg, false).is_ok());
        assert!(
            evaluate_battery_floor(Some(&battery_at(49)), &cfg, false).is_err(),
            "the gate must actually refuse here, or the `None` case above proves nothing"
        );
    }

    #[test]
    fn the_pre_flight_gate_refuses_below_the_floor_and_starts_at_or_above_it() {
        let cfg = power_cfg(50, true);
        assert!(evaluate_battery_floor(Some(&battery_at(49)), &cfg, false).is_err(), "one below refuses");
        assert!(evaluate_battery_floor(Some(&battery_at(50)), &cfg, false).is_ok(), "exactly at the floor starts");
        assert!(evaluate_battery_floor(Some(&battery_at(51)), &cfg, false).is_ok(), "one above starts");
    }

    #[test]
    fn the_start_policy_switched_off_lets_a_drained_machine_start() {
        assert!(evaluate_battery_floor(Some(&battery_at(2)), &power_cfg(50, false), false).is_ok());
    }

    #[test]
    fn force_starts_below_the_floor_the_same_way_it_does_past_a_thermal_refusal() {
        assert!(evaluate_battery_floor(Some(&battery_at(2)), &power_cfg(50, true), true).is_ok());
    }

    #[test]
    fn the_battery_refusal_names_the_charge_the_floor_and_the_field_that_decided() {
        let err = evaluate_battery_floor(Some(&battery_at(31)), &power_cfg(50, true), false)
            .expect_err("31% below a floor of 50 must refuse");
        let msg = err.to_string();
        assert!(msg.contains("31%"), "{msg}");
        assert!(msg.contains("50%"), "{msg}");
        assert!(msg.contains(power_policy::FLOOR_FIELD), "{msg}");
        assert!(msg.contains(power_policy::START_POLICY_FIELD), "{msg}");
    }

    #[test]
    fn the_pre_flight_calls_the_battery_gate_at_all() {
        // Wiring no behavioral test reaches, so a source check. Why: #2112.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(root.join("src/preflight.rs")).expect("read source");
        // Production half only: the test quotes the strings it looks for. Why: #2779.
        let production = text.split("#[cfg(test)]").next().expect("split always yields one part");
        assert!(
            // Two substrings, not one spanning a line break, so a reflow does not fail it.
            production.contains("evaluate_battery_floor(")
                && production.contains("host_source::current().read().battery.as_ref()"),
            "check_power_posture must actually call the battery gate with the resolved host source"
        );
    }

    // A source check: no behavioral test reaches this wiring. Why: #2112.
    #[test]
    fn all_long_running_entry_points_call_the_preflight_and_hold_a_sleep_assertion() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let path = "src/mission_launch.rs";
        let text = std::fs::read_to_string(root.join(path)).expect("read source");
        assert!(
            text.contains("preflight::check_power_posture(params)"),
            "{path} must call the power-posture pre-flight"
        );
        assert!(text.contains("SleepAssertion::hold("), "{path} must hold a sleep assertion");
    }
}
