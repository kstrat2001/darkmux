//! The daemon's own host sampler for the stats drawer: no model calls, no process spawns, an in-memory ring,
//! each sample stamping its own cost. Why: #2107, #1833, #2108.

use darkmux_crew::host_probe::{
    battery, reduce_host_extras, BatteryHealth, BatterySample, HostExtraAt, HostProbe,
    HostSampleFull,
};
use darkmux_crew::host_probe::wire::{host_sample_now, BatteryHealthNow, PowerWindowWire, ThermalWindowWire};
use darkmux_crew::telemetry_sampler::{reduce_host_stats, HostSampleAt};
use darkmux_flow::payload::{
    BatteryCharge, BatteryTransition, LoadWindow, MachineBatteryHealthPayload, MachineBatteryPayload, MachineLoad,
    MachineThermalPayload,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bounded by entry count, not wall-clock span: the configured cadence is in the payload. Why: #2107.
const RING_CAPACITY: usize = 120;

/// Bounds shutdown latency to this, not a full sample interval.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Emits while idle every this many ticks: one tenth of the live rate. Why: #2413.
const IDLE_EMIT_MULTIPLIER: u64 = 10;

/// The probe stamps its own cost into the sample. Why: #2108.
#[derive(Debug, Clone)]
struct RingEntry {
    /// Wall-clock: this sampler has no dispatch start to be relative to.
    at_ms: u64,
    sample: HostSampleFull,
}

#[derive(Clone)]
pub(crate) struct HostSamplerRing {
    inner: Arc<Mutex<VecDeque<RingEntry>>>,
    /// So a laptop that slept for hours cannot bill the whole gap at the pre-sleep reading. Why: #2108.
    configured_interval_ms: Arc<std::sync::atomic::AtomicU64>,
    /// A machine fact, not a time series: refreshed hourly, so it is one latest value, not a ring entry.
    /// Why: #2705.
    battery_health: Arc<Mutex<Option<BatteryHealth>>>,
}

impl HostSamplerRing {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(RING_CAPACITY))),
            configured_interval_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            battery_health: Arc::new(Mutex::new(None)),
        }
    }

    fn push(&self, entry: RingEntry) {
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if g.len() >= RING_CAPACITY {
            g.pop_front();
        }
        g.push_back(entry);
    }

    /// Test-only: bypasses the real probe so the route's `load` shape is exercised without the machine.
    #[cfg(test)]
    pub(crate) fn push_for_test(&self, at_ms: u64, cpu: u64, mem: u64, gpu: u64, cost_ms: u64) {
        self.push(RingEntry {
            at_ms,
            sample: HostSampleFull {
                cost_ms,
                cpu_pct: Some(cpu),
                mem_pct: Some(mem),
                gpu_pct: Some(gpu),
                ..Default::default()
            },
        });
    }

    #[cfg(test)]
    pub(crate) fn snapshot_json(&self) -> Option<serde_json::Value> {
        self.snapshot().map(|load| serde_json::to_value(load).unwrap_or_default())
    }

    /// Test-only: exercises the sleep-gap cap against a scripted ring.
    #[cfg(test)]
    pub(crate) fn set_configured_interval_for_test(&self, ms: u64) {
        self.configured_interval_ms.store(ms, Ordering::Relaxed);
    }

    /// A field the probe could not read is `null`, never zero: "not measured" and "idle" differ.
    pub(crate) fn snapshot(&self) -> Option<MachineLoad> {
        let g = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let latest = g.back()?.clone();
        // The same reduction as the dispatch envelope's `host` block, so the two cannot disagree.
        let raw: Vec<HostSampleAt> = g
            .iter()
            .map(|e| HostSampleAt {
                at_ms: e.at_ms,
                cpu: e.sample.cpu_pct,
                mem: e.sample.mem_pct,
                gpu: e.sample.gpu_pct,
            })
            .collect();
        let stats = reduce_host_stats(&raw);
        // Why: #2108.
        let extras: Vec<HostExtraAt> = g
            .iter()
            .map(|e| HostExtraAt {
                at_ms: e.at_ms,
                power: e.sample.power,
                thermal: e.sample.thermal.clone(),
            })
            .collect();
        // `0` means `spawn` never configured this ring, so the sleep-gap cap has no cadence to guess from.
        let configured_interval_ms = match self.configured_interval_ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(ms),
        };
        let ex = reduce_host_extras(&extras, configured_interval_ms);
        // `raw` is non-empty: `latest` proved the ring holds an entry.
        let span_ms = raw.last().unwrap().at_ms.saturating_sub(raw.first().unwrap().at_ms);
        drop(g);

        // The shared `host_sample_now` mapping (#2111); battery health beside `now`/`window`, being a slow fact.
        // Why: #2705.
        let health = self.battery_health.lock().ok().and_then(|h| h.clone());
        Some(MachineLoad {
            battery_health: health.as_ref().map(BatteryHealthNow::from),
            now: host_sample_now(&latest.sample, latest.at_ms),
            window: LoadWindow {
                samples: stats.samples,
                span_ms,
                // Measured mean gap, not the configured cadence.
                interval_ms: stats.sample_interval_ms,
                cpu_pct: (&stats.cpu).into(),
                gpu_pct: (&stats.gpu).into(),
                mem_pct: (&stats.mem).into(),
                power_mw: ex.power.as_ref().map(PowerWindowWire::from),
                // The same reduction as `above_nominal_ms`, so the two cannot disagree. Why: #2775.
                thermal: ex.thermal.as_ref().map(ThermalWindowWire::from),
                energy_mwh: ex.energy_mwh,
            },
        })
    }
}

pub(crate) fn ring() -> &'static HostSamplerRing {
    static RING: std::sync::OnceLock<HostSamplerRing> = std::sync::OnceLock::new();
    RING.get_or_init(HostSamplerRing::new)
}

/// `Warn` only on a rise into `serious` or `critical`; `machine_id` is left for the write-time stamp.
/// Why: #2111.
fn build_thermal_transition_record(
    from: &str,
    to: &str,
    sample: &HostSampleFull,
    sampled_at_ms: u64,
) -> darkmux_flow::FlowRecord {
    build_thermal_transition_record_with(from, to, sample, sampled_at_ms, darkmux_crew::host_source::provenance())
}

