//! (#2855) A set of runs, summarized for comparison: ranges, not means, and no total with a hole in it. A run that
//! fails a check stays in the set, flagged. Why: #2859.

use crate::lab::stats::RunStats;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, schemars::JsonSchema)]
pub struct Range {
    pub n: usize,
    pub median: f64,
    pub min: f64,
    pub max: f64,
}

impl Range {
    pub fn of(values: impl IntoIterator<Item = f64>) -> Option<Range> {
        let mut v: Vec<f64> = values.into_iter().filter(|x| x.is_finite()).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
        let n = v.len();
        let median = if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 };
        Some(Range { n, median, min: v[0], max: v[n - 1] })
    }
}

/// Every run's cost over only the runs that passed: a failed run consumes the GPU too. Why: #2855.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct CostPerSuccess {
    pub active_ms: Option<f64>,
    pub gpu_busy_ms: Option<f64>,
    pub pkg_joules: Option<f64>,
    pub withheld: Vec<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct SetSummary {
    pub n: usize,
    pub passed: usize,
    pub failed: usize,
    /// Counted as neither a pass nor a failure.
    pub unverified: usize,
    /// Verify can be green on an untouched tree. Counted in `passed`, and named so the reader decides. Why: #2859.
    pub passed_with_runtime_error: usize,
    /// More than one means the set mixes arms.
    pub models: Vec<String>,

    pub active_ms: Option<Range>,
    pub wall_ms: Option<Range>,
    pub rest_ms: Option<Range>,
    pub turns: Option<Range>,
    pub completion_tokens: Option<Range>,
    pub tok_per_s: Option<Range>,
    pub billed_gen_fraction: Option<Range>,
    pub gpu_w_busy: Option<Range>,
    pub pkg_w_busy: Option<Range>,
    pub pkg_j_per_1k_tokens: Option<Range>,

    pub runs_with_degeneracy: usize,
    /// Stream aborts plus checkpoint conclusions.
    pub turns_cut: usize,

    pub cost_per_success: CostPerSuccess,

    pub flagged: Vec<(String, Vec<&'static str>)>,
}

fn result_flag(result: Option<&str>) -> Option<&'static str> {
    use darkmux_trajectory::TerminalResult;
    match TerminalResult::parse(result?) {
        TerminalResult::Error => Some("RUNTIME-ERROR"),
        TerminalResult::Interrupted => Some("INTERRUPTED"),
        TerminalResult::Escalated => Some("ESCALATED"),
        TerminalResult::Stop | TerminalResult::MaxTurns | TerminalResult::Other => None,
    }
}

/// Codes for a table column; `RunStats::unreconciled` holds the long form.
pub fn flags(s: &RunStats) -> Vec<&'static str> {
    let c = &s.checks;
    let mut f = Vec::new();
    // Flagged, never reclassified: a run that errored can still pass verify on an untouched tree. Why: #2859.
    f.extend(result_flag(s.result.as_deref()));
    if !c.verdict_matches_ratio {
        f.push("VERDICT");
    }
    if !c.all_streams_billed {
        f.push("UNBILLED");
    }
    if !c.frames_match_streams || !c.streams_terminated {
        f.push("STREAMS");
    }
    if !c.rest_within_wall {
        f.push("REST");
    }
    telemetry_flags(s, &mut f);
    if !c.have_flow_records {
        f.push("NO-FLOW");
    }
    if c.policy_consistent == Some(false) {
        f.push("POLICY");
    }
    if !s.suspect_turns.is_empty() {
        f.push("CHARS");
    }
    if s.thermal_ratchet_fired {
        f.push("RATCHET");
    }
    if s.throttled_samples > 0 {
        f.push("THROTTLE");
    }
    // (#2833) `verify` here is the ungated "exited 0" signal, a different definition of success.
    if s.verify_ungated {
        f.push("UNGATED");
    }
    f.extend(hardware_flag(s));
    f
}

/// (#3644) The host columns are empty because the readings are not the run's, not because none were read.
fn hardware_flag(s: &RunStats) -> Option<&'static str> {
    match s.hardware {
        Some(darkmux_types::Hardware::Unknown) => Some("ELSEWHERE"),
        None => Some("NO-HW"),
        Some(darkmux_types::Hardware::SubmittingMachine) => None,
    }
}

