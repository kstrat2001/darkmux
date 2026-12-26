//! (#2108) One in-process reading of this machine, and the window reduction over a series of them.
//! The probe makes no model calls, stamps its own cost, and each source degrades to `None` on its own.

// (#2705) Battery charge rides this sampler; health is polled hourly and recorded on change.
pub mod battery;
pub mod iokit;
pub mod ioreport;
pub mod mach_cpu;
// (#2112) Pre-flight power posture, read on demand by doctor and mission pre-flight.
pub mod power_posture;
pub mod thermal;
pub mod wire;

pub use battery::{BatteryHealth, BatterySample};
pub use darkmux_flow::payload::ChargeState;
pub use thermal::ThermalSample;

// Only `attach_cluster_mhz` and its tests use this, both aarch64-gated (#2108).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use std::collections::BTreeMap;

/// `pct` (mach tick deltas) and `mhz` (IOReport DVFS residency) are independently `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuCluster {
    pub name: String,
    pub cores: usize,
    pub pct: Option<u64>,
    pub mhz: Option<u32>,
}

/// macOS: IOReport's three rails, the total their sum; Omarchy (#3331): the SMC's one total, no rails.
/// A rail not read is `None`, never `0.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PowerSample {
    pub cpu_mw: Option<f64>,
    pub gpu_mw: Option<f64>,
    pub ane_mw: Option<f64>,
    total_mw: f64,
    /// True when the sample is the mean power over the preceding interval (Mac IOReport), false for instantaneous (hwmon). Why: #3768.
    pub interval_mean: bool,
}

impl PowerSample {
    /// All three rails (instantaneous); the total is their sum.
    pub const fn rails(cpu_mw: f64, gpu_mw: f64, ane_mw: f64) -> Self {
        Self { cpu_mw: Some(cpu_mw), gpu_mw: Some(gpu_mw), ane_mw: Some(ane_mw), total_mw: cpu_mw + gpu_mw + ane_mw, interval_mean: false }
    }

    /// All three rails as an interval-mean reading (Mac IOReport); integrated right-Riemann. Why: #3768.
    pub const fn interval_rails(cpu_mw: f64, gpu_mw: f64, ane_mw: f64) -> Self {
        Self { cpu_mw: Some(cpu_mw), gpu_mw: Some(gpu_mw), ane_mw: Some(ane_mw), total_mw: cpu_mw + gpu_mw + ane_mw, interval_mean: true }
    }

    /// A total the host could not split into rails.
    pub const fn total_only(total_mw: f64) -> Self {
        Self { cpu_mw: None, gpu_mw: None, ane_mw: None, total_mw, interval_mean: false }
    }

    pub fn total_mw(&self) -> f64 {
        self.total_mw
    }
}

/// Every field except [`Self::cost_ms`] is independently optional.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostSampleFull {
    /// The probe's own measured wall-clock cost for THIS sample.
    pub cost_ms: u64,
    /// `None` on a probe's FIRST sample: a tick delta needs two reads, and the since-boot average is the bug
    /// #2108 removed.
    pub cpu_pct: Option<u64>,
    /// `None` (never an empty vec) when the host reports no perf levels.
    pub cpu_clusters: Option<Vec<CpuCluster>>,
    pub mem_pct: Option<u64>,
    pub gpu_pct: Option<u64>,
    pub gpu_mhz: Option<u32>,
    pub gpu_mem_bytes: Option<u64>,
    pub thermal: Option<ThermalSample>,
    /// (#2705) Battery CHARGE only; `None` on a machine with no battery is a reading, not a failure.
    /// Health moves over weeks and is polled on its own cadence.
    pub battery: Option<BatterySample>,
    /// `None` on the first sample and without IOReport; (#3331) an instantaneous package sensor reads
    /// every sample, the first included, as a total with no rails.
    pub power: Option<PowerSample>,
    /// (#3331) Never mapped onto [`Self::thermal`]: a temperature is not a pressure state.
    pub sensors: Option<darkmux_platform::BoardSensors>,
}

/// What `darkmux doctor` reports, so "no IOReport" reads apart from "darkmux forgot to read it".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostProbeSources {
    /// mach kernel counters (CPU ticks + VM statistics).
    pub mach: bool,
    /// The IOReport subscription (power + DVFS residency).
    pub ioreport: bool,
    /// Without these, residency is readable but not convertible to MHz.
    pub freq_tables: bool,
    /// `ProcessInfo.thermalState` + `IOPMCopyCPUPowerStatus`.
    pub thermal: bool,
    /// (#2706) `false` is the CORRECT reading on a desktop, and the battery gate depends on it.
    pub battery: bool,
    /// The `IOAccelerator` IORegistry node (GPU utilization + memory).
    pub ioreg_gpu: bool,
    /// (#2779) Readings come from a scenario file: never a healthy steady state; doctor warns, naming the file.
    pub simulated: bool,
}

/// (#2111) Epoch ms shared by every producer stamping a `sampled_at_ms` compared across producers.
/// Samplers keep their own relative clock for reduction math, which needs only gaps.
pub fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// (#2413) One machine-SCOPED `machine.telemetry` record, no session/model/mission fields: one emitter
/// per machine. `sampled_at_ms` must be epoch ms; `machine_id` is stamped at write time.
pub fn build_machine_scoped_telemetry_record(
    sample: &HostSampleFull,
    sampled_at_ms: u64,
    interval_ms: u64,
) -> darkmux_flow::FlowRecord {
    build_machine_scoped_telemetry_record_with(
        sample,
        sampled_at_ms,
        interval_ms,
        crate::host_source::provenance(),
    )
}

/// (#2779) Split from the wrapper so a test can pin the scripted-source branch: the resolution is a
/// process-wide `OnceLock`, and an unstamped scripted reading would reach other machines.
pub fn build_machine_scoped_telemetry_record_with(
    sample: &HostSampleFull,
    sampled_at_ms: u64,
    interval_ms: u64,
    provenance: &crate::host_source::Provenance,
) -> darkmux_flow::FlowRecord {
    let mut payload = darkmux_flow::Payload::MachineTelemetry(darkmux_flow::payload::MachineTelemetryPayload {
        now: wire::host_sample_now(sample, sampled_at_ms),
        interval_ms: Some(interval_ms),
        liveness_probe_ms: None,
        prev_record_write_ms: None,
        simulated_host_source: None,
        fleet_mode: Some(darkmux_types::config_access::declared_fleet_mode()),
    });
    crate::host_source::stamp_with(provenance, &mut payload);
    let display_name = darkmux_flow::resolve_machine_id().unwrap_or_else(|| "unknown".to_string());
    darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level: darkmux_flow::Level::Info,
        category: darkmux_flow::Category::Machinery,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Dispatch,
        action: darkmux_flow::FlowAction::MachineTelemetry,
        handle: display_name,
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(darkmux_flow::FlowSource::Host),
        model: None,
        reasoning: None,
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: Some(payload),
    }
}


