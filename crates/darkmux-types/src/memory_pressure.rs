//! Memory pressure as a gate: refuse a start while the machine is in trouble, stop darkmux's own start
//! if it turns critical. The kernel's level and the compressor decide; swap is named only. Why: #3541.

use crate::config::PressureGate;
use darkmux_platform::{MemoryPressure, PressureLevel};

/// The compressor's fullness (percent of its limit) read as critical: a chosen margin below the kernel's
/// 98% and the panic's 97%. Why: #3541.
pub const COMPRESSOR_NEAR_LIMIT_PCT: u8 = 90;

/// The compressor's segments (percent of their limit) read as at least warning, for a kernel level that
/// lags. Why: #3541.
pub const COMPRESSOR_SEGMENTS_FILLING_PCT: u8 = 70;

/// The worst of the kernel's level and the two compressor readings; `None` when it has none of them.
pub fn level(reading: &MemoryPressure) -> Option<PressureLevel> {
    let from = |pct: Option<u8>, at: u8, then: PressureLevel| pct.map(|pct| if pct >= at { then } else { PressureLevel::Normal });
    let compressor = from(reading.compressor_pct, COMPRESSOR_NEAR_LIMIT_PCT, PressureLevel::Critical);
    let segments = from(reading.compressor_segments_pct, COMPRESSOR_SEGMENTS_FILLING_PCT, PressureLevel::Warning);
    [reading.level, compressor, segments].into_iter().flatten().max()
}

/// The reading in a sentence's worth of words, every figure it has.
pub fn describe(reading: &MemoryPressure) -> String {
    let mut parts = Vec::new();
    if let Some(l) = reading.level {
        parts.push(format!("the kernel reports `{}` memory pressure", word(l)));
    }
    if let Some(pct) = reading.compressor_pct {
        parts.push(format!("the compressor is at {pct}% of its limit"));
    }
    if let Some(pct) = reading.compressor_segments_pct {
        parts.push(format!("its segments at {pct}% of their limit"));
    }
    if let Some(used) = reading.swap_used_bytes {
        parts.push(format!("{:.1} GiB of swap is in use", used as f64 / f64::from(1u32 << 30)));
    }
    if parts.is_empty() {
        return "no memory pressure figure could be read".to_string();
    }
    parts.join(", ")
}

fn word(level: PressureLevel) -> &'static str {
    match level {
        PressureLevel::Normal => "normal",
        PressureLevel::Warning => "warning",
        PressureLevel::Critical => "critical",
    }
}

/// Why a start or load is refused under `gate`; `None` when it may go ahead or nothing was read.
pub fn refuses_start(gate: PressureGate, reading: Option<&MemoryPressure>) -> Option<String> {
    let at = match gate {
        PressureGate::Warning => PressureLevel::Warning,
        PressureGate::Critical => PressureLevel::Critical,
        PressureGate::Off => return None,
    };
    let reading = reading?;
    let now = level(reading)?;
    (now >= at).then(|| {
        format!(
            "this machine's memory is already under pressure ({}), so darkmux starts and loads nothing until it \
             eases; runtime.memory.pressure_gate is `{}`",
            describe(reading),
            gate.as_str()
        )
    })
}

/// Why a start under way is stopped: the pressure turned critical. Never under `off`.
pub fn stops_start(gate: PressureGate, reading: Option<&MemoryPressure>) -> Option<String> {
    if gate == PressureGate::Off {
        return None;
    }
    let reading = reading?;
    (level(reading)? >= PressureLevel::Critical).then(|| describe(reading))
}

/// An unknown value is refused at every dispatching preflight (contract 9).
pub fn configured_gate() -> PressureGate {
    crate::config_access::memory_pressure_gate().unwrap_or(PressureGate::Warning)
}