fn served_elsewhere(s: &RunStats) -> bool {
    s.hardware == Some(darkmux_types::Hardware::Unknown)
}

fn not_attributed(s: &RunStats) -> bool {
    s.hardware != Some(darkmux_types::Hardware::SubmittingMachine)
}

fn energy_withheld_reason(overlapping: usize, elsewhere: usize, unrecorded: usize) -> Option<String> {
    let reasons: Vec<String> = [
        (overlapping > 0).then(|| {
            format!("{overlapping} run(s) have overlapping host-telemetry windows (OVERLAP) and cannot be apportioned")
        }),
        (elsewhere > 0).then(|| {
            format!("{elsewhere} run(s) were served by another machine (ELSEWHERE), so this machine's meter does not hold their energy")
        }),
        (unrecorded > 0).then(|| {
            format!("{unrecorded} run(s) recorded no hardware (NO-HW), so this machine's readings can't be attributed to them")
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

fn telemetry_flags(s: &RunStats, f: &mut Vec<&'static str>) {
    if !s.checks.have_telemetry_samples {
        f.push("NO-TELEM");
    } else if !s.checks.telemetry_covers_run {
        f.push("TELEM-GAP");
    }
}

/// Overlapping runs each claim the whole host's power, which cannot be apportioned (#2870). A run served elsewhere
/// with no compaction here is no consumer; an unrecorded run that was in fact local is missed (#3644).
pub fn overlapping(runs: &[RunStats]) -> std::collections::BTreeSet<String> {
    let mut windows: Vec<(&str, u64, u64)> = runs
        .iter()
        .filter(|s| !(not_attributed(s) && s.compactor_calls_here == Some(0)))
        .filter_map(|s| s.started_at_unix_ms.map(|from| (s.run.as_str(), from, from.saturating_add(s.wall_ms))))
        .collect();
    windows.sort_by_key(|(_, from, _)| *from);
    let mut out = std::collections::BTreeSet::new();
    for i in 0..windows.len() {
        for j in (i + 1)..windows.len() {
            let (a_run, _, a_to) = windows[i];
            let (b_run, b_from, _) = windows[j];
            // Sorted by start, so nothing later can overlap `a` either.
            if b_from >= a_to {
                break;
            }
            out.insert(a_run.to_string());
            out.insert(b_run.to_string());
        }
    }
    out
}

fn verified(s: &RunStats) -> Option<bool> {
    match s.verify.as_deref() {
        Some("pass") => Some(true),
        Some("fail") => Some(false),
        _ => None,
    }
}

pub fn summarize(runs: &[RunStats]) -> SetSummary {
    let n = runs.len();
    let passed = runs.iter().filter(|s| verified(s) == Some(true)).count();
    let failed = runs.iter().filter(|s| verified(s) == Some(false)).count();
    let overlap = overlapping(runs);
    let energy_excl: std::collections::BTreeSet<&str> = overlap.iter().map(String::as_str).collect();

    let mut models: Vec<String> = runs.iter().filter_map(|s| s.model.clone()).collect();
    models.sort();
    models.dedup();

    let r = |f: fn(&RunStats) -> Option<f64>| Range::of(runs.iter().filter_map(f));
    // Excluded, not averaged in: an overlapping run's host figure is wrong, not merely uncertain. Its own row still
    // prints it, flagged. Why: #2870.
    let r_excl = |excl: &std::collections::BTreeSet<&str>, f: fn(&RunStats) -> Option<f64>| {
        Range::of(runs.iter().filter(|s| !excl.contains(s.run.as_str())).filter_map(f))
    };

    // All or nothing: a sum short by one run reads as cheaper. Why: #2859.
    let mut withheld = Vec::new();
    // A given `reason` replaces the generic one, so the two never contradict (#2870).
    let per_success = |total: Option<f64>, what: &str, reason: Option<&str>, withheld: &mut Vec<String>| -> Option<f64> {
        if passed == 0 {
            return None;
        }
        match total {
            Some(t) => Some(t / passed as f64),
            None => {
                withheld.push(format!("{what}: {}", reason.unwrap_or("not every run in the set recorded it")));
                None
            }
        }
    };
    // Excluding a run withholds the whole total rather than reading low (#2870).
    let sum_all_excluding = |excl: &std::collections::BTreeSet<&str>, f: fn(&RunStats) -> Option<f64>| -> Option<f64> {
        runs.iter()
            .map(|s| if excl.contains(s.run.as_str()) { None } else { f(s) })
            .try_fold(0.0, |acc, v| v.map(|v| acc + v))
    };
    if passed == 0 && n > 0 {
        withheld.push("no run in the set passed verify, so there is no success to cost".into());
    }
    let count = |f: fn(&RunStats) -> bool| runs.iter().filter(|s| f(s)).count();
    let energy_reason = energy_withheld_reason(overlap.len(), count(served_elsewhere), count(|s| s.hardware.is_none()));
    let cost_per_success = CostPerSuccess {
        active_ms: per_success(
            sum_all_excluding(&std::collections::BTreeSet::new(), |s| Some(s.active_ms as f64)),
            "active time",
            None,
            &mut withheld,
        ),
        gpu_busy_ms: per_success(
            sum_all_excluding(&energy_excl, |s| s.busy_ms.map(|v| v as f64)),
            "GPU busy time",
            energy_reason.as_deref(),
            &mut withheld,
        ),
        pkg_joules: per_success(
            sum_all_excluding(&energy_excl, |s| s.pkg_j_busy),
            "package energy",
            energy_reason.as_deref(),
            &mut withheld,
        ),
        withheld,
    };

    SetSummary {
        n,
        passed,
        failed,
        unverified: n - passed - failed,
        passed_with_runtime_error: runs
            .iter()
            .filter(|s| verified(s) == Some(true) && s.result.as_deref() == Some("error"))
            .count(),
        models,
        active_ms: r(|s| Some(s.active_ms as f64)),
        wall_ms: r(|s| Some(s.wall_ms as f64)),
        rest_ms: r(|s| Some(s.rest_ms as f64)),
        turns: r(|s| Some(s.turns as f64)),
        completion_tokens: r(|s| Some(s.completion_tokens as f64)),
        tok_per_s: r(|s| s.tok_per_s),
        billed_gen_fraction: r(|s| s.billed_gen_fraction),
        gpu_w_busy: r_excl(&energy_excl, |s| s.gpu_w_busy),
        pkg_w_busy: r_excl(&energy_excl, |s| s.pkg_w_busy),
        pkg_j_per_1k_tokens: r_excl(&energy_excl, |s| s.pkg_j_per_1k_tokens),
        runs_with_degeneracy: runs
            .iter()
            .filter(|s| {
                !s.gates.stream.degenerate_turns.is_empty()
                    || !s.gates.checkpoint.degenerate_turns.is_empty()
            })
            .count(),
        turns_cut: runs
            .iter()
            .map(|s| s.gates.stream.aborts + s.gates.checkpoint.concluded_turns.len())
            .sum(),
        cost_per_success,
        flagged: runs
            .iter()
            .filter_map(|s| {
                let mut f = flags(s);
                // Needs another run's window, so `flags`, which reads one run, cannot raise it.
                if overlap.contains(&s.run) {
                    f.push("OVERLAP");
                }
                (!f.is_empty()).then(|| (s.run.clone(), f))
            })
            .collect(),
    }
}

/// Shows `[n=k]` when it rests on fewer runs than the set, so one run does not look like five (#2859).
pub fn fmt_range(r: Option<Range>, set_n: usize, f: &dyn Fn(f64) -> String) -> String {
    let Some(r) = r else { return "-".into() };
    let body = if r.min == r.max {
        f(r.median)
    } else {
        format!("{} ({}–{})", f(r.median), f(r.min), f(r.max))
    };
    if r.n < set_n { format!("{body} [n={}]", r.n) } else { body }
}

pub fn ratio(candidate: Option<f64>, baseline: Option<f64>) -> Option<f64> {
    match (candidate, baseline) {
        (Some(c), Some(b)) if b != 0.0 => Some(c / b),
        _ => None,
    }
}

#[cfg(test)]
#[path = "stats_set_tests.rs"]
mod tests;