/// Same conventions as [`crate::telemetry_sampler::MetricStats`]: mean to one decimal, nearest-rank p95.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MwStats {
    pub mean_mw: Option<f64>,
    pub p95_mw: Option<u64>,
    pub max_mw: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PowerWindow {
    pub cpu: MwStats,
    pub gpu: MwStats,
    pub total: MwStats,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThermalWindow {
    pub worst_state: String,
    /// Left-Riemann duty, the same convention as `reduce_metric`'s `above_80_ms`.
    pub above_nominal_ms: u64,
    /// The lowest CPU speed cap seen. 100 means the kernel never capped.
    pub min_cpu_speed_limit_pct: u64,
    /// (#2775) Time in EACH thermal level, keyed by the kernel's own name so an unknown level still reports;
    /// non-`nominal` entries sum to `above_nominal_ms`. An absent key means never seen, unlike `0`.
    pub level_ms: std::collections::BTreeMap<String, u64>,
    /// (#2775) Entries count TRANSITIONS INTO a level, never samples, so frequency reads apart from
    /// duration (#2774). The window's first observed level counts as an entry.
    pub level_entries: std::collections::BTreeMap<String, u64>,
}

/// `at_ms` is on the caller's clock (dispatch-relative or epoch): the reduction only uses gaps.
#[derive(Debug, Clone, PartialEq)]
pub struct HostExtraAt {
    pub at_ms: u64,
    pub power: Option<PowerSample>,
    pub thermal: Option<ThermalSample>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostExtras {
    pub power: Option<PowerWindow>,
    pub thermal: Option<ThermalWindow>,
    /// ∫ total power over the window, in milliwatt-hours.
    pub energy_mwh: Option<f64>,
}

/// An UNRECOGNIZED state ranks above `critical`, so a future macOS state cannot hide pressure.
/// `pub` (#2111) so `darkmux-serve`'s edge detector shares this ranking.
pub fn thermal_severity(state: &str) -> usize {
    thermal::THERMAL_STATES
        .iter()
        .position(|s| *s == state)
        .unwrap_or(thermal::THERMAL_STATES.len())
}

/// Empty input yields an all-`None` [`MwStats`]: "not measured", never zeroed.
fn reduce_mw(vals: &[f64]) -> MwStats {
    if vals.is_empty() {
        return MwStats::default();
    }
    let mean = vals.iter().sum::<f64>() / vals.len() as f64;
    let mut sorted: Vec<u64> = vals.iter().map(|v| v.max(0.0).round() as u64).collect();
    sorted.sort_unstable();
    // Nearest-rank, matching `reduce_metric`.
    let rank = ((sorted.len() as f64) * 0.95).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    MwStats {
        mean_mw: Some((mean * 10.0).round() / 10.0),
        p95_mw: Some(sorted[idx]),
        max_mw: sorted.last().copied(),
    }
}

/// Caps a pair's dt before any energy or duty sum, so a sleep/wake or restart gap is not billed (#2108).
const MAX_GAP_CADENCE_MULTIPLE: u64 = 3;

/// Mirrors `telemetry_sampler::reduce_host_stats`. `configured_interval_ms` caps each pair's gap at
/// [`MAX_GAP_CADENCE_MULTIPLE`]x so a sleep is not billed at the pre-sleep reading; `None` skips the cap (#2108).
pub fn reduce_host_extras(raw: &[HostExtraAt], configured_interval_ms: Option<u64>) -> HostExtras {
    let cap_ms = configured_interval_ms.map(|c| c.saturating_mul(MAX_GAP_CADENCE_MULTIPLE));
    let capped_gap = |a: u64, b: u64| -> u64 {
        let gap = b.saturating_sub(a);
        cap_ms.map_or(gap, |cap| gap.min(cap))
    };

    let cpu: Vec<f64> = raw.iter().filter_map(|s| s.power.and_then(|p| p.cpu_mw)).collect();
    let gpu: Vec<f64> = raw.iter().filter_map(|s| s.power.and_then(|p| p.gpu_mw)).collect();
    let total: Vec<f64> = raw
        .iter()
        .filter_map(|s| s.power.map(|p| p.total_mw()))
        .collect();
    let power = (!total.is_empty()).then(|| PowerWindow {
        cpu: reduce_mw(&cpu),
        gpu: reduce_mw(&gpu),
        total: reduce_mw(&total),
    });

    // Interval-mean samples (Mac IOReport) integrate right-Riemann (`w[1]`), instantaneous (Linux hwmon)
    // integrate left-Riemann (`w[0]`), working identically in dispatch envelopes and rolling rings (#3768).
    let energy_mwh = power.is_some().then(|| {
        let joules: f64 = raw
            .windows(2)
            .filter_map(|w| {
                let p = if w[1].power.is_some_and(|p| p.interval_mean) {
                    w[1].power?
                } else {
                    w[0].power.filter(|p| !p.interval_mean)?
                };
                let gap = capped_gap(w[0].at_ms, w[1].at_ms) as f64;
                Some(p.total_mw() * gap / 3.6e6)
            })
            .sum();
        // Rounded to microwatt-hours: the full binary expansion asserts precision no sampler has.
        (joules * 1e3).round() / 1e3
    });

    let thermals: Vec<&HostExtraAt> = raw.iter().filter(|s| s.thermal.is_some()).collect();
    let thermal = (!thermals.is_empty()).then(|| {
        let worst = raw
            .iter()
            .filter_map(|s| s.thermal.as_ref())
            .max_by_key(|t| thermal_severity(&t.state))
            .map(|t| t.state.clone())
            .unwrap_or_else(|| "nominal".to_string());
        // Same cap as the energy sum above.
        let above_nominal_ms: u64 = raw
            .windows(2)
            .filter(|w| {
                w[0].thermal
                    .as_ref()
                    .is_some_and(|t| t.state != "nominal")
            })
            .map(|w| capped_gap(w[0].at_ms, w[1].at_ms))
            .sum();
        let min_cpu_speed_limit_pct = raw
            .iter()
            .filter_map(|s| s.thermal.as_ref().map(|t| t.cpu_speed_limit_pct))
            .min()
            .unwrap_or(100);
        // (#2775) The same pairs and cap as `above_nominal_ms`, attributed per level, so the two sums agree.
        let mut level_ms: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        for w in raw.windows(2) {
            if let Some(t) = w[0].thermal.as_ref() {
                *level_ms.entry(t.state.clone()).or_insert(0) += capped_gap(w[0].at_ms, w[1].at_ms);
            }
        }
        // (#2775) An absent thermal reading is skipped, not a state change, as `thermal_edge` does live.
        let mut level_entries: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        let mut prev_state: Option<&str> = None;
        for t in raw.iter().filter_map(|s| s.thermal.as_ref()) {
            if prev_state != Some(t.state.as_str()) {
                *level_entries.entry(t.state.clone()).or_insert(0) += 1;
            }
            prev_state = Some(t.state.as_str());
        }
        ThermalWindow {
            worst_state: worst,
            above_nominal_ms,
            min_cpu_speed_limit_pct,
            level_ms,
            level_entries,
        }
    });

    HostExtras {
        power,
        thermal,
        energy_mwh,
    }
}


/// Stateful: CPU and power are counter deltas, so the first sample reports `None` for both rather
/// than sleeping to manufacture a delta, which would inflate its own `cost_ms` (#2108).
pub struct HostProbe {
    levels: Vec<mach_cpu::PerfLevel>,
    /// Each level's tick positions ([`mach_cpu::level_positions`]).
    positions: Vec<Vec<usize>>,
    prev_ticks: Option<Vec<mach_cpu::CoreTicks>>,
    prev_at: Option<std::time::Instant>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    ioreport: Option<ioreport::IoReportProbe>,
    sources: HostProbeSources,
}

impl Default for HostProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl HostProbe {
    /// Never fails: an unreachable source is absent from [`Self::sources`]. Construction costs ~80-100 ms
    /// on macOS, each later sample ~5-10 ms.
    pub fn new() -> Self {
        let levels = mach_cpu::perf_levels();
        let positions = mach_cpu::level_positions(&levels);
        // Not `mut`: only the aarch64 branch assigns it (#2108). (#2779) `read` never advances the
        // scripted cursor, so a scenario run reports the sources it will actually sample.
        let capability_read = crate::host_source::current().read();
        let sources = HostProbeSources {
            mach: mach_cpu::per_core_ticks().is_some(),
            thermal: capability_read.thermal.is_some(),
            battery: capability_read.battery.is_some(),
            ioreg_gpu: platform::gpu_read().is_some(),
            simulated: crate::host_source::provenance().is_simulated(),
            ..Default::default()
        };
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (ioreport, sources) = {
            let mut sources = sources;
            let p = ioreport::IoReportProbe::new();
            if p.is_none() {
                log_once(
                    &UNAVAILABLE_IOREPORT,
                    "host probe: IOReport unavailable on this host — power and CPU/GPU frequency will be reported as null",
                );
            }
            sources.ioreport = p.is_some();
            sources.freq_tables = p.as_ref().is_some_and(|p| p.has_freq_tables());
            if sources.ioreport && !sources.freq_tables {
                log_once(
                    &UNAVAILABLE_FREQS,
                    "host probe: the SoC DVFS frequency tables could not be read — CPU/GPU frequency will be reported as null",
                );
            }
            (p, sources)
        };
        if !sources.mach {
            log_once(
                &UNAVAILABLE_MACH,
                "host probe: mach CPU counters unavailable — CPU load will be reported as null",
            );
        }
        Self {
            levels,
            positions,
            prev_ticks: None,
            prev_at: None,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            ioreport,
            sources,
        }
    }

    pub fn sources(&self) -> HostProbeSources {
        self.sources
    }

    pub fn sample(&mut self) -> HostSampleFull {
        let t0 = std::time::Instant::now();
        let interval_ms = self
            .prev_at
            .map(|p| t0.duration_since(p).as_millis() as u64)
            .unwrap_or(0);

        let cur_ticks = mach_cpu::per_core_ticks();
        let (cpu_pct, clusters) = match (&self.prev_ticks, &cur_ticks) {
            (Some(prev), Some(cur)) => {
                let whole = mach_cpu::range_busy_pct(prev, cur, &(0..cur.len().min(prev.len())));
                let per_level = self
                    .levels
                    .iter()
                    .zip(&self.positions)
                    .map(|(l, r)| CpuCluster {
                        name: l.name.clone(),
                        cores: l.logical_cpus,
                        pct: mach_cpu::positions_busy_pct(prev, cur, r),
                        mhz: None,
                    })
                    .collect::<Vec<_>>();
                (whole, per_level)
            }
            _ => (
                None,
                self.levels
                    .iter()
                    .map(|l| CpuCluster {
                        name: l.name.clone(),
                        cores: l.logical_cpus,
                        pct: None,
                        mhz: None,
                    })
                    .collect(),
            ),
        };
        if cur_ticks.is_some() {
            self.prev_ticks = cur_ticks;
        }

        // Not `mut`: only the aarch64 branch reassigns these, and `-D warnings` flags it elsewhere (#2108).
        let gpu_mhz = None;
        // A real call on every target so the helper is not dead code (#2108). (#3621) One board read
        // answers both power and sensors.
        let board = darkmux_platform::current().board_readings();
        let power = power_from_rails(None, None, None).or_else(|| platform::package_power(&board));
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (clusters, gpu_mhz, power) = {
            let mut clusters = clusters;
            let mut gpu_mhz = gpu_mhz;
            let mut power = power;
            if let Some(p) = self.ioreport.as_mut() {
                if let Some(s) = p.sample(interval_ms) {
                    gpu_mhz = s.gpu_mhz;
                    attach_cluster_mhz(&mut clusters, &s.cluster_mhz, &s.cluster_cores);
                    power = power_from_rails(s.cpu_mw, s.gpu_mw, s.ane_mw);
                }
            }
            (clusters, gpu_mhz, power)
        };
        let _ = interval_ms; // unused on non-Apple-Silicon builds
        let clusters = platform::with_cluster_mhz(clusters);

        let gpu = platform::gpu_read();
        self.prev_at = Some(t0);

        // (#2779) Advance the source by the REAL gap since the previous sample; it is `0` on the first.
        let source = crate::host_source::current();
        let host_reading = crate::host_source::advance_and_read(source, interval_ms);

        HostSampleFull {
            // `t0` is also the interval anchor, so the stamped cost is exactly the probe's own work.
            cost_ms: t0.elapsed().as_millis() as u64,
            cpu_pct,
            cpu_clusters: (!clusters.is_empty()).then_some(clusters),
            mem_pct: mach_cpu::mem_pct(),
            gpu_pct: gpu.map(|g| g.0),
            gpu_mhz,
            gpu_mem_bytes: gpu.and_then(|g| g.1),
            // (#2779) The one call site that ADVANCES the source, by the same measured gap the governor gets.
            thermal: host_reading.thermal,
            // (#2705) The fast half only, one IORegistry walk.
            battery: host_reading.battery,
            power,
            sensors: board.sensors,
        }
    }
}

/// All three rails or none (#2108): a zeroed rail beside two real ones reads as a real zero.
fn power_from_rails(cpu_mw: Option<f64>, gpu_mw: Option<f64>, ane_mw: Option<f64>) -> Option<PowerSample> {
    match (cpu_mw, gpu_mw, ane_mw) {
        (Some(cpu_mw), Some(gpu_mw), Some(ane_mw)) => Some(PowerSample::interval_rails(cpu_mw, gpu_mw, ane_mw)),
        _ => None,
    }
}

/// A cluster with no matching IOReport group keeps `mhz: None`. aarch64-gated like its caller (#2108).
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn attach_cluster_mhz(
    clusters: &mut [CpuCluster],
    cluster_mhz: &BTreeMap<String, u32>,
    cluster_cores: &BTreeMap<String, usize>,
) {
    if clusters.is_empty() || cluster_mhz.is_empty() {
        return;
    }
    // BTreeMap order keeps these index-aligned; `mean_mhz` feeds the same-count tie-break (#2108).
    let keys: Vec<&String> = cluster_cores.keys().collect();
    let sizes: Vec<usize> = keys.iter().map(|k| cluster_cores[*k]).collect();
    let mean_mhz: Vec<u32> = keys.iter().map(|k| cluster_mhz.get(*k).copied().unwrap_or(0)).collect();
    let level_cores: Vec<usize> = clusters.iter().map(|c| c.cores).collect();
    for (c, g) in clusters
        .iter_mut()
        .zip(ioreport::assign_groups_to_levels(&sizes, &mean_mhz, &level_cores))
    {
        c.mhz = g.and_then(|i| cluster_mhz.get(keys[i]).copied());
    }
}

// Log-once latches: an unavailable source is a fact about the host. The IOReport ones are
// aarch64-gated (#2108); UNAVAILABLE_MACH is read on every target.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
static UNAVAILABLE_IOREPORT: std::sync::Once = std::sync::Once::new();
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
static UNAVAILABLE_FREQS: std::sync::Once = std::sync::Once::new();
static UNAVAILABLE_MACH: std::sync::Once = std::sync::Once::new();

fn log_once(latch: &std::sync::Once, msg: &str) {
    latch.call_once(|| eprintln!("{msg}"));
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod platform {
    use crate::host_probe::iokit;

    /// In process (~1 ms) rather than an `ioreg` spawn (~21 ms): the same node, keys and
    /// max-across-accelerators rule as the parser it replaced.
    pub fn gpu_read() -> Option<(u64, Option<u64>)> {
        let mut util: Option<u64> = None;
        let mut mem: Option<u64> = None;
        iokit::for_each_service("IOAccelerator", |props| {
            // SAFETY: `props` is live for the callback and every accessor
            // type-checks before reading.
            unsafe {
                let Some(ps) = iokit::dict_dict(props, "PerformanceStatistics") else {
                    return;
                };
                if let Some(u) = iokit::dict_i64(ps, "Device Utilization %") {
                    let u = u.clamp(0, 100) as u64;
                    util = Some(util.map_or(u, |b| b.max(u)));
                }
                if let Some(m) = iokit::dict_i64(ps, "In use system memory") {
                    if m >= 0 {
                        mem = Some(mem.map_or(m as u64, |b: u64| b.max(m as u64)));
                    }
                }
            }
        });
        util.map(|u| (u, mem))
    }

    /// IOReport already attached each cluster's MHz above.
    pub fn with_cluster_mhz(clusters: Vec<super::CpuCluster>) -> Vec<super::CpuCluster> {
        clusters
    }

    /// IOReport's rails are the power reading here (the branch above).
    pub fn package_power(_board: &darkmux_platform::BoardReadings) -> Option<super::PowerSample> {
        None
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod platform {
    pub fn gpu_read() -> Option<(u64, Option<u64>)> {
        None
    }

    /// Each cluster's MHz from the platform strategy (`cpufreq` on Linux); a cluster with no reading keeps `None`.
    pub fn with_cluster_mhz(mut clusters: Vec<super::CpuCluster>) -> Vec<super::CpuCluster> {
        for (c, mhz) in clusters.iter_mut().zip(darkmux_platform::current().cpu_cluster_mhz()) {
            c.mhz = c.mhz.or(mhz);
        }
        clusters
    }

    /// (#3331) The platform's one package total (Omarchy: the SMC's
    /// `Heatpipe Power`), with no rails beside it.
    pub fn package_power(board: &darkmux_platform::BoardReadings) -> Option<super::PowerSample> {
        board.package_power_mw.map(super::PowerSample::total_only)
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn epoch_ms_now_is_within_a_second_of_system_time() {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let got = epoch_ms_now();
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(
            got >= before && got <= after + 1000,
            "epoch_ms_now() must return real UNIX epoch ms, not a relative offset: \
             before={before} got={got} after={after}"
        );
    }

    fn p(cpu: f64, gpu: f64, ane: f64) -> Option<PowerSample> {
        Some(PowerSample::rails(cpu, gpu, ane))
    }

    fn t(state: &str, limit: u64) -> Option<ThermalSample> {
        Some(ThermalSample {
            state: state.to_string(),
            cpu_speed_limit_pct: limit,
        })
    }

    fn at(at_ms: u64, power: Option<PowerSample>, thermal: Option<ThermalSample>) -> HostExtraAt {
        HostExtraAt {
            at_ms,
            power,
            thermal,
        }
    }

    #[test]
    fn empty_series_reduces_to_all_none() {
        let x = reduce_host_extras(&[], None);
        assert_eq!(x, HostExtras::default());
        assert!(x.power.is_none() && x.thermal.is_none() && x.energy_mwh.is_none());
    }

    #[test]
    fn power_window_reduces_each_rail() {
        let raw = vec![
            at(0, p(1000.0, 10.0, 0.0), None),
            at(1000, p(3000.0, 20.0, 0.0), None),
            at(2000, p(2000.0, 30.0, 0.0), None),
        ];
        let w = reduce_host_extras(&raw, None).power.expect("power measured");
        assert_eq!(w.cpu.mean_mw, Some(2000.0));
        assert_eq!(w.cpu.max_mw, Some(3000));
        assert_eq!(w.cpu.p95_mw, Some(3000), "nearest-rank on 3 samples is the max");
        assert_eq!(w.gpu.mean_mw, Some(20.0));
        // total = cpu + gpu + ane per sample: 1010, 3020, 2030 → mean 2020
        assert_eq!(w.total.mean_mw, Some(2020.0));
        assert_eq!(w.total.max_mw, Some(3020));
    }

    #[test]
    fn energy_is_left_riemann_over_measured_gaps() {
        // 3600 mW held for 1000 ms → 3600 * 1000 / 3.6e6 = 1.0 mWh.
        let raw = vec![at(0, p(3600.0, 0.0, 0.0), None), at(1000, p(0.0, 0.0, 0.0), None)];
        let e = reduce_host_extras(&raw, None).energy_mwh.expect("energy measured");
        assert!((e - 1.0).abs() < 1e-9, "got {e}");
    }

    #[test]
    fn energy_is_rounded_to_microwatt_hours_not_full_float_noise() {
        // A gap that produces a repeating expansion: 1000 mW for 1111 ms.
        let raw = vec![
            at(0, p(1000.0, 0.0, 0.0), None),
            at(1111, p(0.0, 0.0, 0.0), None),
        ];
        let e = reduce_host_extras(&raw, None).energy_mwh.expect("energy");
        assert_eq!(
            e, 0.309,
            "no sampler at a 1-5s cadence justifies more than microwatt-hour precision"
        );
    }

    #[test]
    fn energy_ignores_a_trailing_sample_with_no_successor() {
        // One sample alone bounds no interval → 0 mWh, not a fabricated one.
        let raw = vec![at(0, p(3600.0, 0.0, 0.0), None)];
        assert_eq!(reduce_host_extras(&raw, None).energy_mwh, Some(0.0));
    }

    #[test]
    fn energy_uses_the_measured_gap_not_a_nominal_cadence() {
        // Same power, a 2x longer gap → 2x the energy.
        let a = reduce_host_extras(
            &[at(0, p(3600.0, 0.0, 0.0), None), at(1000, p(0.0, 0.0, 0.0), None)],
            None,
        )
        .energy_mwh
        .unwrap();
        let b = reduce_host_extras(
            &[at(0, p(3600.0, 0.0, 0.0), None), at(2000, p(0.0, 0.0, 0.0), None)],
            None,
        )
        .energy_mwh
        .unwrap();
        assert!((b - 2.0 * a).abs() < 1e-9, "{b} should be 2x {a}");
    }

    // (#2108) A left-Riemann sum cannot tell an hours-long sleep from a held reading; these pin the cap.
    #[test]
    fn energy_caps_a_gap_that_outruns_the_configured_cadence() {
        // Cadence 5000 ms caps at 15000 ms; uncapped this pair would report 28800 mWh.
        let eight_hours_ms = 8 * 60 * 60 * 1000;
        let raw = vec![
            at(0, p(3600.0, 0.0, 0.0), None),
            at(eight_hours_ms, p(0.0, 0.0, 0.0), None),
        ];
        let e = reduce_host_extras(&raw, Some(5000)).energy_mwh.expect("energy measured");
        assert_eq!(e, 15.0, "capped at 3x the 5000ms cadence (15000ms), not the 8-hour gap");
    }

    #[test]
    fn energy_is_uncapped_when_the_cadence_is_unknown() {
        // `None` skips the cap rather than guessing a cadence from data one huge gap corrupts.
        let eight_hours_ms = 8 * 60 * 60 * 1000;
        let raw = vec![
            at(0, p(3600.0, 0.0, 0.0), None),
            at(eight_hours_ms, p(0.0, 0.0, 0.0), None),
        ];
        let e = reduce_host_extras(&raw, None).energy_mwh.expect("energy measured");
        assert_eq!(e, 28800.0, "no configured cadence ⇒ no cap");
    }

    /// Why: #3768.
    #[test]
    fn energy_uses_right_riemann_for_interval_mean_ioreport_samples() {
        let ip = |cpu: f64| Some(PowerSample::interval_rails(cpu, 0.0, 0.0));
        // Sample 0 has `power: None` (baseline); each subsequent sample is mean power over the preceding interval.
        let constant = vec![at(0, None, None), at(1000, ip(3600.0), None), at(2000, ip(3600.0), None)];
        let e_const = reduce_host_extras(&constant, None).energy_mwh.unwrap();
        assert!((e_const - 2.0).abs() < 1e-9, "2s at 3600 mW must be 2.0 mWh, got {e_const}");

        let ramp = vec![
            at(0, None, None),
            at(2000, ip(2000.0), None),
            at(4000, ip(60000.0), None),
            at(6000, ip(60000.0), None),
        ];
        let e_ramp = reduce_host_extras(&ramp, None).energy_mwh.unwrap();
        assert_eq!(e_ramp, 67.778, "ramp from 2W to 60W must not drop the final loaded interval");

        // Rolling ring after sample 0 is evicted: raw[0].power is Some(interval_rails), still right-Riemann.
        let ring = vec![at(2000, ip(2000.0), None), at(4000, ip(60000.0), None)];
        let e_ring = reduce_host_extras(&ring, None).energy_mwh.unwrap();
        assert_eq!(e_ring, 33.333, "rolling ring must still integrate right-Riemann after tick 0 eviction");
    }

    /// Why: #2108, #3768.
    #[test]
    fn energy_caps_a_sleep_gap_for_interval_mean_samples_too() {
        let eight_hours_ms = 8 * 60 * 60 * 1000;
        let ip = Some(PowerSample::interval_rails(3600.0, 0.0, 0.0));
        let raw = vec![at(0, ip, None), at(eight_hours_ms, ip, None)];
        let e = reduce_host_extras(&raw, Some(5000)).energy_mwh;
        assert_eq!(e, Some(15.0), "capped at 3x the 5000ms cadence, not the 8-hour gap");
    }

    /// Why: #3768.
    #[test]
    fn an_interval_mean_reading_is_not_billed_again_when_the_next_one_fails() {
        let ip = Some(PowerSample::interval_rails(3600.0, 0.0, 0.0));
        let raw = vec![at(0, None, None), at(1000, ip, None), at(2000, None, None)];
        let e = reduce_host_extras(&raw, None).energy_mwh;
        assert_eq!(e, Some(1.0), "one measured second, billed once");
    }

    #[test]
    fn thermal_above_nominal_caps_a_sleep_gap_too() {
        let eight_hours_ms = 8 * 60 * 60 * 1000;
        let raw = vec![at(0, None, t("serious", 62)), at(eight_hours_ms, None, t("nominal", 100))];
        let w = reduce_host_extras(&raw, Some(5000)).thermal.expect("thermal measured");
        assert_eq!(w.above_nominal_ms, 15_000, "capped, not the full 8-hour sleep gap");
    }

    #[test]
    fn thermal_window_takes_the_worst_state_and_the_lowest_cap() {
        let raw = vec![
            at(0, None, t("nominal", 100)),
            at(1000, None, t("serious", 62)),
            at(2000, None, t("fair", 80)),
        ];
        let w = reduce_host_extras(&raw, None).thermal.expect("thermal measured");
        assert_eq!(w.worst_state, "serious");
        assert_eq!(w.min_cpu_speed_limit_pct, 62);
        // Left-Riemann: the `serious` sample at 1000 holds until 2000.
        assert_eq!(w.above_nominal_ms, 1000);
    }


    #[test]
    fn per_level_residency_partitions_the_same_duty_above_nominal_measures() {
        let raw = vec![
            at(0, None, t("nominal", 100)),
            at(1_000, None, t("fair", 90)),
            at(3_000, None, t("serious", 62)),
            at(6_000, None, t("nominal", 100)),
        ];
        let w = reduce_host_extras(&raw, None).thermal.expect("thermal measured");
        assert_eq!(w.level_ms.get("nominal"), Some(&1_000), "0→1000 held nominal");
        assert_eq!(w.level_ms.get("fair"), Some(&2_000), "1000→3000 held fair");
        assert_eq!(w.level_ms.get("serious"), Some(&3_000), "3000→6000 held serious");
        let above: u64 = w.level_ms.iter().filter(|(k, _)| *k != "nominal").map(|(_, v)| *v).sum();
        assert_eq!(
            above, w.above_nominal_ms,
            "the non-nominal levels must sum to above_nominal_ms, or the two \
             fields describe different windows"
        );
    }

    #[test]
    fn level_entries_count_transitions_into_a_level_not_samples_observed_in_it() {
        // Ten consecutive `fair` samples — ONE arrival, not ten.
        let raw: Vec<HostExtraAt> =
            (0..10).map(|i| at(i * 5_000, None, t("fair", 90))).collect();
        let w = reduce_host_extras(&raw, None).thermal.expect("thermal measured");
        assert_eq!(
            w.level_entries.get("fair"),
            Some(&1),
            "a sustained stretch is one entry; a per-sample count would say 10"
        );
        // …and the duration field still reports the full stretch, so the
        // two answer their own questions independently.
        assert_eq!(w.level_ms.get("fair"), Some(&45_000));
    }

    #[test]
    fn returning_to_a_level_counts_as_a_second_entry() {
        let raw = vec![
            at(0, None, t("nominal", 100)),
            at(1_000, None, t("fair", 90)),
            at(2_000, None, t("nominal", 100)),
            at(3_000, None, t("fair", 90)),
            at(4_000, None, t("nominal", 100)),
        ];
        let w = reduce_host_extras(&raw, None).thermal.expect("thermal measured");
        assert_eq!(w.level_entries.get("fair"), Some(&2), "two distinct excursions");
        assert_eq!(
            w.level_entries.get("nominal"),
            Some(&3),
            "coming back down is an entry into nominal, counted the same way"
        );
    }

    #[test]
    fn the_first_observed_level_counts_as_an_entry() {
        let raw = vec![at(0, None, t("serious", 62)), at(5_000, None, t("serious", 62))];
        let w = reduce_host_extras(&raw, None).thermal.expect("thermal measured");
        assert_eq!(w.level_entries.get("serious"), Some(&1));
        assert_eq!(w.level_ms.get("serious"), Some(&5_000));
    }

    #[test]
    fn an_unreadable_tick_does_not_manufacture_a_transition() {
        let raw = vec![
            at(0, None, t("fair", 90)),
            at(1_000, None, None),
            at(2_000, None, t("fair", 90)),
        ];
        let w = reduce_host_extras(&raw, None).thermal.expect("thermal measured");
        assert_eq!(
            w.level_entries.get("fair"),
            Some(&1),
            "one continuous stay through a gap in the readings, not two"
        );
    }

    #[test]
    fn an_unrecognized_level_gets_its_own_residency_and_entries() {
        let raw = vec![
            at(0, None, t("unknown-9", 100)),
            at(2_000, None, t("nominal", 100)),
        ];
        let w = reduce_host_extras(&raw, None).thermal.expect("thermal measured");
        assert_eq!(w.level_ms.get("unknown-9"), Some(&2_000));
        assert_eq!(w.level_entries.get("unknown-9"), Some(&1));
    }

    #[test]
    fn per_level_residency_caps_a_sleep_gap() {
        let eight_hours_ms = 8 * 60 * 60 * 1000;
        let raw = vec![at(0, None, t("serious", 62)), at(eight_hours_ms, None, t("nominal", 100))];
        let w = reduce_host_extras(&raw, Some(5_000)).thermal.expect("thermal measured");
        assert_eq!(w.level_ms.get("serious"), Some(&15_000), "capped at 3x the cadence");
        assert_eq!(w.level_ms.get("serious").copied(), Some(w.above_nominal_ms));
    }

    #[test]
    fn an_unrecognized_thermal_state_outranks_critical() {
        let raw = vec![
            at(0, None, t("critical", 50)),
            at(1000, None, t("unknown-9", 100)),
        ];
        let w = reduce_host_extras(&raw, None).thermal.expect("thermal measured");
        assert_eq!(
            w.worst_state, "unknown-9",
            "a state this build doesn't know is not evidence that nothing was wrong"
        );
    }

    #[test]
    fn thermal_absent_from_every_sample_reduces_to_none() {
        let raw = vec![at(0, p(1.0, 1.0, 1.0), None), at(1000, p(1.0, 1.0, 1.0), None)];
        let x = reduce_host_extras(&raw, None);
        assert!(x.thermal.is_none(), "no thermal source ⇒ no thermal block");
        assert!(x.power.is_some(), "…but power still reduces");
    }

    #[test]
    fn power_absent_from_every_sample_reduces_to_none() {
        let raw = vec![at(0, None, t("nominal", 100)), at(1000, None, t("nominal", 100))];
        let x = reduce_host_extras(&raw, None);
        assert!(x.power.is_none() && x.energy_mwh.is_none());
        assert!(x.thermal.is_some());
    }

    #[test]
    fn a_sample_missing_power_is_skipped_not_zeroed() {
        // The first sample of any probe has no power (no delta yet).
        let raw = vec![
            at(0, None, None),
            at(1000, p(2000.0, 0.0, 0.0), None),
            at(2000, p(2000.0, 0.0, 0.0), None),
        ];
        let w = reduce_host_extras(&raw, None).power.expect("power measured");
        assert_eq!(w.cpu.mean_mw, Some(2000.0), "the null sample must not drag the mean to 1333");
    }

    // `attach_cluster_mhz` is aarch64-gated (#2108), so this coverage runs on Apple Silicon only.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn attach_cluster_mhz_matches_by_core_count() {
        let mut clusters = vec![
            CpuCluster { name: "Super".into(), cores: 6, pct: Some(10), mhz: None },
            CpuCluster { name: "Performance".into(), cores: 12, pct: Some(20), mhz: None },
        ];
        let mhz = BTreeMap::from([("MCPU".to_string(), 2038u32), ("PCPU".to_string(), 2655)]);
        let cores = BTreeMap::from([("MCPU".to_string(), 12usize), ("PCPU".to_string(), 6)]);
        attach_cluster_mhz(&mut clusters, &mhz, &cores);
        assert_eq!(clusters[0].mhz, Some(2655), "Super(6) ← PCPU(6)");
        assert_eq!(clusters[1].mhz, Some(2038), "Performance(12) ← MCPU(12)");
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn attach_cluster_mhz_leaves_an_unmatched_cluster_null() {
        let mut clusters = vec![
            CpuCluster { name: "Super".into(), cores: 6, pct: None, mhz: None },
            CpuCluster { name: "Efficiency".into(), cores: 4, pct: None, mhz: None },
        ];
        let mhz = BTreeMap::from([("PCPU".to_string(), 3000u32)]);
        let cores = BTreeMap::from([("PCPU".to_string(), 6usize)]);
        attach_cluster_mhz(&mut clusters, &mhz, &cores);
        assert_eq!(clusters[0].mhz, Some(3000));
        assert_eq!(clusters[1].mhz, None, "no 4-core IOReport group ⇒ no frequency claim");
    }

    // (#2108) Equal core counts, alphabetical [ECPU, PCPU]: matching by count alone gave Performance
    // Efficiency's 1200 MHz.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn attach_cluster_mhz_tie_breaks_equal_counts_by_mean_mhz() {
        let mut clusters = vec![
            CpuCluster { name: "Performance".into(), cores: 4, pct: Some(10), mhz: None },
            CpuCluster { name: "Efficiency".into(), cores: 4, pct: Some(5), mhz: None },
        ];
        let mhz = BTreeMap::from([("ECPU".to_string(), 1200u32), ("PCPU".to_string(), 3000)]);
        let cores = BTreeMap::from([("ECPU".to_string(), 4usize), ("PCPU".to_string(), 4)]);
        attach_cluster_mhz(&mut clusters, &mhz, &cores);
        assert_eq!(clusters[0].mhz, Some(3000), "Performance must get PCPU's 3000 MHz, not ECPU's 1200");
        assert_eq!(clusters[1].mhz, Some(1200), "Efficiency gets what's left: ECPU's 1200 MHz");
    }

    #[test]
    fn total_mw_sums_the_three_rails() {
        let p = PowerSample::rails(1200.0, 30.0, 5.0);
        assert_eq!(p.total_mw(), 1235.0);
    }

    /// (#3331) Omarchy's one SoC total: no rail is invented, and the wire carries it as `package_power_mw`.
    #[test]
    fn a_total_only_reading_has_no_rails_on_the_wire_or_in_the_window() {
        let p = PowerSample::total_only(5001.0);
        assert_eq!((p.cpu_mw, p.gpu_mw, p.ane_mw, p.total_mw()), (None, None, None, 5001.0));
        assert_eq!(wire::rails_now(&p), None, "no rail is written as 0");
        let now = wire::host_sample_now(&HostSampleFull { power: Some(p), ..Default::default() }, 1);
        assert_eq!((now.power_mw, now.package_power_mw), (None, Some(5001)));
        let mac = wire::host_sample_now(&HostSampleFull { power: Some(PowerSample::rails(1200.0, 30.0, 5.0)), ..Default::default() }, 1);
        assert_eq!((mac.power_mw.map(|p| p.total), mac.package_power_mw), (Some(1235), None));
        let raw = [
            HostExtraAt { at_ms: 0, power: Some(PowerSample::total_only(18_000.0)), thermal: None },
            HostExtraAt { at_ms: 3_600_000, power: Some(PowerSample::total_only(2_000.0)), thermal: None },
        ];
        let x = reduce_host_extras(&raw, None);
        let w = x.power.unwrap();
        assert_eq!(w.total.mean_mw, Some(10_000.0));
        assert_eq!((w.cpu, w.gpu), (MwStats::default(), MwStats::default()));
        assert_eq!(x.energy_mwh, Some(18_000.0), "18 W held for an hour");
        assert!(x.thermal.is_none(), "no pressure state was read, so none is reported");
    }

    #[test]
    fn power_from_rails_requires_all_three_or_none() {
        assert_eq!(
            power_from_rails(Some(1200.0), Some(30.0), Some(5.0)),
            Some(PowerSample::interval_rails(1200.0, 30.0, 5.0)),
            "all three present ⇒ a real reading"
        );
        assert_eq!(power_from_rails(None, None, None), None, "none present ⇒ no reading at all");
    }

    #[test]
    fn power_from_rails_an_unknown_unit_rail_is_not_zeroed() {
        // ANE's unit failed to parse: reporting CPU and GPU beside a 0 ANE would fabricate a measurement.
        assert_eq!(
            power_from_rails(Some(1200.0), Some(30.0), None),
            None,
            "one rail unmeasured ⇒ the WHOLE sample is unmeasured, never partially zeroed"
        );
        assert_eq!(power_from_rails(Some(1200.0), None, Some(5.0)), None, "same for the GPU rail");
        assert_eq!(power_from_rails(None, Some(30.0), Some(5.0)), None, "same for the CPU rail");
    }

    // `DARKMUX_EXPECT_IOREPORT=1` gates the IOReport-resolved assertions: a GitHub-hosted macOS VM has
    // none (#2108). aarch64-gated so a non-Apple-Silicon test build does not flag it as dead code.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn expect_ioreport() -> bool {
        std::env::var("DARKMUX_EXPECT_IOREPORT").as_deref() == Ok("1")
    }

    // (#2631) The tight ceiling is the default wherever IOReport resolves; the relaxed one only where the
    // probe cannot vouch for the host. `DARKMUX_EXPECT_TIGHT_HOST_BUDGET` overrides either way.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn expect_tight_host_probe_budget(ioreport_resolved: bool) -> bool {
        match std::env::var("DARKMUX_EXPECT_TIGHT_HOST_BUDGET").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => ioreport_resolved,
        }
    }

    // Covers both discriminator directions and both overrides without hardware. `#[serial]`: mutates env.
    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serial_test::serial]
    fn tight_host_probe_budget_follows_the_ioreport_discriminator_unless_overridden() {
        let saved = std::env::var("DARKMUX_EXPECT_TIGHT_HOST_BUDGET");
        std::env::remove_var("DARKMUX_EXPECT_TIGHT_HOST_BUDGET");
        assert!(
            expect_tight_host_probe_budget(true),
            "IOReport resolved + no override ⇒ tight by default (this is the fix: round 1 never reached this branch)"
        );
        assert!(
            !expect_tight_host_probe_budget(false),
            "IOReport unresolved + no override ⇒ relaxed by default (the host we can't vouch for)"
        );
        std::env::set_var("DARKMUX_EXPECT_TIGHT_HOST_BUDGET", "1");
        assert!(
            expect_tight_host_probe_budget(false),
            "override=1 forces tight even where IOReport did not resolve"
        );
        std::env::set_var("DARKMUX_EXPECT_TIGHT_HOST_BUDGET", "0");
        assert!(
            !expect_tight_host_probe_budget(true),
            "override=0 forces relaxed even where IOReport resolved"
        );
        match saved {
            Ok(v) => std::env::set_var("DARKMUX_EXPECT_TIGHT_HOST_BUDGET", v),
            Err(_) => std::env::remove_var("DARKMUX_EXPECT_TIGHT_HOST_BUDGET"),
        }
    }

    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serial_test::serial]
    fn real_probe_samples_within_the_cost_budget_and_in_range() {
        let mut probe = HostProbe::new();
        // Sources resolve once at construction; one snapshot serves the budget and per-source checks.
        let src = probe.sources();
        // First sample seeds the deltas; it reports no cpu_pct/power by design.
        let first = probe.sample();
        assert_eq!(
            first.cpu_pct, None,
            "the first sample has no previous counters to difference against"
        );
        assert_eq!(first.power, None, "…and no energy delta either");

        // Twenty samples at a realistic cadence; the pre-#2108 shell-out path measured ~780 ms.
        let mut costs = Vec::new();
        let mut complete = None;
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let s = probe.sample();
            costs.push(s.cost_ms);
            complete = Some(s);
        }
        let s = complete.expect("twenty samples");
        let mean = costs.iter().sum::<u64>() as f64 / costs.len() as f64;
        let max = *costs.iter().max().unwrap();
        // (#2631, #2828) Two real assertions chosen by `src.ioreport`: a mean budget is the guard, a generous
        // max catches only the pathological. Measured means: ~7.4 ms on Apple Silicon, ~21.9 ms on a CI VM.
        let (mean_ceiling_ms, max_ceiling_ms, tier) =
            if expect_tight_host_probe_budget(src.ioreport) {
                (20.0_f64, 300_u64, "tight (IOReport resolved)")
            } else {
                (100.0_f64, 1500_u64, "relaxed (IOReport unresolved — can't vouch for this host)")
            };
        // `GITHUB_STEP_SUMMARY` shows the number on a passing run, where a bare `eprintln!` is discarded.
        if let Ok(summary_path) = std::env::var("GITHUB_STEP_SUMMARY") {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&summary_path) {
                let _ = writeln!(
                    f,
                    "- `host_probe` cost budget: max {max} ms, mean {mean:.1} ms over {} samples \
                     (tier: {tier}, mean ceiling {mean_ceiling_ms} ms, max ceiling {max_ceiling_ms} ms)",
                    costs.len()
                );
            }
        }
        // (#2828) Asserted on the MEAN: a max-only check went red on one stalled sample under `llvm-cov`.
        // The mean ceilings sit below the old max ones, so this tightens the guard.
        assert!(
            mean < mean_ceiling_ms,
            "the observer must stay within its {tier} budget of {mean_ceiling_ms}ms on the MEAN: \
             mean {mean:.1} ms, max {max} ms over {} samples",
            costs.len()
        );
        assert!(
            max < max_ceiling_ms,
            "one sample was pathologically slow even allowing for scheduling noise \
             ({tier}, max ceiling {max_ceiling_ms}ms): max {max} ms, mean {mean:.1} ms over {} samples",
            costs.len()
        );

        // Every field that IS present must be in range. Absence is allowed
        // (a future macOS could move any of these); a nonsense value is not.
        let cpu = s.cpu_pct.expect("mach tick deltas are always available on macOS");
        assert!(cpu <= 100, "cpu_pct out of range: {cpu}");
        for v in [s.mem_pct, s.gpu_pct].into_iter().flatten() {
            assert!(v <= 100, "percent field out of range: {v}");
        }
        assert!(src.mach, "mach counters are always available on macOS");
        assert!(src.thermal, "ProcessInfo.thermalState did not resolve");
        // Asserts the sources RESOLVED, so a moved IOReport path fails here instead of nulling every power
        // number. Opt-in via `DARKMUX_EXPECT_IOREPORT=1` because a hosted CI VM has none (#2108).
        if expect_ioreport() {
            assert!(
                src.ioreport,
                "IOReport did not load — if this fires on a new macOS, the framework moved again; \
                 see `ioreport::IOREPORT_PATHS`"
            );
            assert!(src.freq_tables, "the pmgr DVFS frequency tables did not resolve");
            assert!(src.ioreg_gpu, "the IOAccelerator IORegistry node did not resolve");
            assert!(
                s.power.is_some(),
                "IOReport resolved, so the Energy Model rails must produce a reading"
            );
            assert!(
                s.gpu_mhz.is_some(),
                "IOReport + freq tables resolved, so the GPU perf state must produce a frequency"
            );
        }

        let clusters = s.cpu_clusters.as_ref().expect("hw.perflevelN is reported on Apple Silicon");
        assert!(!clusters.is_empty(), "cpu_clusters is null when empty, never an empty vec");
        if expect_ioreport() {
            assert!(
                clusters.iter().any(|c| c.mhz.is_some()),
                "at least one perf-level cluster must match an IOReport group and get a frequency"
            );
        }
        for c in clusters {
            assert!(c.cores > 0, "a reported cluster has cores");
            if let Some(pct) = c.pct {
                assert!(pct <= 100, "cluster {} pct out of range: {pct}", c.name);
            }
            if let Some(mhz) = c.mhz {
                assert!(
                    (200..=10_000).contains(&mhz),
                    "cluster {} mhz outside any plausible SoC table: {mhz}",
                    c.name
                );
            }
        }
        if let Some(mhz) = s.gpu_mhz {
            assert!((50..=5_000).contains(&mhz), "gpu_mhz out of range: {mhz}");
        }
        if let Some(t) = &s.thermal {
            assert!(!t.state.is_empty());
            assert!(t.cpu_speed_limit_pct <= 100);
        }
        if let Some(p) = &s.power {
            // A Mac drawing more than 1 kW, or negative power, means the unit
            // scaling is wrong — the exact failure the closed unit set guards.
            let rails = [("cpu", p.cpu_mw), ("gpu", p.gpu_mw), ("ane", p.ane_mw)];
            for (name, mw) in rails.into_iter().filter_map(|(n, mw)| Some((n, mw?))).chain([("total", p.total_mw())]) {
                assert!(
                    (0.0..=1_000_000.0).contains(&mw),
                    "{name} power implausible ({mw} mW) — check the energy unit scaling"
                );
            }
        }
    }

    // (#2821) Pins the fields `battery_health_json` adds beyond the struct, from a specific fixture.
    #[test]
    fn the_battery_health_wire_pins_condition_word_and_its_two_source_fields() {
        let h = crate::host_probe::battery::BatteryHealth {
            health_condition: Some(String::new()),
            permanent_failure_status: Some(0),
            condition: Some("Check Battery".to_string()),
            cycle_count: Some(28),
            ..Default::default()
        };
        let v = serde_json::to_value(wire::BatteryHealthNow::from(&h)).unwrap();
        assert_eq!(v["condition_word"], "Normal", "the computed verdict, not the raw unreliable string");
        assert_eq!(v["health_condition"], "");
        assert_eq!(v["permanent_failure_status"], 0);
        assert_eq!(v["condition"], "Check Battery", "the raw string stays on the wire too, for debugging");

        // A real failure must show up on the wire too — proves the field
        // isn't just echoed at the empty/healthy fixture above.
        let failed = crate::host_probe::battery::BatteryHealth {
            health_condition: Some(String::new()),
            permanent_failure_status: Some(2),
            ..Default::default()
        };
        assert_eq!(serde_json::to_value(wire::BatteryHealthNow::from(&failed)).unwrap()["condition_word"], "Service Battery");
    }
}
