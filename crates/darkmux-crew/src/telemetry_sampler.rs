//! (#557, #1064) Always-on lms and host-load telemetry: pure helpers, [`sample_host`] and the window reduction.
//! `mem_percent_from_vm_stat` is the reference definition of darkmux's memory-pressure number (#2108).

use darkmux_flow::payload::{LmsEvent, LmsRole, TelemetryLmsPayload};
use darkmux_types::LoadedModel;

/// Keyed on the bare `LoadedModel::model`; `gb` is 0 when the size does not parse, and an unload carries none.
pub fn lms_diff(prev: &[LoadedModel], cur: &[LoadedModel]) -> Vec<TelemetryLmsPayload> {
    let mut out = Vec::new();

    for m in cur {
        if !prev.iter().any(|p| p.model == m.model) {
            out.push(TelemetryLmsPayload {
                event: LmsEvent::Load,
                model: m.model.clone(),
                gb: Some(gb_from_size_string(&m.size)),
                role: None,
                baseline: None,
                step_id: None,
                context: None,
            });
        }
    }
    for p in prev {
        if !cur.iter().any(|m| m.model == p.model) {
            out.push(TelemetryLmsPayload {
                event: LmsEvent::Unload,
                model: p.model.clone(),
                gb: None,
                role: None,
                baseline: None,
                step_id: None,
                context: None,
            });
        }
    }

    out
}

/// (#1934) Both sides are `bare_model_key`-normalized, and a seat is never inferred from model size or name
/// shape. An `identifier` opt-out alias cannot be identified and reads as `resident`.
pub fn role_for_load(model_id: &str, primary: &str, utility: Option<&str>) -> LmsRole {
    let bare = darkmux_gestalt::bare_model_key;
    let key = bare(model_id);
    if key == bare(primary) {
        LmsRole::Primary
    } else if utility.is_some_and(|u| bare(u) == key) {
        LmsRole::Utility
    } else {
        LmsRole::Resident
    }
}

/// Unparseable yields `0`, which the viewer renders as unknown.
fn gb_from_size_string(size: &str) -> u64 {
    size.split_whitespace()
        .next()
        .and_then(|tok| tok.parse::<f64>().ok())
        .map(|gb| gb.round() as u64)
        .unwrap_or(0)
}