/// This machine's reading now.
pub fn read() -> Option<MemoryPressure> {
    darkmux_platform::current().memory_pressure()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(level: Option<PressureLevel>, compressor_pct: Option<u8>) -> MemoryPressure {
        MemoryPressure { level, compressor_pct, compressor_segments_pct: compressor_pct, swap_used_bytes: Some(24 << 30), swap_free_bytes: Some(1 << 30) }
    }

    /// The panic's own reading: the compressor at 97% of its limit is
    /// critical even where the kernel's level has not caught up.
    #[test]
    fn a_compressor_near_its_limit_is_critical_whatever_the_level_says() {
        assert_eq!(level(&at(Some(PressureLevel::Normal), Some(97))), Some(PressureLevel::Critical));
        assert_eq!(level(&at(None, Some(COMPRESSOR_NEAR_LIMIT_PCT))), Some(PressureLevel::Critical));
        assert_eq!(level(&at(Some(PressureLevel::Warning), Some(COMPRESSOR_NEAR_LIMIT_PCT - 1))), Some(PressureLevel::Warning));
        assert_eq!(level(&at(None, Some(10))), Some(PressureLevel::Normal));
        assert_eq!(level(&at(None, None)), None, "swap alone decides nothing");
    }

    /// The kernel's level can lag: segments at 70% read as warning, which refuses a start but stops none.
    #[test]
    fn compressor_segments_filling_read_as_warning_whatever_the_level_says() {
        let segments = |pct: u8| MemoryPressure {
            level: Some(PressureLevel::Normal),
            compressor_segments_pct: Some(pct),
            compressor_pct: Some(pct),
            ..Default::default()
        };
        assert_eq!(level(&segments(75)), Some(PressureLevel::Warning));
        assert_eq!(level(&segments(COMPRESSOR_SEGMENTS_FILLING_PCT)), Some(PressureLevel::Warning));
        assert_eq!(level(&segments(COMPRESSOR_SEGMENTS_FILLING_PCT - 1)), Some(PressureLevel::Normal));
        assert_eq!(level(&segments(COMPRESSOR_NEAR_LIMIT_PCT)), Some(PressureLevel::Critical), "90% is still critical");
        let only_segments = MemoryPressure { compressor_segments_pct: Some(75), ..Default::default() };
        assert_eq!(level(&only_segments), Some(PressureLevel::Warning), "with no level read at all");
        let said = refuses_start(PressureGate::Warning, Some(&segments(75))).expect("the default gate refuses");
        assert!(said.contains("segments at 75% of their limit"), "the figure that decided is named: {said}");
        assert!(refuses_start(PressureGate::Critical, Some(&segments(75))).is_none());
        assert!(stops_start(PressureGate::Warning, Some(&segments(75))).is_none(), "warning never stops a start");
    }

    #[test]
    fn each_gate_refuses_from_its_own_level_and_names_the_reading() {
        let warning = at(Some(PressureLevel::Warning), Some(40));
        let critical = at(Some(PressureLevel::Critical), Some(97));
        let normal = at(Some(PressureLevel::Normal), Some(5));
        let said = refuses_start(PressureGate::Warning, Some(&warning)).expect("warning refuses at warning");
        for part in ["`warning` memory pressure", "40% of its limit", "24.0 GiB of swap", "runtime.memory.pressure_gate is `warning`"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(refuses_start(PressureGate::Warning, Some(&critical)).is_some());
        assert!(refuses_start(PressureGate::Warning, Some(&normal)).is_none());
        assert!(refuses_start(PressureGate::Critical, Some(&warning)).is_none(), "the critical gate lets warning through");
        assert!(refuses_start(PressureGate::Critical, Some(&critical)).is_some());
        assert!(refuses_start(PressureGate::Off, Some(&critical)).is_none());
    }

    /// Pressure nothing could read is not a refusal: it would refuse every
    /// start on a platform with no reader.
    #[test]
    fn an_unread_pressure_never_refuses_or_stops() {
        assert!(refuses_start(PressureGate::Warning, None).is_none());
        assert!(refuses_start(PressureGate::Warning, Some(&at(None, None))).is_none());
        assert!(stops_start(PressureGate::Warning, None).is_none());
    }

    #[test]
    fn a_start_is_stopped_only_at_critical_and_never_with_the_gate_off() {
        let critical = at(Some(PressureLevel::Critical), None);
        let warning = at(Some(PressureLevel::Warning), Some(50));
        assert!(stops_start(PressureGate::Warning, Some(&critical)).unwrap().contains("`critical`"));
        assert!(stops_start(PressureGate::Critical, Some(&critical)).is_some());
        assert!(stops_start(PressureGate::Warning, Some(&warning)).is_none());
        assert!(stops_start(PressureGate::Warning, Some(&at(Some(PressureLevel::Normal), Some(93)))).is_some());
        assert!(stops_start(PressureGate::Off, Some(&critical)).is_none());
    }
}
