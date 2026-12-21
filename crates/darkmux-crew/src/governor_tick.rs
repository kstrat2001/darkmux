//! (#2779) The per-tick seam of both governors: thermal ticks first, the battery stand-down gates on `is_pausing`,
//! both share one `elapsed_ms`, and no release is written over a live pause (`pace_file`'s module doc). Why: #2774.

use crate::host_source::HostReading;
use crate::power_policy::{BatteryEvent, BatteryGovernor};
use crate::thermal_governor::{ThermalEvent, ThermalGovernor};
use std::path::Path;

#[derive(Debug, Default, PartialEq)]
pub struct TickEvents {
    pub thermal: Option<ThermalEvent>,
    pub battery: Option<BatteryEvent>,
}

impl TickEvents {
    pub fn is_quiet(&self) -> bool {
        self.thermal.is_none() && self.battery.is_none()
    }
}

pub struct GovernorPair {
    pub thermal: ThermalGovernor,
    pub battery: BatteryGovernor,
}

impl GovernorPair {
    pub fn new(thermal: ThermalGovernor, battery: BatteryGovernor) -> Self {
        Self { thermal, battery }
    }

    /// `elapsed_ms` is the real gap since the previous tick; `budget_pausing` is the pacer's pause as this tick begins.
    pub fn tick(
        &mut self,
        reading: &HostReading,
        elapsed_ms: u64,
        host_out: &Path,
        stop_file: Option<&Path>,
        budget_pausing: bool,
    ) -> TickEvents {
        let others_pausing_for_thermal = self.battery.is_pacing() || budget_pausing;
        let thermal = self.thermal.on_sample_beside(
            reading.thermal.as_ref(),
            elapsed_ms,
            host_out,
            stop_file,
            others_pausing_for_thermal,
        );
        // (#2774 F1) `is_pausing`, not `is_pacing`, read after the thermal tick: a duty cycle is not a pause.
        let thermal_pausing = self.thermal.is_pausing();
        let beside_battery =
            crate::pace_file::OtherPacing { pausing: budget_pausing, duty_cycle: self.thermal.duty_cycle() };
        let battery = self.battery.on_sample_beside(
            reading.battery.as_ref(),
            elapsed_ms,
            host_out,
            thermal_pausing,
            &beside_battery,
        );
        TickEvents { thermal, battery }
    }

    /// A genuine pause from either governor (battery `is_pacing`, thermal `is_pausing`) plus the thermal duty cycle in force.
    /// Why: #2779.
    pub fn other_pacing(&self) -> crate::pace_file::OtherPacing {
        crate::pace_file::OtherPacing {
            pausing: self.thermal.is_pausing() || self.battery.is_pacing(),
            duty_cycle: self.thermal.duty_cycle(),
        }
    }
}