/// Counts inactive and speculative pages as available: they are reclaimable on macOS, so this is the
/// pressure number, not an inflated used figure (#1064).
pub fn mem_percent_from_vm_stat(vm_stat: &str, total_bytes: u64) -> Option<u64> {
    if total_bytes == 0 {
        return None;
    }
    let page = vm_stat
        .lines()
        .next()
        .and_then(|l| l.split("page size of").nth(1))
        .and_then(|s| s.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(16384);
    let field = |name: &str| -> Option<u64> {
        vm_stat
            .lines()
            .find(|l| l.trim_start().starts_with(name))
            .and_then(|l| l.rsplit(':').next())
            .and_then(|v| v.trim().trim_end_matches('.').parse::<u64>().ok())
    };
    let avail = field("Pages free")?
        .saturating_add(field("Pages inactive")?)
        .saturating_add(field("Pages speculative").unwrap_or(0))
        .saturating_mul(page);
    let used = total_bytes.saturating_sub(avail);
    Some(((used as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0).round() as u64)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostSample {
    pub cpu: Option<u64>,
    pub mem: Option<u64>,
    pub gpu: Option<u64>,
}

/// (#2108) `cpu` is `None` on the process's first call (a tick delta needs two reads), and the probe is
/// process-wide, so `cpu` is the mean since whoever called last.
pub fn sample_host() -> HostSample {
    static PROBE: std::sync::OnceLock<std::sync::Mutex<crate::host_probe::HostProbe>> =
        std::sync::OnceLock::new();
    let mut guard = match PROBE
        .get_or_init(|| std::sync::Mutex::new(crate::host_probe::HostProbe::new()))
        .lock()
    {
        Ok(g) => g,
        // A poisoned lock costs at most one stale delta: the probe state is only counter snapshots.
        Err(poisoned) => poisoned.into_inner(),
    };
    let s = guard.sample();
    HostSample {
        cpu: s.cpu_pct,
        mem: s.mem_pct,
        gpu: s.gpu_pct,
    }
}

/// The caller's clock may be dispatch-relative or epoch ms: [`reduce_metric`]'s duty measure needs only
/// the gap between consecutive `at_ms` (#2107).
#[derive(Debug, Clone, Copy)]
pub struct HostSampleAt {
    pub at_ms: u64,
    pub cpu: Option<u64>,
    pub mem: Option<u64>,
    pub gpu: Option<u64>,
}

/// (#2107) One metric's reduction: `mean_pct` to one decimal, `p95_pct` nearest-rank, and `above_80_ms` a
/// duty measure from each sample's own measured gap.
#[derive(Default, Debug, Clone, Copy, serde::Serialize, schemars::JsonSchema)]
pub struct MetricStats {
    pub peak_pct: Option<u64>,
    pub mean_pct: Option<f64>,
    pub p95_pct: Option<u64>,
    pub above_80_ms: u64,
}

/// (#1955, #2107) Shared by the dispatch envelope and `/machine/resources`, so the two never disagree; a pure
/// reduction that adds no probe to the measured system.
#[derive(Default, Debug, Clone, Copy)]
pub struct HostStats {
    pub cpu: MetricStats,
    pub mem: MetricStats,
    pub gpu: MetricStats,
    pub samples: u32,
    pub sample_interval_ms: Option<u64>,
}

/// `pairs` must be in chronological order; empty input yields the same "not measured" default as [`HostStats`].
pub fn reduce_metric(pairs: &[(u64, u64)]) -> MetricStats {
    if pairs.is_empty() {
        return MetricStats::default();
    }
    let peak_pct = pairs.iter().map(|(_, v)| *v).max();
    let sum: u64 = pairs.iter().map(|(_, v)| *v).sum();
    let mean_pct = Some((sum as f64 / pairs.len() as f64 * 10.0).round() / 10.0);
    let p95_pct = {
        let mut sorted: Vec<u64> = pairs.iter().map(|(_, v)| *v).collect();
        sorted.sort_unstable();
        // Nearest-rank, clamped so a single-sample list resolves to that sample.
        let rank = ((sorted.len() as f64) * 0.95).ceil() as usize;
        let idx = rank.saturating_sub(1).min(sorted.len() - 1);
        Some(sorted[idx])
    };
    // Left-Riemann: each sample holds until the next. A trailing sample with no successor contributes nothing,
    // undercounting a cut-off spike rather than overcounting.
    let above_80_ms = pairs
        .windows(2)
        .filter(|w| w[0].1 > 80)
        .map(|w| w[1].0.saturating_sub(w[0].0))
        .sum();
    MetricStats { peak_pct, mean_pct, p95_pct, above_80_ms }
}

pub fn reduce_host_stats(raw: &[HostSampleAt]) -> HostStats {
    let samples = raw.len() as u32;
    let sample_interval_ms = if raw.len() >= 2 {
        let span = raw.last().unwrap().at_ms.saturating_sub(raw.first().unwrap().at_ms);
        Some(span / (raw.len() as u64 - 1))
    } else {
        None
    };
    let pairs_of = |get: fn(&HostSampleAt) -> Option<u64>| -> Vec<(u64, u64)> {
        raw.iter().filter_map(|s| get(s).map(|v| (s.at_ms, v))).collect()
    };
    HostStats {
        cpu: reduce_metric(&pairs_of(|s| s.cpu)),
        mem: reduce_metric(&pairs_of(|s| s.mem)),
        gpu: reduce_metric(&pairs_of(|s| s.gpu)),
        samples,
        sample_interval_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two calls: `cpu` is a tick-counter delta (#2108), so only the second proves the delta path.
    #[test]
    #[cfg(target_os = "macos")]
    #[serial_test::serial]
    fn sample_host_reads_at_least_one_field_on_macos() {
        let first = sample_host();
        assert!(
            first.mem.is_some() || first.gpu.is_some(),
            "the seeding call still reports the non-delta fields; got {first:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
        let s = sample_host();
        assert!(
            s.cpu.is_some() || s.mem.is_some() || s.gpu.is_some(),
            "on macOS at least one of cpu/mem/gpu must read successfully; got {s:?}"
        );
        // The readers clamp, so an out-of-range value means a clamp was lost.
        for v in [s.cpu, s.mem, s.gpu].into_iter().flatten() {
            assert!(v <= 100, "percent field out of range: {v}");
        }
    }

    fn loaded(model: &str, size: &str) -> LoadedModel {
        LoadedModel {
            identifier: format!("darkmux:{model}"),
            model: model.to_string(),
            status: "loaded".to_string(),
            size: size.to_string(),
            context: 32_768,
            queued: None,
        }
    }

    #[test]
    fn lms_diff_emits_load_and_unload_on_change() {
        let prev = vec![loaded("A", "10.00 GB"), loaded("B", "20.00 GB")];
        let cur = vec![loaded("B", "20.00 GB"), loaded("C", "19.40 GB")];
        let diff = lms_diff(&prev, &cur);
        assert_eq!(diff.len(), 2, "exactly one load + one unload; got {diff:?}");

        let load = diff.iter().find(|p| p.event == LmsEvent::Load).expect("a load event");
        assert_eq!(load.model, "C");
        assert_eq!(load.gb, Some(19), "19.40 rounds down to 19");

        let unload = diff.iter().find(|p| p.event == LmsEvent::Unload).expect("an unload event");
        assert_eq!(unload.model, "A");
        assert!(unload.gb.is_none(), "unload carries no gb field");
    }

    #[test]
    fn lms_diff_empty_when_unchanged() {
        // Keyed on the model id, not the size.
        let prev = vec![loaded("A", "10.00 GB"), loaded("B", "20.00 GB")];
        let cur = vec![loaded("A", "10.00 GB"), loaded("B", "20.00 GB")];
        assert!(lms_diff(&prev, &cur).is_empty(), "no change ⇒ no events");
    }

    #[test]
    fn lms_diff_first_load_from_empty() {
        let prev: Vec<LoadedModel> = vec![];
        let cur = vec![loaded("A", "21.00 GB")];
        let diff = lms_diff(&prev, &cur);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].event, LmsEvent::Load);
        assert_eq!(diff[0].model, "A");
        assert_eq!(diff[0].gb, Some(21));
    }

    #[test]
    fn lms_diff_from_empty_emits_every_resident_model_as_a_baseline_load() {
        let cur = vec![loaded("primary", "18.00 GB"), loaded("compactor", "2.00 GB")];
        let diff = lms_diff(&[], &cur);
        assert_eq!(diff.len(), 2, "both resident models emit as loads; got {diff:?}");
        assert!(diff.iter().all(|p| p.event == LmsEvent::Load));
        let models: std::collections::HashSet<&str> =
            diff.iter().map(|p| p.model.as_str()).collect();
        assert!(models.contains("primary") && models.contains("compactor"));
    }


    #[test]
    fn role_for_load_tags_the_primary() {
        assert_eq!(
            role_for_load("qwen3.6-35b-a3b", "qwen3.6-35b-a3b", Some("qwen3-4b")),
            LmsRole::Primary
        );
    }

    #[test]
    fn role_for_load_tags_the_compactor_as_the_utility_seat_not_a_swap() {
        assert_eq!(
            role_for_load("qwen3-4b-instruct-2507", "qwen3.6-35b-a3b-turboquant-mlx", Some("qwen3-4b-instruct-2507")),
            LmsRole::Utility
        );
    }

    #[test]
    fn role_for_load_tags_the_utility_model() {
        assert_eq!(role_for_load("util-4b", "primary-35b", Some("util-4b")), LmsRole::Utility);
    }

    #[test]
    fn role_for_load_tags_an_unstaffed_resident() {
        assert_eq!(role_for_load("leftover-from-earlier-session", "primary-35b", Some("util-4b")), LmsRole::Resident);
    }

    #[test]
    fn role_for_load_resolves_a_shared_id_to_primary_first() {
        assert_eq!(role_for_load("shared", "shared", Some("shared")), LmsRole::Primary);
    }

    #[test]
    fn role_for_load_never_infers_from_size_or_name_shape() {
        assert_eq!(role_for_load("qwen3-4b-lookalike", "primary-35b", None), LmsRole::Resident);
    }


    #[test]
    fn role_for_load_matches_a_namespaced_primary_against_a_bare_lms_key() {
        assert_eq!(
            role_for_load("qwen3.6-35b-a3b", "darkmux:qwen3.6-35b-a3b", Some("qwen3-4b")),
            LmsRole::Primary
        );
    }

    #[test]
    fn role_for_load_matches_a_namespaced_compactor_against_a_bare_lms_key() {
        assert_eq!(
            role_for_load("qwen3-4b-instruct-2507", "primary-35b", Some("darkmux:qwen3-4b-instruct-2507")),
            LmsRole::Utility
        );
    }

    #[test]
    fn role_for_load_matches_a_namespaced_utility_against_a_bare_lms_key() {
        assert_eq!(
            role_for_load("qwen3-4b-instruct-2507", "primary-35b", Some("darkmux:qwen3-4b-instruct-2507")),
            LmsRole::Utility
        );
    }

    #[test]
    fn role_for_load_matches_a_namespaced_load_against_bare_declarations() {
        // Normalizing only one side would leave this mirror direction broken.
        assert_eq!(
            role_for_load("darkmux:util-4b", "primary-35b", Some("util-4b")),
            LmsRole::Utility
        );
    }

    #[test]
    fn mem_percent_from_vm_stat_computes_pressure() {
        // 128 GiB total, 4.5M available pages of 16384 bytes: used 46.35% -> 46.
        let vm = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                  Pages free:                             2000000.\n\
                  Pages active:                           3000000.\n\
                  Pages inactive:                         2500000.\n\
                  Pages wired down:                        500000.\n";
        assert_eq!(mem_percent_from_vm_stat(vm, 137_438_953_472), Some(46));
    }

    #[test]
    fn mem_percent_from_vm_stat_counts_speculative_as_available() {
        // Plus 1M reclaimable speculative pages: used 34.4% -> 34.
        let vm = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                  Pages free:                             2000000.\n\
                  Pages active:                           3000000.\n\
                  Pages speculative:                      1000000.\n\
                  Pages inactive:                         2500000.\n\
                  Pages wired down:                        500000.\n";
        assert_eq!(
            mem_percent_from_vm_stat(vm, 137_438_953_472),
            Some(34),
            "speculative counts as available → lower used% than free+inactive alone"
        );
    }

    #[test]
    fn mem_percent_from_vm_stat_handles_zero_total_and_missing_fields() {
        let vm = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                  Pages free:                             2000000.\n\
                  Pages inactive:                         2500000.\n";
        assert_eq!(mem_percent_from_vm_stat(vm, 0), None, "zero total → None");
        assert_eq!(
            mem_percent_from_vm_stat("Pages free: 100.\n", 1_000_000),
            None,
            "no inactive line → None"
        );
    }


}