/// Provenance passed in so the scripted branch is testable: an unstamped escalation is a fictional heat alarm.
/// Why: #2779.
fn build_thermal_transition_record_with(
    from: &str,
    to: &str,
    sample: &HostSampleFull,
    sampled_at_ms: u64,
    provenance: &darkmux_crew::host_source::Provenance,
) -> darkmux_flow::FlowRecord {
    use darkmux_crew::host_probe::thermal_severity;
    let rising_into_elevated =
        thermal_severity(to) > thermal_severity(from) && thermal_severity(to) >= thermal_severity("serious");
    let level = if rising_into_elevated {
        darkmux_flow::Level::Warn
    } else {
        darkmux_flow::Level::Info
    };
    let mut payload = darkmux_flow::Payload::MachineThermal(MachineThermalPayload {
        from: from.to_string(),
        to: to.to_string(),
        cpu_speed_limit_pct: sample.thermal.as_ref().map(|t| t.cpu_speed_limit_pct),
        power_mw_total: sample.power.as_ref().map(|p| p.total_mw().round() as i64),
        sampled_at_ms,
        simulated_host_source: None,
    });
    darkmux_crew::host_source::stamp_with(provenance, &mut payload);
    let display_name = darkmux_flow::resolve_machine_id().unwrap_or_else(|| "unknown".to_string());
    darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level,
        category: darkmux_flow::Category::Machinery,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Dispatch,
        action: darkmux_flow::FlowAction::MachineThermal,
        handle: display_name,
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(darkmux_flow::FlowSource::HostSampler),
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

/// An absent reading changes nothing, the first reading seeds silently, and only a different state emits,
/// gap or not. Why: #2111.
fn thermal_edge(
    prev: Option<&str>,
    sample: &HostSampleFull,
    sampled_at_ms: u64,
) -> (Option<String>, Option<darkmux_flow::FlowRecord>) {
    let Some(t) = sample.thermal.as_ref() else {
        return (prev.map(str::to_string), None);
    };
    match prev {
        None => (Some(t.state.clone()), None),
        Some(p) if p == t.state => (Some(t.state.clone()), None),
        Some(p) => {
            let rec = build_thermal_transition_record(p, &t.state, sample, sampled_at_ms);
            (Some(t.state.clone()), Some(rec))
        }
    }
}

/// Pure and integer-only so an hourly cadence is testable; `0` is never (zero-means-off), unlike a naive `>=`.
/// Why: #2705, #2775.
fn interval_due(ms_since_last: u64, interval_ms: u64) -> bool {
    interval_ms != 0 && ms_since_last >= interval_ms
}

/// Always `Info`: darkmux does not adjudicate inventory numbers. Carries no `simulated_host_source` because
/// `health()` never reads the facade (`StampDuty::Exempt`). Why: #2705.
fn build_battery_health_record(
    health: &BatteryHealth,
    poll_interval_ms: u64,
    sampled_at_ms: u64,
) -> darkmux_flow::FlowRecord {
    let payload = darkmux_flow::Payload::MachineBatteryHealth(MachineBatteryHealthPayload {
        health: BatteryHealthNow::from(health),
        poll_interval_ms,
        sampled_at_ms,
    });
    let display_name = darkmux_flow::resolve_machine_id().unwrap_or_else(|| "unknown".to_string());
    darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level: darkmux_flow::Level::Info,
        category: darkmux_flow::Category::Machinery,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Dispatch,
        action: darkmux_flow::FlowAction::MachineBatteryHealth,
        handle: display_name,
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(darkmux_flow::FlowSource::HostSampler),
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

/// Unlike [`thermal_edge`], the first reading emits: a health record is an inventory, and an unchanging
/// battery would otherwise never report it. Why: #2705.
fn battery_health_edge(
    prev: Option<&BatteryHealth>,
    now: Option<&BatteryHealth>,
    poll_interval_ms: u64,
    sampled_at_ms: u64,
) -> (Option<BatteryHealth>, Option<darkmux_flow::FlowRecord>) {
    let Some(h) = now else {
        return (prev.cloned(), None);
    };
    // Against the last recorded reading, so a slow loss of a few mAh per poll is still recorded.
    if prev.is_some_and(|p| same_health(p, h)) {
        return (prev.cloned(), None);
    }
    (Some(h.clone()), Some(build_battery_health_record(h, poll_interval_ms, sampled_at_ms)))
}

/// Temperature, hours and time-at-charge move every poll, so comparing them emitted a record hourly.
/// Why: #2705.
fn same_health(a: &BatteryHealth, b: &BatteryHealth) -> bool {
    // Capacity estimates wobble by a few mAh between polls; only a move past 1% of design counts as wear.
    let tol = a.design_capacity_mah.or(b.design_capacity_mah).map(|d| d / 100).unwrap_or(0);
    let close = |x: Option<u64>, y: Option<u64>| match (x, y) {
        (Some(x), Some(y)) => x.abs_diff(y) <= tol,
        (x, y) => x == y,
    };
    a.cycle_count == b.cycle_count
        && a.design_capacity_mah == b.design_capacity_mah
        && close(a.raw_max_capacity_mah, b.raw_max_capacity_mah)
        && close(a.nominal_charge_capacity_mah, b.nominal_charge_capacity_mah)
        && a.condition == b.condition
        && a.health_condition == b.health_condition
        && a.permanent_failure_status == b.permanent_failure_status
}

/// Against the same `power.min_battery_pct` the gate enforces, so stream and gate cannot disagree.
/// Why: #2705, #2706.
fn battery_transitions(prev: &BatterySample, now: &BatterySample, floor_pct: u8) -> Vec<BatteryTransition> {
    let mut out = Vec::new();
    match (prev.on_ac, now.on_ac) {
        (true, false) => out.push(BatteryTransition::ToBattery),
        (false, true) => out.push(BatteryTransition::ToAc),
        _ => {}
    }
    let was_below = prev.charge_pct < floor_pct;
    let is_below = now.charge_pct < floor_pct;
    if !was_below && is_below {
        out.push(BatteryTransition::BelowFloor);
    } else if was_below && !is_below {
        out.push(BatteryTransition::AtOrAboveFloor);
    }
    out
}

/// `Warn` only for `below-floor`, the one that changes what the machine does. Why: #2705, #2706.
fn build_battery_transition_record(
    transitions: &[BatteryTransition],
    from: &BatterySample,
    to: &BatterySample,
    floor_pct: u8,
    sampled_at_ms: u64,
) -> darkmux_flow::FlowRecord {
    build_battery_transition_record_with(
        transitions,
        from,
        to,
        floor_pct,
        sampled_at_ms,
        darkmux_crew::host_source::provenance(),
    )
}

/// Provenance passed in: `below-floor` pauses a dispatch, so a fabricated one must be marked. Why: #2779.
fn build_battery_transition_record_with(
    transitions: &[BatteryTransition],
    from: &BatterySample,
    to: &BatterySample,
    floor_pct: u8,
    sampled_at_ms: u64,
    provenance: &darkmux_crew::host_source::Provenance,
) -> darkmux_flow::FlowRecord {
    let level = if transitions.contains(&BatteryTransition::BelowFloor) {
        darkmux_flow::Level::Warn
    } else {
        darkmux_flow::Level::Info
    };
    let mut payload = darkmux_flow::Payload::MachineBattery(MachineBatteryPayload {
        transitions: transitions.to_vec(),
        from: BatteryCharge::from(from),
        to: BatteryCharge::from(to),
        // Recorded so a reader is not left to guess which floor was in force.
        floor_pct,
        floor_field: darkmux_crew::power_policy::FLOOR_FIELD.to_string(),
        sampled_at_ms,
        simulated_host_source: None,
    });
    darkmux_crew::host_source::stamp_with(provenance, &mut payload);
    let display_name = darkmux_flow::resolve_machine_id().unwrap_or_else(|| "unknown".to_string());
    darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level,
        category: darkmux_flow::Category::Machinery,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Dispatch,
        action: darkmux_flow::FlowAction::MachineBattery,
        handle: display_name,
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: Some(darkmux_flow::FlowSource::HostSampler),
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

/// The same contract as [`thermal_edge`]. Why: #2705.
fn battery_edge(
    prev: Option<&BatterySample>,
    sample: &HostSampleFull,
    floor_pct: u8,
    sampled_at_ms: u64,
) -> (Option<BatterySample>, Option<darkmux_flow::FlowRecord>) {
    let Some(b) = sample.battery.as_ref() else {
        return (prev.copied(), None);
    };
    let Some(p) = prev else {
        return (Some(*b), None);
    };
    let transitions = battery_transitions(p, b, floor_pct);
    if transitions.is_empty() {
        return (Some(*b), None);
    }
    let rec = build_battery_transition_record(&transitions, p, b, floor_pct, sampled_at_ms);
    (Some(*b), Some(rec))
}

/// The measured gap since the previous emission, or the configured cadence on the first one.
/// Why: #2413.
fn machine_telemetry_effective_interval_ms(
    last_emit_at_ms: Option<u64>,
    at_ms: u64,
    interval_ms: u64,
    emit_every_n_ticks: u64,
) -> u64 {
    match last_emit_at_ms {
        Some(last) => at_ms.saturating_sub(last),
        None => interval_ms.saturating_mul(emit_every_n_ticks),
    }
}

pub(crate) fn real_probe() -> impl FnMut() -> HostSampleFull {
    let mut probe = HostProbe::new();
    move || probe.sample()
}

/// A fake source in a test, so cadence assertions never hinge on how long this host reads itself. Why: #3621.
pub(crate) fn spawn<F, S>(
    interval_ms: u64,
    ring: HostSamplerRing,
    stop_flag: Arc<AtomicBool>,
    source: F,
) -> Option<std::thread::JoinHandle<()>>
where
    F: FnOnce() -> S + Send + 'static,
    S: FnMut() -> HostSampleFull,
{
    if interval_ms == 0 {
        return None;
    }
    // Recorded once for the sleep-gap cap, not re-resolved per request.
    ring.configured_interval_ms.store(interval_ms, Ordering::Relaxed);
    let interval = Duration::from_millis(interval_ms);
    Some(std::thread::spawn(move || {
        let mut sample_host = source();
        // Why: #2111.
        let mut known_thermal_state: Option<String> = None;
        // Two clocks on purpose: health on the telemetry cadence would be a kernel read per tick. Why: #2705.
        let mut known_battery: Option<BatterySample> = None;
        let mut known_battery_health: Option<BatteryHealth> = None;
        // Seeded past the interval so the first tick polls. Why: #2705.
        let mut ms_since_health_poll: u64 = u64::MAX;
        let mut prev_tick_at_ms: Option<u64> = None;
        // `None`: not the singleton `machine.telemetry` emitter; the ring samples either way. Why: #2413.
        let mut sampler_lock: Option<darkmux_crew::host_sampler_lock::SamplerLockGuard> = None;
        // Independent of the ring's cadence, which stays at `interval_ms`. Why: #2413.
        let mut ticks_since_emit: u64 = 0;
        // Re-probed every tick. Why: #2413.
        let mut cached_live: bool;
        // Why: #2413.
        let mut last_emit_at_ms: Option<u64> = None;
        loop {
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }

            let sample = sample_host();
            // The shared epoch-ms read, so a chart of both producers compares one clock. Why: #2111.
            let at_ms = darkmux_crew::host_probe::epoch_ms_now();
            // Why: #2111.
            let (next_state, transition) = thermal_edge(known_thermal_state.as_deref(), &sample, at_ms);
            known_thermal_state = next_state;
            if let Some(rec) = transition {
                let _ = darkmux_flow::record(rec);
            }

            // A desktop's permanent `None` emits nothing, ever. Why: #2705.
            let floor_pct = darkmux_types::config_access::power_min_battery_pct();
            let (next_battery, battery_transition) =
                battery_edge(known_battery.as_ref(), &sample, floor_pct, at_ms);
            known_battery = next_battery;
            if let Some(rec) = battery_transition {
                let _ = darkmux_flow::record(rec);
            }

            // Off the measured gap, not a tick count, which would lie across a host sleep. Why: #2705.
            ms_since_health_poll = match prev_tick_at_ms {
                Some(prev) => ms_since_health_poll.saturating_add(at_ms.saturating_sub(prev)),
                None => ms_since_health_poll,
            };
            prev_tick_at_ms = Some(at_ms);
            if interval_due(ms_since_health_poll, battery::HEALTH_POLL_INTERVAL_MS) {
                ms_since_health_poll = 0;
                let (next_health, health_record) = battery_health_edge(
                    known_battery_health.as_ref(),
                    battery::health().as_ref(),
                    battery::HEALTH_POLL_INTERVAL_MS,
                    at_ms,
                );
                known_battery_health = next_health;
                // Refreshed on every poll, not only on a change, so "what is it now" always has an answer.
                if let Ok(mut slot) = ring.battery_health.lock() {
                    slot.clone_from(&known_battery_health);
                }
                if let Some(rec) = health_record {
                    let _ = darkmux_flow::record(rec);
                }
            }

            // Re-probed every tick: probing only before an emission left an idle machine blind for up to ten ticks.
            // Why: #2413.
            let probe_start = Instant::now();
            cached_live = crate::runs::any_dispatch_live_locally(at_ms, crate::runs::stale_after_ms());
            let liveness_probe_ms = probe_start.elapsed().as_millis() as u64;

            // Re-acquired every tick while not held; a fresh lock declining is the expected steady state. Why: #2413.
            if sampler_lock.is_none() {
                sampler_lock = darkmux_crew::host_sampler_lock::try_acquire("daemon", interval_ms);
            }
            if let Some(guard) = sampler_lock.as_ref() {
                if guard.heartbeat(interval_ms) {
                    ticks_since_emit += 1;
                    // Only the flow-record write is gated by live/idle; the ring sampled regardless. Why: #2413.
                    let emit_every_n_ticks = if cached_live { 1 } else { IDLE_EMIT_MULTIPLIER };
                    if ticks_since_emit >= emit_every_n_ticks {
                        ticks_since_emit = 0;
                        // Measured gap, so a tick that ran late reports what happened. Why: #2413.
                        let effective_interval_ms =
                            machine_telemetry_effective_interval_ms(last_emit_at_ms, at_ms, interval_ms, emit_every_n_ticks);
                        last_emit_at_ms = Some(at_ms);
                        let mut rec = darkmux_crew::host_probe::build_machine_scoped_telemetry_record(
                            &sample,
                            at_ms,
                            effective_interval_ms,
                        );
                        // The liveness probe is part of this record's write cost, so it is stamped. Why: #2413.
                        if let Some(darkmux_flow::Payload::MachineTelemetry(p)) = rec.payload.as_mut() {
                            p.liveness_probe_ms = Some(liveness_probe_ms);
                        }
                        let _ = darkmux_flow::record(rec);
                    }
                } else {
                    // Lost the lock to a steal race: stop emitting until the next tick's re-acquire.
                    sampler_lock = None;
                }
            }

            // A tick where every field failed is still recorded: its cost is part of the observer-cost claim.
            ring.push(RingEntry { at_ms, sample });

            let mut slept = Duration::ZERO;
            while slept < interval {
                if stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                let nap = STOP_POLL_INTERVAL.min(interval - slept);
                std::thread::sleep(nap);
                slept += nap;
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_crew::host_probe::battery::HOUR_MS;
    use darkmux_crew::host_probe::ChargeState;
    use darkmux_crew::host_probe::{CpuCluster, PowerSample, ThermalSample};
    use std::time::Instant;
    use tempfile::TempDir;

    fn entry(at_ms: u64, cpu: u64, mem: u64, gpu: u64, cost_ms: u64) -> RingEntry {
        RingEntry {
            at_ms,
            sample: HostSampleFull {
                cost_ms,
                cpu_pct: Some(cpu),
                mem_pct: Some(mem),
                gpu_pct: Some(gpu),
                ..Default::default()
            },
        }
    }

    // ── #2705: battery charge transitions + the hourly health cadence ──

    fn battery_at(pct: u8, on_ac: bool) -> BatterySample {
        BatterySample {
            charge_pct: pct,
            on_ac,
            charging: on_ac,
            state: if on_ac { ChargeState::Charging } else { ChargeState::Discharging },
            minutes_to_empty: None,
        }
    }

    fn sample_with_battery(b: Option<BatterySample>) -> HostSampleFull {
        HostSampleFull { battery: b, ..Default::default() }
    }

    #[test]
    fn a_machine_with_no_battery_never_emits_a_transition_however_long_it_runs() {
        // The hub must not fill the fleet stream with battery records it has no battery for.
        let mut known: Option<BatterySample> = None;
        for tick in 0..50u64 {
            let (next, rec) = battery_edge(known.as_ref(), &sample_with_battery(None), 50, tick * 5_000);
            known = next;
            assert!(rec.is_none(), "tick {tick}: no battery ⇒ no record, ever");
        }
        assert!(known.is_none(), "an absent reading must not seed a state");
    }

    #[test]
    fn the_first_battery_reading_seeds_silently_because_it_is_not_a_transition() {
        let (known, rec) = battery_edge(None, &sample_with_battery(Some(battery_at(80, true))), 50, 1_000);
        assert!(rec.is_none(), "there is nothing to have transitioned FROM");
        assert_eq!(known.map(|b| b.charge_pct), Some(80), "but the baseline is now known");
    }

    #[test]
    fn going_onto_battery_and_back_to_ac_each_emit_once() {
        let on_ac = battery_at(80, true);
        let unplugged = battery_at(80, false);

        let (known, rec) = battery_edge(Some(&on_ac), &sample_with_battery(Some(unplugged)), 50, 1_000);
        let rec = rec.expect("unplugging is a transition");
        assert_eq!(rec.action, darkmux_flow::FlowAction::MachineBattery);
        assert!(
            matches!(rec.level, darkmux_flow::Level::Info),
            "normal laptop life is not a warning"
        );
        let p = rec.payload_json();
        assert_eq!(p["transitions"], serde_json::json!(["to-battery"]));
        assert_eq!(p["from"]["on_ac"], true);
        assert_eq!(p["to"]["on_ac"], false);

        let (known, rec) = battery_edge(known.as_ref(), &sample_with_battery(Some(unplugged)), 50, 3_000);
        assert!(rec.is_none(), "an unchanged state is not a transition");

        let (_, rec) = battery_edge(known.as_ref(), &sample_with_battery(Some(on_ac)), 50, 5_000);
        let p = rec.expect("replugging is a transition").payload_json();
        assert_eq!(p["transitions"], serde_json::json!(["to-ac"]));
    }

    #[test]
    fn crossing_the_floor_downward_warns_and_names_the_floor_it_was_judged_against() {
        let above = battery_at(51, false);
        let below = battery_at(49, false);
        let (_, rec) = battery_edge(Some(&above), &sample_with_battery(Some(below)), 50, 1_000);
        let rec = rec.expect("crossing the floor is a transition");
        assert!(
            matches!(rec.level, darkmux_flow::Level::Warn),
            "below-floor is the one transition that changes what the machine will DO"
        );
        let p = rec.payload_json();
        assert_eq!(p["transitions"], serde_json::json!(["below-floor"]));
        assert_eq!(p["floor_pct"], 50);
        assert_eq!(p["floor_field"], darkmux_crew::power_policy::FLOOR_FIELD);
    }

    #[test]
    fn exactly_at_the_floor_is_not_a_crossing_matching_the_gate_that_enforces_it() {
        // `start_decision` starts at the floor, so landing on it is not "below-floor" here either.
        let above = battery_at(51, false);
        let at = battery_at(50, false);
        let (_, rec) = battery_edge(Some(&above), &sample_with_battery(Some(at)), 50, 1_000);
        assert!(rec.is_none(), "50 with a floor of 50 has not crossed anything");
    }

    #[test]
    fn recovering_past_the_floor_emits_and_is_only_info() {
        let below = battery_at(20, false);
        let recovered = battery_at(50, true);
        let (_, rec) = battery_edge(Some(&below), &sample_with_battery(Some(recovered)), 50, 1_000);
        let rec = rec.expect("recovery is a transition");
        assert!(matches!(rec.level, darkmux_flow::Level::Info));
        let p = rec.payload_json();
        assert_eq!(p["transitions"], serde_json::json!(["to-ac", "at-or-above-floor"]));
    }

    #[test]
    fn an_absent_reading_mid_series_holds_the_known_state_rather_than_resetting_it() {
        let below = battery_at(20, false);
        let (known, _) = battery_edge(Some(&battery_at(60, false)), &sample_with_battery(Some(below)), 50, 1_000);
        let (held, rec) = battery_edge(known.as_ref(), &sample_with_battery(None), 50, 3_000);
        assert!(rec.is_none());
        assert_eq!(held.map(|b| b.charge_pct), Some(20), "a failed probe is not evidence anything moved");
    }

    // ── The hourly health cadence, driven by an INJECTED clock ──

    #[test]
    fn the_health_poll_is_due_only_once_the_injected_gap_reaches_the_interval() {
        let hour = battery::HEALTH_POLL_INTERVAL_MS;
        assert!(!interval_due(0, hour));
        assert!(!interval_due(hour - 1, hour), "one millisecond short is not due");
        assert!(interval_due(hour, hour), "exactly at the interval is due");
        assert!(interval_due(hour * 3, hour), "a long gap (a host sleep) is still just due");
    }

    #[test]
    fn a_zero_health_interval_means_never_poll_not_poll_continuously() {
        assert!(!interval_due(0, 0));
        assert!(!interval_due(u64::MAX, 0));
    }

    #[test]
    fn the_seeded_accumulator_makes_the_first_tick_due_at_daemon_start() {
        // Pins the `u64::MAX` seed, so a refactor to `0` is caught.
        assert!(
            interval_due(u64::MAX, battery::HEALTH_POLL_INTERVAL_MS),
            "the daemon's first tick must poll rather than wait an hour"
        );
    }

    fn health_with(cycles: u64) -> BatteryHealth {
        BatteryHealth {
            cycle_count: Some(cycles),
            design_capacity_mah: Some(6249),
            raw_max_capacity_mah: Some(5648),
            ..Default::default()
        }
    }

    #[test]
    fn the_first_health_reading_is_emitted_because_it_is_an_inventory_not_an_edge() {
        let (known, rec) = battery_health_edge(None, Some(&health_with(26)), 3_600_000, 1_000);
        let rec = rec.expect("the first reading IS the machine fact");
        assert_eq!(rec.action, darkmux_flow::FlowAction::MachineBatteryHealth);
        assert!(
            matches!(rec.level, darkmux_flow::Level::Info),
            "inventory numbers are not a verdict"
        );
        assert_eq!(known.map(|h| h.cycle_count), Some(Some(26)));
    }

    #[test]
    fn an_unchanged_health_reading_emits_nothing_however_many_hours_pass() {
        let h = health_with(26);
        let (mut known, _) = battery_health_edge(None, Some(&h), 3_600_000, 0);
        for hour in 1..=24u64 {
            let (next, rec) = battery_health_edge(known.as_ref(), Some(&h), 3_600_000, hour * 3_600_000);
            known = next;
            assert!(
                rec.is_none(),
                "hour {hour}: emitting anyway would add 24 identical rows a day to a stream this \
                 feature is supposed to keep quiet"
            );
        }
    }

    #[test]
    fn temperature_and_running_totals_moving_is_not_a_health_change() {
        // Why: #2705.
        let mut h = health_with(28);
        h.temperature_c = Some(30.77);
        h.total_operating_ms = Some(5358 * HOUR_MS);
        h.time_at_soc_ms = Some(vec![0, 14 * HOUR_MS, 1938 * HOUR_MS]);
        let (mut known, _) = battery_health_edge(None, Some(&h), 3_600_000, 0);
        for hour in 1..=24u64 {
            let mut later = h.clone();
            later.temperature_c = Some(30.0 + hour as f64 / 10.0);
            later.total_operating_ms = Some((5358 + hour) * HOUR_MS);
            later.time_at_soc_ms = Some(vec![0, 14 * HOUR_MS, (1938 + hour) * HOUR_MS]);
            let (next, rec) = battery_health_edge(known.as_ref(), Some(&later), 3_600_000, hour * 3_600_000);
            known = next;
            assert!(rec.is_none(), "hour {hour}: only temperature/totals moved, which is not a health change");
        }
    }

    #[test]
    fn a_few_mah_of_capacity_jitter_is_not_a_health_change() {
        // Why: #2705.
        let mut h = health_with(28);
        h.raw_max_capacity_mah = Some(5702);
        h.nominal_charge_capacity_mah = Some(5854);
        let (mut known, _) = battery_health_edge(None, Some(&h), 3_600_000, 0);
        for (hour, (raw, nom)) in [(5700, 5852), (5703, 5855), (5698, 5850), (5701, 5853)].into_iter().enumerate() {
            let mut j = h.clone();
            j.raw_max_capacity_mah = Some(raw);
            j.nominal_charge_capacity_mah = Some(nom);
            let (next, rec) = battery_health_edge(known.as_ref(), Some(&j), 3_600_000, (hour as u64 + 1) * 3_600_000);
            known = next;
            assert!(rec.is_none(), "{raw}/{nom} mAh is jitter, not wear");
        }
    }

    #[test]
    fn slow_capacity_loss_is_recorded_once_it_adds_up() {
        let mut h = health_with(28);
        h.raw_max_capacity_mah = Some(5700);
        let (mut known, _) = battery_health_edge(None, Some(&h), 3_600_000, 0);
        let mut emitted = Vec::new();
        for hour in 1..=10u64 {
            let mut later = h.clone();
            later.raw_max_capacity_mah = Some(5700 - 10 * hour);
            let (next, rec) = battery_health_edge(known.as_ref(), Some(&later), 3_600_000, hour * 3_600_000);
            known = next;
            if rec.is_some() {
                emitted.push(hour);
            }
        }
        assert_eq!(emitted.len(), 1, "one record once the loss passes 1% of original, got {emitted:?}");
    }

    #[test]
    fn a_condition_change_alone_is_a_health_change() {
        let h = health_with(28);
        let (known, _) = battery_health_edge(None, Some(&h), 3_600_000, 0);
        let mut worse = h.clone();
        worse.health_condition = Some("Service Recommended".into());
        let (_, rec) = battery_health_edge(known.as_ref(), Some(&worse), 3_600_000, 3_600_000);
        assert!(rec.is_some(), "a condition change must be recorded");
    }

    #[test]
    fn a_changed_health_value_emits_with_the_cadence_that_produced_it() {
        let (known, _) = battery_health_edge(None, Some(&health_with(26)), 3_600_000, 0);
        let (_, rec) = battery_health_edge(known.as_ref(), Some(&health_with(27)), 3_600_000, 3_600_000);
        let p = rec.expect("a real movement").payload_json();
        assert_eq!(p["cycle_count"], 27);
        assert_eq!(
            p["poll_interval_ms"], 3_600_000,
            "the cadence is a RECORDED knob — an artifact must say what produced it"
        );
        assert_eq!(p["sampled_at_ms"], 3_600_000, "stamped with when it was observed, not when it was read back");
        assert_eq!(p["raw_capacity_pct"], 90.4);
        assert!(p.get("nominal_capacity_pct").is_some(), "the other reading is recorded too: {p}");
    }

    #[test]
    fn a_failed_health_poll_holds_the_last_known_reading_and_emits_nothing() {
        let (known, _) = battery_health_edge(None, Some(&health_with(26)), 3_600_000, 0);
        let (held, rec) = battery_health_edge(known.as_ref(), None, 3_600_000, 3_600_000);
        assert!(rec.is_none(), "an absent reading is not a change");
        assert_eq!(held.map(|h| h.cycle_count), Some(Some(26)));
    }

    #[test]
    fn a_desktop_never_emits_a_health_record_at_all() {
        let mut known: Option<BatteryHealth> = None;
        for hour in 0..48u64 {
            let (next, rec) = battery_health_edge(known.as_ref(), None, 3_600_000, hour * 3_600_000);
            known = next;
            assert!(rec.is_none(), "hour {hour}");
        }
        assert!(known.is_none());
    }

    #[test]
    fn the_snapshot_carries_battery_health_as_a_machine_fact_beside_the_window() {
        let ring = HostSamplerRing::new();
        ring.push(entry(0, 50, 60, 70, 5));
        let v = ring.snapshot_json().expect("samples present");
        assert!(v["battery_health"].is_null(), "no health polled yet ⇒ null, never a fabricated block");
        assert!(
            v["window"].get("battery_health").is_none(),
            "health is not a time series and must not sit inside the window reduction"
        );

        *ring.battery_health.lock().expect("lock") = Some(health_with(26));
        let v = ring.snapshot_json().expect("samples present");
        assert_eq!(v["battery_health"]["cycle_count"], 26);
        assert_eq!(v["battery_health"]["raw_capacity_pct"], 90.4);
    }

    #[test]
    fn the_now_block_carries_charge_and_reads_null_on_a_machine_with_no_battery() {
        let ring = HostSamplerRing::new();
        ring.push(RingEntry { at_ms: 0, sample: sample_with_battery(None) });
        let v = ring.snapshot_json().expect("samples present");
        assert!(v["now"]["battery"].is_null(), "not measured must never serialize as a zero");

        let ring = HostSamplerRing::new();
        ring.push(RingEntry {
            at_ms: 0,
            sample: sample_with_battery(Some(BatterySample {
                charge_pct: 42,
                on_ac: false,
                charging: false,
                state: ChargeState::Discharging,
                minutes_to_empty: None,
            })),
        });
        let v = ring.snapshot_json().expect("samples present");
        assert_eq!(v["now"]["battery"]["charge_pct"], 42);
        assert_eq!(v["now"]["battery"]["on_ac"], false);
        assert!(
            v["now"]["battery"]["minutes_to_empty"].is_null(),
            "no estimate must read null, never 0 — they are opposite claims"
        );
    }

    #[test]
    fn empty_ring_snapshots_to_none() {
        let ring = HostSamplerRing::new();
        assert!(ring.snapshot_json().is_none(), "no samples yet ⇒ no load block");
    }

    #[test]
    fn snapshot_reflects_latest_now_and_reduced_window() {
        let ring = HostSamplerRing::new();
        ring.push(entry(0, 50, 60, 70, 5));
        ring.push(entry(2000, 90, 65, 85, 6));
        ring.push(entry(4000, 40, 62, 30, 4));

        let v = ring.snapshot_json().expect("samples present");
        assert_eq!(v["now"]["cpu_pct"], 40, "now reflects the LATEST sample");
        assert_eq!(v["now"]["mem_pct"], 62);
        assert_eq!(v["now"]["gpu_pct"], 30);
        assert_eq!(v["now"]["sampled_at_ms"], 4000);
        // Why: #2108.
        assert_eq!(v["now"]["sampler_cost_ms"], 4);

        assert_eq!(v["window"]["samples"], 3);
        assert_eq!(v["window"]["span_ms"], 4000);
        assert_eq!(v["window"]["interval_ms"], 2000, "measured mean gap");
        assert_eq!(v["window"]["cpu_pct"]["max"], 90, "peak reused via reduce_host_stats");
        assert_eq!(v["window"]["cpu_pct"]["mean"], 60.0);
    }

    #[test]
    fn unmeasured_fields_are_null_never_zero() {
        let ring = HostSamplerRing::new();
        ring.push(entry(0, 50, 60, 70, 5));
        let v = ring.snapshot_json().expect("samples present");
        for key in ["cpu_clusters", "gpu_mhz", "gpu_mem_bytes", "thermal", "power_mw"] {
            assert!(
                v["now"][key].is_null(),
                "`now.{key}` must be null when unmeasured, got {}",
                v["now"][key]
            );
        }
        for key in ["power_mw", "thermal", "energy_mwh"] {
            assert!(
                v["window"][key].is_null(),
                "`window.{key}` must be null when unmeasured"
            );
        }
    }

    #[test]
    fn snapshot_carries_the_2108_blocks_when_the_probe_read_them() {
        let ring = HostSamplerRing::new();
        // `spawn` records the cadence before the first sample lands, so the sleep-gap cap applies. Why: #2108.
        ring.set_configured_interval_for_test(5000);
        let mk = |at_ms: u64| RingEntry {
            at_ms,
            sample: HostSampleFull {
                cost_ms: 7,
                cpu_pct: Some(19),
                cpu_clusters: Some(vec![
                    CpuCluster { name: "Super".into(), cores: 6, pct: Some(40), mhz: Some(4200) },
                    CpuCluster {
                        name: "Performance".into(),
                        cores: 12,
                        pct: Some(12),
                        mhz: Some(3100),
                    },
                ]),
                mem_pct: Some(51),
                gpu_pct: Some(0),
                gpu_mhz: Some(338),
                gpu_mem_bytes: Some(51_003_392),
                thermal: Some(ThermalSample {
                    state: "nominal".into(),
                    cpu_speed_limit_pct: 100,
                }),
                power: Some(PowerSample::rails(1200.0, 30.0, 0.0)),
                sensors: None,
                battery: Some(BatterySample {
                    charge_pct: 73,
                    on_ac: false,
                    charging: false,
                    state: ChargeState::Discharging,
                    minutes_to_empty: Some(184),
                }),
            },
        };
        ring.push(mk(0));
        // An hour apart, far past the cadence's 15000ms cap, so the cap engages.
        ring.push(mk(3_600_000));

        let v = ring.snapshot_json().expect("samples present");
        assert_eq!(v["now"]["sampler_cost_ms"], 7);
        assert_eq!(v["now"]["cpu_clusters"][0]["name"], "Super");
        assert_eq!(v["now"]["cpu_clusters"][0]["cores"], 6);
        assert_eq!(v["now"]["cpu_clusters"][0]["mhz"], 4200);
        assert_eq!(v["now"]["cpu_clusters"][1]["pct"], 12);
        assert_eq!(v["now"]["gpu_mhz"], 338);
        assert_eq!(v["now"]["gpu_mem_bytes"], 51_003_392u64);
        assert_eq!(v["now"]["thermal"]["state"], "nominal");
        assert_eq!(v["now"]["thermal"]["cpu_speed_limit_pct"], 100);
        assert_eq!(v["now"]["power_mw"]["cpu"], 1200);
        assert_eq!(v["now"]["power_mw"]["gpu"], 30);
        assert_eq!(
            v["now"]["power_mw"]["total"], 1230,
            "total is emitted, never left to the client to add"
        );

        assert_eq!(v["window"]["power_mw"]["total"]["max"], 1230);
        assert_eq!(v["window"]["thermal"]["worst_state"], "nominal");
        assert_eq!(v["window"]["thermal"]["min_cpu_speed_limit_pct"], 100);
        // Capped at 3x the 5000ms cadence: 1230 * 15000 / 3.6e6 = 5.125 mWh. Why: #2108.
        let e = v["window"]["energy_mwh"].as_f64().expect("energy");
        assert!((e - 5.125).abs() < 0.001, "got {e}, expected the capped 5.125 mWh, not 1230");
    }

    #[test]
    fn ring_drops_oldest_beyond_capacity() {
        let ring = HostSamplerRing::new();
        for i in 0..(RING_CAPACITY + 5) {
            ring.push(entry(i as u64 * 1000, 1, 1, 1, 1));
        }
        let v = ring.snapshot_json().expect("samples present");
        assert_eq!(v["window"]["samples"], RING_CAPACITY as u64, "capped at RING_CAPACITY");
        let expected_span = (RING_CAPACITY as u64 - 1) * 1000;
        assert_eq!(v["window"]["span_ms"], expected_span);
    }

    #[test]
    fn interval_zero_disables_the_sampler_no_thread_spawned() {
        let ring = HostSamplerRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = spawn(0, ring.clone(), stop, test_source);
        assert!(handle.is_none(), "0ms interval must not spawn a thread");
        assert!(ring.snapshot_json().is_none(), "and the ring stays empty");
    }

    /// Why: #2762.
    #[serial_test::serial]
    #[test]
    fn spawned_sampler_populates_the_ring_and_stops_promptly() {
        with_isolated_env(|_flows_dir| {
        let ring = HostSamplerRing::new();
        let stop = Arc::new(AtomicBool::new(false));
        let handle = spawn(50, ring.clone(), Arc::clone(&stop), test_source);
        assert!(handle.is_some(), "non-zero interval spawns a thread");

        // The deadline is only a hang guard.
        let deadline = Instant::now() + HANG_GUARD;
        while ring.snapshot_json().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ring.snapshot_json().is_some(), "at least one sample landed within the deadline");

        let t0 = Instant::now();
        stop.store(true, Ordering::SeqCst);
        handle.unwrap().join().expect("sampler thread joins cleanly");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "teardown must be prompt (bounded by STOP_POLL_INTERVAL), not a full interval wait"
        );
        });
    }

    // ─── #2413: spawn(), the singleton machine.telemetry emitter ───

    const HANG_GUARD: Duration = Duration::from_secs(60);

    /// Why: #3621.
    fn test_source() -> impl FnMut() -> HostSampleFull {
        HostSampleFull::default
    }

    /// Every test below mutates process-global env, hence `#[serial_test::serial]` on each.
    fn with_isolated_env(f: impl FnOnce(&std::path::Path)) {
        let home = TempDir::new().unwrap();
        let flows = TempDir::new().unwrap();
        let prev_home = std::env::var("DARKMUX_HOME").ok();
        let prev_flows = std::env::var("DARKMUX_FLOWS_DIR").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", home.path());
            std::env::set_var("DARKMUX_FLOWS_DIR", flows.path());
        }
        f(flows.path());
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
            match prev_flows {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    // ─── #2413: machine_telemetry_effective_interval_ms ───

    #[test]
    fn machine_telemetry_effective_interval_ms_first_emission_stamps_the_configured_cadence() {
        assert_eq!(machine_telemetry_effective_interval_ms(None, 12345, 5000, 1), 5000);
        assert_eq!(machine_telemetry_effective_interval_ms(None, 12345, 5000, 10), 50_000, "idle multiplier applies");
    }

    #[test]
    fn machine_telemetry_effective_interval_ms_later_emissions_stamp_the_measured_gap() {
        assert_eq!(machine_telemetry_effective_interval_ms(Some(1_000), 9_000, 500, 1), 8_000);
        assert_eq!(machine_telemetry_effective_interval_ms(Some(1_000), 9_000, 500, 10), 8_000, "knob ignored once a prior emission exists");
    }

    fn wait_for_machine_telemetry_record(flows_dir: &std::path::Path, deadline: Duration) -> serde_json::Value {
        let day_path = flows_dir.join(format!("{}.jsonl", darkmux_flow::day_utc_now()));
        let start = Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(&day_path) {
                for line in text.lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                        if v.get("action").and_then(|a| a.as_str()) == Some("machine.telemetry") {
                            return v;
                        }
                    }
                }
            }
            if start.elapsed() > deadline {
                panic!("no machine.telemetry record landed in {} within {deadline:?}", day_path.display());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Why: #2413.
    fn wait_for_n_machine_telemetry_records(
        flows_dir: &std::path::Path,
        n: usize,
        deadline: Duration,
    ) -> Vec<serde_json::Value> {
        let day_path = flows_dir.join(format!("{}.jsonl", darkmux_flow::day_utc_now()));
        let start = Instant::now();
        loop {
            let mut found = Vec::new();
            if let Ok(text) = std::fs::read_to_string(&day_path) {
                for line in text.lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                        if v.get("action").and_then(|a| a.as_str()) == Some("machine.telemetry") {
                            found.push(v);
                        }
                    }
                }
            }
            if found.len() >= n {
                return found;
            }
            if start.elapsed() > deadline {
                panic!(
                    "only {} of {n} machine.telemetry records landed in {} within {deadline:?}",
                    found.len(),
                    day_path.display()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[serial_test::serial]
    #[test]
    fn spawn_emits_a_machine_scoped_record_with_no_session_fields() {
        with_isolated_env(|flows_dir| {
            let ring = HostSamplerRing::new();
            let stop = Arc::new(AtomicBool::new(false));
            let handle = spawn(50, ring.clone(), Arc::clone(&stop), test_source).unwrap();

            let rec = wait_for_machine_telemetry_record(flows_dir, HANG_GUARD);

            stop.store(true, Ordering::SeqCst);
            handle.join().unwrap();

            assert_eq!(rec["source"], "host");
            let absent_or_null = |v: Option<&serde_json::Value>| v.is_none() || v.unwrap().is_null();
            assert!(absent_or_null(rec.get("session_id")), "no session_id: {rec}");
            assert!(absent_or_null(rec.get("model")), "no model: {rec}");
            assert!(absent_or_null(rec.get("mission_id")), "no mission_id: {rec}");
            assert!(absent_or_null(rec.get("phase_id")), "no phase_id: {rec}");
            let payload = &rec["payload"];
            assert!(payload["sampled_at_ms"].is_u64(), "carries sampled_at_ms: {payload}");
            assert!(payload["interval_ms"].is_u64(), "carries the effective interval_ms: {payload}");
            // Why: #2413.
            assert!(payload["liveness_probe_ms"].is_u64(), "carries liveness_probe_ms: {payload}");
        });
    }

    #[serial_test::serial]
    #[test]
    fn spawn_emits_at_10x_the_base_interval_while_idle() {
        with_isolated_env(|flows_dir| {
            // Why: #2413, #3621.
            let ring = HostSamplerRing::new();
            let stop = Arc::new(AtomicBool::new(false));
            let handle = spawn(50, ring.clone(), Arc::clone(&stop), test_source).unwrap();
            let recs = wait_for_n_machine_telemetry_records(flows_dir, 2, HANG_GUARD);
            stop.store(true, Ordering::SeqCst);
            handle.join().unwrap();
            assert_eq!(recs[0]["payload"]["interval_ms"], 500, "first emission stamps the configured 10x cadence");
            let (first, second) = (sampled_at(&recs[0]), sampled_at(&recs[1]));
            assert_eq!(
                recs[1]["payload"]["interval_ms"].as_u64(),
                Some(second - first),
                "second emission stamps the MEASURED gap since the first"
            );
            assert_eq!(ticks_between(&ring, first, second), IDLE_EMIT_MULTIPLIER as usize, "idle emits every 10th tick");
        });
    }

    #[serial_test::serial]
    #[test]
    fn spawn_emits_at_1x_the_base_interval_while_a_dispatch_is_live() {
        with_isolated_env(|flows_dir| {
            let day_path = flows_dir.join(format!("{}.jsonl", darkmux_flow::day_utc_now()));
            let live_start = darkmux_flow::ts_utc_now();
            std::fs::write(
                &day_path,
                format!(
                    "{}\n",
                    serde_json::json!({
                        "ts": live_start, "level": "info", "category": "work", "tier": "local",
                        "stage": "dispatch", "action": "dispatch.start", "handle": "h",
                        "session_id": "live-session-1",
                    })
                ),
            )
            .unwrap();

            let ring = HostSamplerRing::new();
            let stop = Arc::new(AtomicBool::new(false));
            let handle = spawn(50, ring.clone(), Arc::clone(&stop), test_source).unwrap();
            // Why: #2413, #3621.
            let recs = wait_for_n_machine_telemetry_records(flows_dir, 2, HANG_GUARD);
            stop.store(true, Ordering::SeqCst);
            handle.join().unwrap();
            assert_eq!(recs[0]["payload"]["interval_ms"], 50, "first emission stamps the configured 1x cadence");
            let (first, second) = (sampled_at(&recs[0]), sampled_at(&recs[1]));
            assert_eq!(
                recs[1]["payload"]["interval_ms"].as_u64(),
                Some(second - first),
                "second emission stamps the MEASURED gap since the first"
            );
            assert_eq!(ticks_between(&ring, first, second), 1, "a live dispatch emits every tick");
        });
    }

    // Why: #2413.
    #[serial_test::serial]
    #[test]
    fn spawn_catches_a_new_dispatch_live_within_a_couple_of_intervals_from_idle() {
        with_isolated_env(|flows_dir| {
            let ring = HostSamplerRing::new();
            let stop = Arc::new(AtomicBool::new(false));
            let interval_ms = 50u64;
            let handle = spawn(interval_ms, ring.clone(), Arc::clone(&stop), test_source).unwrap();

            // The deadline is only a hang guard.
            let _first = wait_for_n_machine_telemetry_records(flows_dir, 1, Duration::from_secs(60));

            let day_path = flows_dir.join(format!("{}.jsonl", darkmux_flow::day_utc_now()));
            let live_start = darkmux_flow::ts_utc_now();
            {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().append(true).create(true).open(&day_path).unwrap();
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "ts": live_start, "level": "info", "category": "work", "tier": "local",
                        "stage": "dispatch", "action": "dispatch.start", "handle": "h",
                        "session_id": "just-appeared",
                    })
                )
                .unwrap();
            }
            // Stamped once the line is written: a tick before this moment may not have seen the dispatch.
            let appeared_at_ms = darkmux_crew::host_probe::epoch_ms_now();

            // Counted in the sampler's own ticks, never wall clock, so a loaded host cannot fail it. Why: #2823.
            let hang_guard = Instant::now() + Duration::from_secs(60);
            let emitted_at_ms = loop {
                let after = emissions_sampled_after(&day_path, appeared_at_ms);
                if let Some(&at) = after.first() {
                    break at;
                }
                assert!(Instant::now() < hang_guard, "no emission landed after the dispatch appeared");
                std::thread::sleep(Duration::from_millis(5));
            };
            stop.store(true, Ordering::SeqCst);
            handle.join().unwrap();

            let ticks = ring.inner.lock().unwrap().iter().filter(|e| e.at_ms > appeared_at_ms && e.at_ms <= emitted_at_ms).count();
            assert!(
                ticks <= 2,
                "expected the next emission within a couple of ticks of the dispatch appearing \
                 (an idle-cadence wait takes up to {IDLE_EMIT_MULTIPLIER}), took {ticks}"
            );
        });
    }

    fn sampled_at(rec: &serde_json::Value) -> u64 {
        rec["payload"]["sampled_at_ms"].as_u64().expect("sampled_at_ms is a number")
    }

    fn ticks_between(ring: &HostSamplerRing, after_ms: u64, upto_ms: u64) -> usize {
        ring.inner.lock().unwrap().iter().filter(|e| e.at_ms > after_ms && e.at_ms <= upto_ms).count()
    }

    fn emissions_sampled_after(day_path: &std::path::Path, after_ms: u64) -> Vec<u64> {
        let text = std::fs::read_to_string(day_path).unwrap_or_default();
        text.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["action"] == "machine.telemetry")
            .filter_map(|v| v["payload"]["sampled_at_ms"].as_u64())
            .filter(|&at| at > after_ms)
            .collect()
    }

    #[serial_test::serial]
    #[test]
    fn spawn_stops_emitting_once_another_process_holds_the_lock() {
        with_isolated_env(|flows_dir| {
            // pid 1 is alive on any Unix; a 60s declared interval keeps the simulated lock fresh with no heartbeat.
            let other_pid = 1u32;
            // Held for the whole test body: `Drop` releases the lock.
            let _guard = darkmux_crew::host_sampler_lock::try_acquire_as_for_test(other_pid, "dispatch", 60_000)
                .expect("the lock is free at test start");

            let ring = HostSamplerRing::new();
            let stop = Arc::new(AtomicBool::new(false));
            let handle = spawn(50, ring.clone(), Arc::clone(&stop), test_source).unwrap();

            // Counted in ticks (#2786); freshness is structural and ownership is checked once, against the path
            // captured at acquire, which no sibling's env change can move. Why: #2475, #2762.
            let lock_path_at_acquire = darkmux_types::config_access::host_sampler_lock_path();
            let home_at_acquire = std::env::var("DARKMUX_HOME").ok();
            let ticks = || ring.inner.lock().unwrap().len();
            let hang_guard = Instant::now() + Duration::from_secs(60);
            while ticks() < IDLE_EMIT_MULTIPLIER as usize && Instant::now() < hang_guard {
                std::thread::sleep(Duration::from_millis(20));
            }

            stop.store(true, Ordering::SeqCst);
            handle.join().unwrap();

            // Why: #2762.
            let held: Option<darkmux_crew::host_sampler_lock::LockState> = std::fs::read_to_string(&lock_path_at_acquire)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok());
            assert_eq!(
                held.as_ref().map(|st| st.pid),
                Some(other_pid),
                "the simulated dispatch holder must still own the lock after the window, or the \
                 no-emission assertion below proves nothing.\n  \
                 lock path (captured at acquire): {lock_path_at_acquire:?}\n  \
                 DARKMUX_HOME at acquire: {home_at_acquire:?}\n  \
                 DARKMUX_HOME now:        {now_home:?}\n  \
                 lock file at that path now: {held:?}\n\
                 Read it this way: a present file with a DIFFERENT pid is a real takeover race \
                 (the thing this test guards); an ABSENT file means something deleted it. A \
                 changed DARKMUX_HOME can no longer cause either, since this reads the captured \
                 path — so if you are seeing this, it is NOT an env-isolation problem.",
                now_home = std::env::var("DARKMUX_HOME").ok(),
            );

            let day_path = flows_dir.join(format!("{}.jsonl", darkmux_flow::day_utc_now()));
            let text = std::fs::read_to_string(&day_path).unwrap_or_default();
            let emitted_machine_telemetry = text.lines().any(|l| {
                serde_json::from_str::<serde_json::Value>(l)
                    .ok()
                    .and_then(|v| v.get("action").and_then(|a| a.as_str().map(str::to_string)))
                    .as_deref()
                    == Some("machine.telemetry")
            });
            // A mid-window `DARKMUX_HOME` change moves the lock's address, and the daemon then takes over.
            // Why: #2762.
            assert!(
                !emitted_machine_telemetry,
                "the daemon sampler must not emit while another process holds a fresh lock.\n  \
                 lock path (captured at acquire): {lock_path_at_acquire:?}\n  \
                 lock path now:                   {now_path:?}  (same: {same_path})\n  \
                 DARKMUX_HOME at acquire: {home_at_acquire:?}\n  \
                 DARKMUX_HOME now:        {now_home:?}\n\
                 Read it this way: if the two paths DIFFER, a sibling test mutated process-global \
                 env mid-window and the daemon correctly took over a lock that had moved — \
                 serialize that sibling, this is not a sampler defect. If they are the SAME, the \
                 sampler emitted while a fresh lock it could see was held, which is the real \
                 defect this test exists to catch.",
                now_path = darkmux_types::config_access::host_sampler_lock_path(),
                same_path = darkmux_types::config_access::host_sampler_lock_path() == lock_path_at_acquire,
                now_home = std::env::var("DARKMUX_HOME").ok(),
            );
            assert!(
                ticks() >= IDLE_EMIT_MULTIPLIER as usize,
                "the ring keeps sampling regardless of who holds the lock: {} ticks in 60 s",
                ticks()
            );
        });
    }

    // ─── (#2111) thermal_edge — pure edge detection ─────────────────────

    fn thermal_sample(state: &str) -> HostSampleFull {
        HostSampleFull {
            thermal: Some(ThermalSample { state: state.to_string(), cpu_speed_limit_pct: 100 }),
            ..Default::default()
        }
    }

    #[test]
    fn thermal_edge_emits_only_on_real_transitions_with_correct_levels() {
        let sequence = ["nominal", "nominal", "fair", "serious", "nominal"];
        let mut prev: Option<String> = None;
        let mut records = Vec::new();
        for (i, state) in sequence.iter().enumerate() {
            let sample = thermal_sample(state);
            let (next, rec) = thermal_edge(prev.as_deref(), &sample, i as u64 * 1000);
            prev = next;
            if let Some(r) = rec {
                records.push(r);
            }
        }
        assert_eq!(records.len(), 3, "expected exactly 3 transitions, got {records:?}");

        let p0 = records[0].payload_json();
        assert_eq!(p0["from"], "nominal");
        assert_eq!(p0["to"], "fair");
        assert!(matches!(records[0].level, darkmux_flow::Level::Info), "rising to fair is Info");

        let p1 = records[1].payload_json();
        assert_eq!(p1["from"], "fair");
        assert_eq!(p1["to"], "serious");
        assert!(matches!(records[1].level, darkmux_flow::Level::Warn), "rising INTO serious is Warn");

        let p2 = records[2].payload_json();
        assert_eq!(p2["from"], "serious");
        assert_eq!(p2["to"], "nominal");
        assert!(matches!(records[2].level, darkmux_flow::Level::Info), "falling back to nominal is Info");

        for r in &records {
            assert!(matches!(r.category, darkmux_flow::Category::Machinery));
            assert!(matches!(r.tier, darkmux_flow::Tier::Darkmux));
            assert_eq!(r.action, darkmux_flow::FlowAction::MachineThermal);
            assert!(r.mission_id.is_none(), "no mission context — the daemon runs independently of any dispatch");
            assert!(r.session_id.is_none());
        }
    }

    #[test]
    fn thermal_edge_first_reading_seeds_baseline_silently() {
        let (next, rec) = thermal_edge(None, &thermal_sample("critical"), 0);
        assert!(rec.is_none(), "the very first reading is never a transition");
        assert_eq!(next.as_deref(), Some("critical"));
    }

    #[test]
    fn thermal_edge_same_state_across_a_large_gap_emits_nothing() {
        let (prev, seed_rec) = thermal_edge(None, &thermal_sample("nominal"), 0);
        assert!(seed_rec.is_none());
        // The ring's gap-capping is a separate, retrospective concern, not this per-tick detector.
        let (_next, rec) = thermal_edge(prev.as_deref(), &thermal_sample("nominal"), 3_600_000);
        assert!(rec.is_none(), "same state across any gap must not emit a transition");
    }

    #[test]
    fn thermal_edge_missing_reading_does_not_reset_baseline_or_emit() {
        let (prev, _) = thermal_edge(None, &thermal_sample("fair"), 0);
        assert_eq!(prev.as_deref(), Some("fair"));
        let missing = HostSampleFull::default(); // thermal: None — probe read failure
        let (prev2, rec) = thermal_edge(prev.as_deref(), &missing, 1000);
        assert!(rec.is_none(), "an absent reading is not evidence of a transition");
        assert_eq!(
            prev2.as_deref(),
            Some("fair"),
            "known state stays unchanged when the probe couldn't read thermal this tick"
        );
    }

    #[test]
    fn thermal_edge_payload_carries_speed_limit_power_and_sampled_at() {
        let (prev, _) = thermal_edge(None, &thermal_sample("nominal"), 0);
        let sample = HostSampleFull {
            thermal: Some(ThermalSample { state: "serious".into(), cpu_speed_limit_pct: 62 }),
            power: Some(PowerSample::rails(1000.0, 200.0, 30.0)),
            ..Default::default()
        };
        let (_next, rec) = thermal_edge(prev.as_deref(), &sample, 5000);
        let rec = rec.expect("nominal -> serious is a real transition");
        let payload = rec.payload_json();
        assert_eq!(payload["cpu_speed_limit_pct"], 62);
        assert_eq!(payload["power_mw_total"], 1230);
        assert_eq!(payload["sampled_at_ms"], 5000);
        // Why: #2779.
        assert!(
            payload.get("simulated_host_source").is_none(),
            "real readings must be stamped with nothing, not with a null: {payload}"
        );
    }

    // ── #2779: a scripted escalation is not allowed to look real ──────────

    /// Why: #2779.
    #[test]
    fn a_scripted_thermal_transition_names_the_scenario_that_produced_it() {
        let sample = HostSampleFull {
            thermal: Some(ThermalSample { state: "critical".into(), cpu_speed_limit_pct: 30 }),
            ..Default::default()
        };
        let scripted = darkmux_crew::host_source::Provenance::Scripted {
            path: "/tmp/critical-breaker.jsonl".to_string(),
            frames: 4,
            span_ms: 90_000,
        };
        let rec = build_thermal_transition_record_with("nominal", "critical", &sample, 5000, &scripted);
        assert!(
            matches!(rec.level, darkmux_flow::Level::Warn),
            "a rise into critical is still an operator-actionable Warn — the stamp answers \
             WHOSE machine it happened on, it does not downgrade the event"
        );
        let payload = rec.payload_json();
        assert_eq!(payload["to"], "critical");
        assert_eq!(
            payload["simulated_host_source"], "/tmp/critical-breaker.jsonl",
            "a scripted heat alarm must name the scenario file behind it: {payload}"
        );

        // A named scenario that failed to load reads real hardware, so it is not marked.
        let unavailable = build_thermal_transition_record_with(
            "nominal",
            "critical",
            &sample,
            5000,
            &darkmux_crew::host_source::Provenance::ScriptedUnavailable {
                path: "/nope.jsonl".to_string(),
                error: "No such file".to_string(),
            },
        );
        assert!(
            unavailable.payload_json().get("simulated_host_source").is_none(),
            "nothing is simulated when the scenario failed to load, so nothing may be stamped"
        );
    }

    /// Why: #2779.
    #[test]
    fn a_scripted_battery_crossing_names_the_scenario_that_produced_it() {
        let above = battery_at(60, false);
        let below = battery_at(5, false);

        let (_, real) = battery_edge(Some(&above), &sample_with_battery(Some(below)), 50, 1_000);
        let real = real.expect("60% -> 5% crosses a 50% floor").payload_json();
        assert_eq!(real["transitions"], serde_json::json!(["below-floor"]));
        assert!(
            real.get("simulated_host_source").is_none(),
            "real readings must be stamped with nothing, not with a null: {real}"
        );

        let scripted = darkmux_crew::host_source::Provenance::Scripted {
            path: "/tmp/battery-floor.jsonl".to_string(),
            frames: 2,
            span_ms: 4_000,
        };
        let rec = build_battery_transition_record_with(&[BatteryTransition::BelowFloor], &above, &below, 50, 1_000, &scripted);
        assert!(
            matches!(rec.level, darkmux_flow::Level::Warn),
            "a floor crossing stays operator-actionable — the stamp answers WHOSE reading it was, \
             it does not downgrade the event"
        );
        let payload = rec.payload_json();
        assert_eq!(
            payload["simulated_host_source"], "/tmp/battery-floor.jsonl",
            "a scripted pause trigger must name the scenario file behind it: {payload}"
        );

        let unavailable = build_battery_transition_record_with(
            &[BatteryTransition::BelowFloor],
            &above,
            &below,
            50,
            1_000,
            &darkmux_crew::host_source::Provenance::ScriptedUnavailable {
                path: "/nope.jsonl".to_string(),
                error: "No such file".to_string(),
            },
        );
        assert!(
            unavailable.payload_json().get("simulated_host_source").is_none(),
            "nothing is simulated when the scenario failed to load, so nothing may be stamped"
        );
    }

    /// Why: #2705.
    #[test]
    fn battery_health_is_never_stamped_because_the_facade_cannot_reach_it() {
        let payload =
            build_battery_health_record(&health_with(120), 3_600_000, 1_000).payload_json();
        assert!(
            payload.get("simulated_host_source").is_none(),
            "health is a real IOKit read on every source, so it carries no simulation marker: {payload}"
        );
        assert!(
            darkmux_crew::host_source::HOST_READING_ACTIONS.iter().any(|(action, duty)| *action
                == darkmux_flow::FlowAction::MachineBatteryHealth
                && matches!(duty, darkmux_crew::host_source::StampDuty::Exempt(_))),
            "and the registry must say so, with the reason, so the next sweep reads the call \
             instead of re-deriving it"
        );
    }
    /// Why: #2705.
    #[test]
    fn a_zero_period_never_comes_due() {
        assert!(!interval_due(0, 0));
        assert!(!interval_due(60_000, 0));
        assert!(!interval_due(u64::MAX, 0), "an unbounded wait on a 0 period is still off");
        assert!(!interval_due(59_999, 60_000));
        assert!(interval_due(60_000, 60_000));
    }

    /// Why: #2775.
    #[test]
    fn the_window_thermal_block_counts_arrivals_not_samples() {
        let ring = HostSamplerRing::new();
        ring.set_configured_interval_for_test(5_000);
        for (i, state) in ["nominal", "fair", "fair", "nominal"].iter().enumerate() {
            ring.push(RingEntry {
                at_ms: i as u64 * 5_000,
                sample: HostSampleFull {
                    thermal: Some(ThermalSample {
                        state: (*state).into(),
                        cpu_speed_limit_pct: 100,
                    }),
                    ..Default::default()
                },
            });
        }
        let load = ring.snapshot().expect("samples");
        let from_lens = serde_json::to_value(&load).unwrap()["window"]["thermal"].clone();
        assert_eq!(from_lens["level_entries"]["fair"], 1, "one arrival, not two samples");
        assert_eq!(from_lens["level_ms"]["fair"], 10_000);
    }
}
