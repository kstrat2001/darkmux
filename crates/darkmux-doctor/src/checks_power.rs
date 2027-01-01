//! Reads the probe `src/preflight.rs` reads before a mission, so the two never disagree. Never `Fail`:
//! refusing is the mission launcher's job: #2112.

use crate::{Check, Status};
use darkmux_crew::host_probe::power_posture::{self, PowerPosture, PowerSource};

pub fn check_power_posture() -> Check {
    // `is_macos` is an argument so both branches are testable on any host.
    describe(power_posture::sample(), cfg!(target_os = "macos"))
}

/// On a Mac, a reading with every field `None` is a failed probe and warns; on any other host there is
/// nothing to probe, so it passes: #1665.
fn describe(p: PowerPosture, is_macos: bool) -> Check {
    let name = "power posture";

    if p.source.is_none() && p.thermal.is_none() && p.low_power_mode.is_none() {
        return if is_macos {
            Check {
                name: name.into(),
                status: Status::Warn,
                message: "power/thermal state could not be read — pmset failed, exited \
                          non-zero, or returned output darkmux doesn't recognize"
                    .into(),
                hint: Some(
                    "darkmux could not verify power or thermal state on this Mac — treat it \
                     as UNKNOWN, not healthy. Try `pmset -g ps` by hand to see what's wrong."
                        .into(),
                ),
            }
        } else {
            Check {
                name: name.into(),
                status: Status::Pass,
                message: "n/a (not macOS)".into(),
                hint: None,
            }
        };
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut facts: Vec<String> = Vec::new();

    match (p.source, p.battery_pct) {
        (Some(PowerSource::Battery), Some(pct)) => warnings.push(format!("on battery ({pct}%)")),
        (Some(PowerSource::Battery), None) => warnings.push("on battery".into()),
        (Some(PowerSource::Ac), Some(pct)) => facts.push(format!("AC power ({pct}%)")),
        (Some(PowerSource::Ac), None) => facts.push("AC power".into()),
        // Some other field was read, so this is a partial probe failure, not nothing to report: #1665.
        (None, _) if is_macos => warnings.push("power source: unreadable (pmset unrecognized)".into()),
        (None, _) => {}
    }

    match p.low_power_mode {
        Some(true) => warnings.push("Low Power Mode on".into()),
        Some(false) => facts.push("Low Power Mode off".into()),
        // Warns only when `pmset -g` failed: a healthy Mac without the feature reports no key: #1665.
        None if is_macos && p.low_power_mode_unreadable => {
            warnings.push("Low Power Mode: unreadable (pmset unrecognized)".into())
        }
        None if is_macos => facts.push("Low Power Mode: not supported on this Mac".into()),
        None => {}
    }

    let mut thermal_serious_or_worse = false;
    if let Some(t) = &p.thermal {
        // Severity is decided once, in `power_posture::severity`. It is never `None` for a sampled `thermal`; the
        // `unwrap_or(true)` below only errs toward a warning: #2112.
        let sev = power_posture::severity(&p);
        let fair_or_worse = sev.map(|i| i >= 1).unwrap_or(true);
        thermal_serious_or_worse = sev.map(|i| i >= 2).unwrap_or(true);
        let entry = format!("thermal {} (cap {}%)", t.state, t.cpu_speed_limit_pct);
        if fair_or_worse {
            warnings.push(entry);
        } else {
            facts.push(entry);
        }
    } else if p.source.is_some() || p.low_power_mode.is_some() {
        // An Intel Mac: said, so it does not read as nothing to report: #2112.
        facts.push("thermal: unreadable on this Mac".into());
    }

    match emergency_entry(&p) {
        Ok(fact) => facts.push(fact),
        Err(warning) => warnings.push(warning),
    }

    let status = if warnings.is_empty() { Status::Pass } else { Status::Warn };
    let message = if warnings.is_empty() {
        facts.join("; ")
    } else {
        format!("{} — {}", warnings.join("; "), facts.join("; "))
    };

    // What to do, not what is slow, with no internal jargon.
    let hint = (!warnings.is_empty()).then(|| {
        let mut remedies: Vec<&str> = Vec::new();
        if matches!(p.source, Some(PowerSource::Battery)) {
            remedies.push("plug in");
        }
        if p.low_power_mode == Some(true) {
            remedies.push("turn Low Power Mode off");
        }
        if thermal_serious_or_worse {
            remedies.push("let the machine cool before starting a long mission");
        } else if p.thermal.as_ref().is_some_and(|t| t.state != "nominal") {
            remedies.push("let the machine cool");
        }
        // Whatever the thermal state now: a machine that has cooled since still needs this remedy: #2112.
        remedies.extend(emergency_remedy(&p));
        let mut lines = vec![format!("{}.", remedies.join("; "))];
        if thermal_serious_or_worse {
            lines.push(
                "`mission launch`/`crawl` refuses to start at this thermal state unless \
                 `--force` is passed."
                    .to_string(),
            );
        }
        lines.join(" ")
    });

    Check { name: name.into(), status, message, hint }
}

/// `Err` is a warning. A log that could not be read is unknown, never "none". Why: #3782.
fn emergency_entry(p: &PowerPosture) -> Result<String, String> {
    match &p.recent_thermal_emergency {
        Some(e) if e.within_24h => Err(format!("thermal emergency at {}", e.at)),
        Some(e) => Ok(format!("last thermal emergency at {} (>24h ago)", e.at)),
        None if p.thermal_log_unreadable => {
            Err("recent thermal emergencies: unknown (`pmset -g log` could not be read)".into())
        }
        None => Ok("no recent thermal emergency".into()),
    }
}

fn emergency_remedy(p: &PowerPosture) -> Option<&'static str> {
    if p.recent_thermal_emergency.as_ref().is_some_and(|e| e.within_24h) {
        return Some("improve airflow before a sustained mission — a thermal-emergency forced sleep happened within the last 24h");
    }
    p.thermal_log_unreadable.then_some("run `pmset -g log | tail` to see why it fails")
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_crew::host_probe::power_posture::ThermalEmergency;
    use darkmux_crew::host_probe::thermal::ThermalSample;

    fn base() -> PowerPosture {
        PowerPosture {
            source: Some(PowerSource::Ac),
            battery_pct: Some(100),
            low_power_mode: Some(false),
            low_power_mode_unreadable: false,
            thermal: Some(ThermalSample { state: "nominal".into(), cpu_speed_limit_pct: 100 }),
            recent_thermal_emergency: None,
            thermal_log_unreadable: false,
        }
    }

    #[test]
    fn a_healthy_reading_passes() {
        let c = describe(base(), true);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("AC power"), "{}", c.message);
        assert!(c.hint.is_none());
    }

    #[test]
    fn battery_warns_with_percent() {
        let mut p = base();
        p.source = Some(PowerSource::Battery);
        p.battery_pct = Some(42);
        let c = describe(p, true);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("on battery (42%)"), "{}", c.message);
    }

    #[test]
    fn low_power_mode_warns() {
        let mut p = base();
        p.low_power_mode = Some(true);
        let c = describe(p, true);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("Low Power Mode on"), "{}", c.message);
    }

    #[test]
    fn thermal_fair_warns_but_does_not_claim_a_mission_would_refuse() {
        let mut p = base();
        p.thermal = Some(ThermalSample { state: "fair".into(), cpu_speed_limit_pct: 80 });
        let c = describe(p, true);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("thermal fair (cap 80%)"), "{}", c.message);
        let hint = c.hint.expect("warn carries a hint");
        assert!(!hint.contains("refuses to start"), "fair is not refuse-worthy: {hint}");
    }

    #[test]
    fn thermal_nominal_does_not_warn() {
        let p = base();
        let c = describe(p, true);
        assert_eq!(c.status, Status::Pass);
    }

    #[test]
    fn thermal_serious_warns_and_names_the_mission_refusal() {
        let mut p = base();
        p.thermal = Some(ThermalSample { state: "serious".into(), cpu_speed_limit_pct: 40 });
        let c = describe(p, true);
        assert_eq!(c.status, Status::Warn);
        let hint = c.hint.expect("warn carries a hint");
        assert!(hint.contains("refuses to start"), "{hint}");
    }

    #[test]
    fn recent_thermal_emergency_warns_and_names_the_timestamp() {
        let mut p = base();
        p.recent_thermal_emergency =
            Some(ThermalEmergency { at: "2026-08-29 23:16:05 +0800".into(), within_24h: true });
        let c = describe(p, true);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("2026-08-29 23:16:05 +0800"), "{}", c.message);
    }

    /// Why: #3782.
    #[test]
    fn an_unread_log_is_unknown_never_no_emergency() {
        let mut p = base();
        p.thermal_log_unreadable = true;
        let c = describe(p, true);
        assert_eq!(c.status, Status::Warn);
        assert!(c.message.contains("unknown") && !c.message.contains("no recent thermal emergency"), "{}", c.message);
        assert!(c.hint.expect("warn carries a hint").contains("pmset -g log"));
    }

    #[test]
    fn stale_thermal_emergency_beyond_24h_does_not_warn() {
        let mut p = base();
        p.recent_thermal_emergency =
            Some(ThermalEmergency { at: "2026-08-01 23:16:05 +0800".into(), within_24h: false });
        let c = describe(p, true);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains(">24h ago"), "{}", c.message);
    }

    #[test]
    fn thermal_unreadable_is_named_rather_than_silently_omitted() {
        // An Intel Mac: only thermal is unreadable. Why: #2112.
        let mut p = base();
        p.thermal = None;
        let c = describe(p, true);
        assert!(c.message.contains("thermal: unreadable on this Mac"), "{}", c.message);
    }

    #[test]
    fn hint_text_is_imperative_and_names_no_jargon() {
        let mut p = base();
        p.source = Some(PowerSource::Battery);
        p.low_power_mode = Some(true);
        let c = describe(p, true);
        let hint = c.hint.expect("warn carries a hint");
        assert!(hint.contains("plug in"), "{hint}");
        assert!(hint.contains("turn Low Power Mode off"), "{hint}");
        assert!(!hint.to_ascii_lowercase().contains("ane"), "no ANE jargon: {hint}");
    }

    #[test]
    fn an_emergency_only_warning_still_carries_a_non_empty_remedy() {
        // The one warning where no other remedy fires: the hint must not be a bare ".".
        let mut p = base();
        p.recent_thermal_emergency =
            Some(ThermalEmergency { at: "2026-08-29 23:16:05 +0800".into(), within_24h: true });
        let c = describe(p, true);
        let hint = c.hint.expect("warn carries a hint");
        assert_ne!(hint.trim(), ".", "empty remedy list must not render as a bare period: {hint}");
        assert!(hint.contains("airflow"), "{hint}");
    }

    #[test]
    fn the_airflow_remedy_survives_alongside_the_cool_down_remedy() {
        // Both remedies must show. Why: #2112.
        let mut p = base();
        p.thermal = Some(ThermalSample { state: "fair".into(), cpu_speed_limit_pct: 80 });
        p.recent_thermal_emergency =
            Some(ThermalEmergency { at: "2026-08-29 23:16:05 +0800".into(), within_24h: true });
        let c = describe(p, true);
        let hint = c.hint.expect("warn carries a hint");
        assert!(hint.contains("let the machine cool"), "{hint}");
        assert!(hint.contains("airflow"), "{hint}");
    }

    fn all_none() -> PowerPosture {
        PowerPosture {
            source: None,
            battery_pct: None,
            low_power_mode: None,
            // `pmset -g` itself failed.
            low_power_mode_unreadable: true,
            thermal: None,
            recent_thermal_emergency: None,
            thermal_log_unreadable: false,
        }
    }

    /// Why: #1665.
    #[test]
    fn no_sources_on_a_non_macos_host_reads_as_a_clean_not_applicable_pass() {
        let c = describe(all_none(), false);
        assert_eq!(c.status, Status::Pass);
        assert!(c.message.contains("n/a"), "{}", c.message);
        assert!(c.message.contains("not macOS"), "{}", c.message);
    }

    /// Why: #1665.
    #[test]
    fn no_sources_on_a_macos_host_is_an_unverifiable_warn_not_a_silent_pass() {
        let c = describe(all_none(), true);
        assert_eq!(
            c.status,
            Status::Warn,
            "an unreadable probe on a real Mac must not read as healthy: {c:?}"
        );
        assert!(c.message.contains("could not be read"), "{}", c.message);
        assert!(!c.message.contains("non-macOS"), "must not blame the OS on an actual Mac: {}", c.message);
        let hint = c.hint.expect("an unverifiable reading must carry a hint");
        assert!(hint.to_ascii_uppercase().contains("UNKNOWN"), "{hint}");
    }

    /// Why: #1665.
    #[test]
    fn a_partial_probe_failure_on_macos_is_named_not_silently_dropped() {
        let mut p = base();
        p.source = None;
        p.battery_pct = None;
        let c = describe(p, true);
        assert_eq!(c.status, Status::Warn, "{c:?}");
        assert!(c.message.contains("power source: unreadable"), "{}", c.message);
    }

    /// `pmset -g` itself failed to run. Why: #1665.
    #[test]
    fn low_power_mode_read_failure_on_macos_is_named_not_silently_dropped() {
        let mut p = base();
        p.low_power_mode = None;
        p.low_power_mode_unreadable = true;
        let c = describe(p, true);
        assert_eq!(c.status, Status::Warn, "{c:?}");
        assert!(c.message.contains("Low Power Mode: unreadable"), "{}", c.message);
    }

    /// `pmset -g` ran, but neither the `lowpowermode` nor the `powermode` key appeared. Why: #1665.
    #[test]
    fn low_power_mode_absent_on_a_mac_without_the_feature_is_healthy_not_a_warn() {
        let mut p = base();
        p.low_power_mode = None;
        p.low_power_mode_unreadable = false;
        let c = describe(p, true);
        assert_eq!(c.status, Status::Pass, "a healthy Mac without LPM support must not warn: {c:?}");
        assert!(
            !c.message.to_ascii_lowercase().contains("unreadable"),
            "must not call a successful-but-key-absent read \"unreadable\": {}",
            c.message
        );
    }

    /// There is no `pmset` there to have failed.
    #[test]
    fn a_partial_gap_on_non_macos_stays_silent() {
        let mut p = base();
        p.source = None;
        p.battery_pct = None;
        let c = describe(p, false);
        assert!(!c.message.contains("unreadable"), "{}", c.message);
    }

    /// Reads this file's source: every other test passes `is_macos` itself, so a literal in the wiring would
    /// leave them green: #1665.
    #[test]
    fn check_power_posture_wires_the_real_os_flag_not_a_literal() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/checks_power.rs");
        let text = std::fs::read_to_string(&path).expect("read source");
        assert!(
            text.contains("describe(power_posture::sample(), cfg!(target_os = \"macos\"))"),
            "check_power_posture() must wire the REAL target_os flag into `describe`, not a \
             hardcoded bool — a hardcoded `true` warns every non-Mac CI host, a hardcoded \
             `false` makes MUST FIX 1's fix inert on every real Mac"
        );
    }
}
