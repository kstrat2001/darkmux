//! (#2855) The text `darkmux run stats` prints, as pure functions so what an operator reads is tested.

use serde::Serialize;

/// These strings ride the trajectory, which the model can write, so an escape sequence could repaint the terminal.
/// JSON output needs no such pass. Why: #2870.
fn sanitize_for_terminal(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// One function, so a column's width and its printed value are measured on the same string (#2870).
fn sanitized_models(models: &[String]) -> String {
    models.iter().map(|m| sanitize_for_terminal(m)).collect::<Vec<_>>().join(", ")
}

/// Rest prints beside wall and active, and failed checks print last: a figure is neither hidden nor shown without
/// its caveat. Why: #2859.
pub fn run_text(s: &crate::lab::stats::RunStats) -> String {
    let mut out = String::new();
    let secs = |ms: u64| ms as f64 / 1000.0;
    p!(out, "run:         {}", s.run);
    if let Some(m) = &s.model {
        p!(out, "model:       {}", sanitize_for_terminal(m));
    }
    p!(out,
        "result:      {}{}",
        s.result.as_deref().map(sanitize_for_terminal).unwrap_or_else(|| "?".into()),
        s.verify.as_deref().map(|v| format!("   verify: {}", sanitize_for_terminal(v))).unwrap_or_default()
    );
    p!(out);

    p!(out, 
        "time         wall {:.0}s   rest {:.0}s   active {:.0}s",
        secs(s.wall_ms),
        secs(s.rest_ms),
        secs(s.active_ms)
    );
    if s.rest_events > 0 {
        // Never a mean, which would hide the ratchet (#2870).
        p!(out, 
            "             {} rests, delays {:?}ms{}",
            s.rest_events,
            s.rest_delays_ms,
            if s.thermal_ratchet_fired { "  (ratchet fired)" } else { "" }
        );
    }
    p!(out, 
        "work         {} turns   {} compactions   {} tool calls ({} failed)",
        s.turns, s.compactions, s.tool_calls_total, s.tool_calls_failed
    );
    p!(out, "{}", workspace_line(s.workspace_changes.as_ref()));
    p!(out, 
        "output       {} completion tokens   {} reasoning chars   {} content chars",
        s.completion_tokens, s.reasoning_chars, s.content_chars
    );
    match (s.tok_per_s, s.billed_gen_fraction) {
        (Some(t), Some(f)) => p!(out, 
            "throughput   {t} tok/s over {:.0}% of generation ({:.0}s of {:.0}s)",
            f * 100.0,
            secs(s.gen_ms_billed),
            secs(s.gen_ms_all)
        ),
        _ => p!(out, "throughput   (no billed generation recorded)"),
    }

    // Always both gates: one line let a reader take the checkpoint's silence for the whole answer. Why: #2859.
    let g = &s.gates;
    let dp = crate::lab::stats::TAIL_RATIO_DISPLAY_DP;
    let ratio = |r: Option<f64>| {
        r.map(|r| format!("   min ratio {:.*}", dp, r)).unwrap_or_default()
    };
    p!(out, 
        "stream gate  {} observations   {} degenerate   {} aborts{}",
        g.stream.observations,
        g.stream.degenerate_turns.len(),
        g.stream.aborts,
        ratio(g.stream.min_tail_ratio)
    );
    p!(out, 
        "checkpoint   {} observations   {} degenerate   {} cut{}{}",
        g.checkpoint.observations,
        g.checkpoint.degenerate_turns.len(),
        g.checkpoint.concluded_turns.len(),
        ratio(g.checkpoint.min_tail_ratio),
        g.checkpoint.policy.as_deref().map(|p| format!("   policy={}", sanitize_for_terminal(p))).unwrap_or_default()
    );

    host_text(s, &mut out);

    let caveats = s.unreconciled();
    if !caveats.is_empty() {
        p!(out);
        p!(out, "not reconciled, so do not quote these figures without saying so:");
        for c in &caveats {
            p!(out, "  - {c}");
        }
    }
    out
}


pub(crate) fn workspace_line(w: Option<&darkmux_flow::payload::WorkspaceChanges>) -> String {
    let said = match w {
        None => "not recorded".to_string(),
        Some(w) => match w.files_changed {
            None => format!("not measured: {}", sanitize_for_terminal(w.not_measured.as_deref().unwrap_or("no reason recorded"))),
            Some(0) => format!("no changes{}", outside(&w.excluded)),
            Some(n) => format!("{n} file{} changed   {}", if n == 1 { "" } else { "s" }, lines_said(w)),
        },
    };
    format!("workspace    {said}")
}

/// What a "no changes" did not look at (#3236).
fn outside(excluded: &[String]) -> String {
    if excluded.is_empty() {
        return String::new();
    }
    let named: Vec<String> = excluded
        .iter()
        .map(|e| match e.as_str() {
            darkmux_flow::payload::WorkspaceChanges::GIT_IGNORED => "git-ignored files".to_string(),
            darkmux_flow::payload::WorkspaceChanges::NESTED_REPOSITORIES => "nested repositories".to_string(),
            darkmux_flow::payload::WorkspaceChanges::SUBMODULES => "submodules".to_string(),
            darkmux_flow::payload::WorkspaceChanges::LARGE_FILES => "files over 50 MB (compared by size and time)".to_string(),
            dir => format!("{}/", sanitize_for_terminal(dir)),
        })
        .collect();
    format!(" outside {}", named.join(", "))
}

fn lines_said(w: &darkmux_flow::payload::WorkspaceChanges) -> String {
    match (w.lines_added, w.lines_removed) {
        (Some(a), Some(r)) => format!("+{a} -{r}"),
        _ => "lines not measured".to_string(),
    }
}

fn host_text(s: &crate::lab::stats::RunStats, out: &mut String) {
    match s.hardware {
        Some(darkmux_types::Hardware::Unknown) => {
            p!(out, "power        not measured for this run: another machine served its model (hardware: unknown)");
            return;
        }
        None => {
            p!(out, "power        not measured for this run: it recorded no hardware, so this machine's readings can't be attributed to it");
            return;
        }
        Some(darkmux_types::Hardware::SubmittingMachine) => {}
    }
    if let Some(pkg) = s.pkg_w_busy {
        power_text(s, pkg, out);
    }
    // Board sensors are read independently of power (#3331).
    if let Some(t) = s.board_temp_c_max_busy {
        p!(out, 
            "board        hottest sensor {t} °C{}",
            s.fan_rpm_max_busy.map(|f| format!("   fan max {f} rpm")).unwrap_or_default()
        );
    }
}

fn power_text(s: &crate::lab::stats::RunStats, pkg: f64, out: &mut String) {
    // (#3331) With no per-rail split the busy share comes from the model streams, so the line says which.
    let rails = match (s.gpu_w_busy, s.cpu_w_busy) {
        (Some(gpu), Some(cpu)) => format!("gpu {gpu} W   cpu {cpu} W   "),
        _ => String::new(),
    };
    let busy = match (s.gpu_duty_pct, s.busy_ms) {
        (Some(d), _) => format!("busy {d}% of the run"),
        (None, Some(b)) if s.wall_ms > 0 => {
            format!("busy {:.1}% of the run (model streams)", 100.0 * b as f64 / s.wall_ms as f64)
        }
        _ => "busy share unknown".to_string(),
    };
    p!(out, 
        "power        {rails}package {pkg} W   {busy} ({} samples)",
        s.samples_busy + s.samples_idle
    );
    if let Some(j) = s.pkg_j_per_1k_tokens {
        p!(out, 
            "energy       {j} J per 1k tokens{}",
            s.pkg_j_busy.map(|t| format!("   {:.1} kJ while busy", t / 1000.0)).unwrap_or_default()
        );
    }
    if !s.thermal_states_busy.is_empty() {
        let states: Vec<String> =
            s.thermal_states_busy.iter().map(|(k, v)| format!("{k} {v}")).collect();
        p!(out, 
            "thermal      {}   cpu speed limit min {}",
            states.join(", "),
            s.cpu_speed_limit_min.map_or("not read".to_string(), |p| format!("{p}%"))
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SetError {
    pub run: String,
    pub error: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct StatsSet {
    pub runs: Vec<crate::lab::stats::RunStats>,
    /// Never dropped: a set short by one run reads as a different arm (#2859).
    pub errors: Vec<SetError>,
    /// Counted once. A notice, so the exit code does not change.
    pub duplicates: Vec<String>,
}

pub fn load_set(ids: &[String]) -> StatsSet {
    let mut set = StatsSet { runs: Vec::new(), errors: Vec::new(), duplicates: Vec::new() };
    let mut seen = std::collections::BTreeSet::new();
    for id in ids {
        match crate::lab::stats::run_stats(id) {
            // By the run it resolved to, not the argument text: a run counted twice skews every total.
            Ok(s) => {
                if seen.insert(s.run.clone()) {
                    set.runs.push(s);
                } else {
                    set.duplicates.push(s.run);
                }
            }
            Err(e) => set.errors.push(SetError { run: id.clone(), error: format!("{e:#}") }),
        }
    }
    set
}

fn fmt_secs(ms: f64) -> String {
    format!("{:.0}s", ms / 1000.0)
}

fn fmt_opt(v: Option<f64>, dp: usize) -> String {
    v.map(|v| format!("{v:.dp$}")).unwrap_or_else(|| "-".into())
}

/// Every row prints: dropping one that did not reconcile would be choosing the answer. Why: #2859.
fn table_text(out: &mut String, set: &StatsSet) {
    use crate::lab::stats_set::{flags, overlapping};
    let overlap = overlapping(&set.runs);
    let w = set.runs.iter().map(|s| s.run.len()).chain(set.errors.iter().map(|e| e.run.len())).max().unwrap_or(3).max(3);
    p!(out,
        "{:<w$}  {:>6} {:>7} {:>6} {:>5} {:>7} {:>6} {:>7} {:>4} {:>6} {:>5} {:>7}  flags",
        "run", "verify", "active", "rest", "turns", "tok/s", "billed", "out tok", "cuts", "pkgW", "duty", "J/1ktok"
    );
    for s in &set.runs {
        let mut f = flags(s);
        if overlap.contains(&s.run) {
            f.push("OVERLAP");
        }
        p!(out, 
            "{:<w$}  {:>6} {:>7} {:>6} {:>5} {:>7} {:>6} {:>7} {:>4} {:>6} {:>5} {:>7}  {}",
            s.run,
            s.verify.as_deref().map(sanitize_for_terminal).unwrap_or_else(|| "-".into()),
            fmt_secs(s.active_ms as f64),
            fmt_secs(s.rest_ms as f64),
            s.turns,
            fmt_opt(s.tok_per_s, 1),
            s.billed_gen_fraction.map(|f| format!("{:.0}%", f * 100.0)).unwrap_or_else(|| "-".into()),
            s.completion_tokens,
            s.gates.stream.aborts + s.gates.checkpoint.concluded_turns.len(),
            fmt_opt(s.pkg_w_busy, 1),
            s.gpu_duty_pct.map(|d| format!("{d:.0}%")).unwrap_or_else(|| "-".into()),
            fmt_opt(s.pkg_j_per_1k_tokens, 0),
            if f.is_empty() { "ok".to_string() } else { f.join(",") },
        );
    }
    for SetError { run: r, error: e } in &set.errors {
        p!(out, "{r:<w$}  not counted: {e}");
    }
}

/// A run in both arms makes every ratio that touches it 1.00x. Why: #2870.
fn cross_arm_overlap(cand: &StatsSet, base: &StatsSet) -> Vec<String> {
    let base_ids: std::collections::BTreeSet<&str> = base.runs.iter().map(|s| s.run.as_str()).collect();
    cand.runs.iter().map(|s| s.run.as_str()).filter(|r| base_ids.contains(r)).map(str::to_string).collect()
}

pub fn sets_text(cand: &StatsSet, base: Option<&StatsSet>) -> String {
    let mut out = String::new();
    use crate::lab::stats_set::{fmt_range, ratio, summarize, SetSummary};
    let c = summarize(&cand.runs);
    let b = base.map(|b| summarize(&b.runs));

    if let Some(bs) = base {
        p!(out, "baseline");
        table_text(&mut out, bs);
        p!(out);
        p!(out, "candidate");
    }
    table_text(&mut out, cand);
    p!(out);

    let secs = |v: f64| fmt_secs(v);
    let one = |v: f64| format!("{v:.1}");
    let pct = |v: f64| format!("{:.0}%", v * 100.0);
    let int = |v: f64| format!("{v:.0}");
    type Row<'a> = (&'a str, fn(&SetSummary) -> Option<crate::lab::stats_set::Range>, &'a dyn Fn(f64) -> String);
    let rows: [Row; 9] = [
        ("active", |s| s.active_ms, &secs),
        ("rest", |s| s.rest_ms, &secs),
        ("turns", |s| s.turns, &int),
        ("tokens (compl.)", |s| s.completion_tokens, &int),
        ("tok/s", |s| s.tok_per_s, &one),
        ("billed share", |s| s.billed_gen_fraction, &pct),
        ("gpu W busy", |s| s.gpu_w_busy, &one),
        ("package W busy", |s| s.pkg_w_busy, &one),
        ("J per 1k tokens", |s| s.pkg_j_per_1k_tokens, &int),
    ];
    let outcome = |s: &SetSummary| {
        format!("{} of {} passed", s.passed, s.n)
            + &if s.unverified > 0 { format!(", {} unverified", s.unverified) } else { String::new() }
    };
    type CostRow<'a> = (&'a str, fn(&SetSummary) -> Option<f64>, &'a dyn Fn(f64) -> String);
    let cost: [CostRow; 3] = [
        ("active", |s| s.cost_per_success.active_ms, &secs),
        ("GPU busy", |s| s.cost_per_success.gpu_busy_ms, &secs),
        ("energy (busy)", |s| s.cost_per_success.pkg_joules.map(|j| j / 1000.0), &|v| format!("{v:.1} kJ")),
    ];

    match &b {
        None => {
            p!(out, "set          {}   models: {}", outcome(&c), sanitized_models(&c.models));
            for (name, get, f) in &rows {
                p!(out, "  {name:<16} {}", fmt_range(get(&c), c.n, f));
            }
            p!(out, 
                "  {:<16} {} runs with degeneracy, {} turns cut",
                "detection", c.runs_with_degeneracy, c.turns_cut
            );
            p!(out, "cost per successful run");
            for (name, get, f) in &cost {
                p!(out, "  {name:<16} {}", get(&c).map(f).unwrap_or_else(|| "-".into()));
            }
        }
        Some(b) => {
            let baseline_models = sanitized_models(&b.models);
            let candidate_models = sanitized_models(&c.models);
            let col = 26.max(baseline_models.len() + 2);
            p!(out, "{:<18} {:<col$} {:<col$} moved", "", "baseline", "candidate");
            p!(out, "{:<18} {:<col$} {:<col$}", "outcome", outcome(b), outcome(&c));
            p!(out, "{:<18} {:<col$} {:<col$}", "models", baseline_models, candidate_models);
            for (name, get, f) in &rows {
                let moved = ratio(get(&c).map(|r| r.median), get(b).map(|r| r.median))
                    .map(|x| format!("{x:.2}x"))
                    .unwrap_or_default();
                p!(out, 
                    "{name:<18} {:<col$} {:<col$} {moved}",
                    fmt_range(get(b), b.n, f),
                    fmt_range(get(&c), c.n, f)
                );
            }
            p!(out, 
                "{:<18} {:<col$} {:<col$}",
                "degeneracy",
                format!("{} runs, {} cuts", b.runs_with_degeneracy, b.turns_cut),
                format!("{} runs, {} cuts", c.runs_with_degeneracy, c.turns_cut)
            );
            p!(out, "cost per successful run (every run's cost, divided by the runs that passed)");
            for (name, get, f) in &cost {
                let show = |s: &SetSummary| get(s).map(f).unwrap_or_else(|| "-".into());
                let moved = ratio(get(&c), get(b)).map(|x| format!("{x:.2}x")).unwrap_or_default();
                p!(out, "  {name:<16} {:<col$} {:<col$} {moved}", show(b), show(&c));
            }
        }
    }

    let mut notes: Vec<String> = Vec::new();
    for (label, s) in b.iter().map(|s| ("baseline", s)).chain(std::iter::once(("candidate", &c))) {
        let label = if b.is_some() { format!("{label}: ") } else { String::new() };
        if s.passed_with_runtime_error > 0 {
            notes.push(format!(
                "{label}{} of the {} passes came from runs whose runtime result was `error`; \
                 if this fixture's verify is green on an untouched tree, those passes do not \
                 show the task was done, and cost per success is understated",
                s.passed_with_runtime_error, s.passed
            ));
        }
        if s.models.len() > 1 {
            notes.push(format!("{label}the set mixes {} models", s.models.len()));
        }
        for w in &s.cost_per_success.withheld {
            notes.push(format!("{label}cost per success withheld: {w}"));
        }
        for (run, f) in &s.flagged {
            notes.push(format!("{label}{run}: {}", f.join(", ")));
        }
    }
    for d in cand.duplicates.iter().chain(base.iter().flat_map(|b| b.duplicates.iter())) {
        notes.push(format!("{d} was listed more than once and is counted once"));
    }
    if let Some(b) = base {
        for run in cross_arm_overlap(cand, b) {
            notes.push(format!(
                "{run} is in both the candidate and the baseline; any comparison touching it is 1.00x by construction"
            ));
        }
    }
    let errors = cand.errors.len() + base.map_or(0, |b| b.errors.len());
    if errors > 0 {
        notes.push(format!("{errors} listed run(s) are not in the figures above; see their rows"));
    }
    if !notes.is_empty() {
        p!(out);
        p!(out, "read before quoting:");
        for n in &notes {
            p!(out, "  - {n}");
        }
        p!(out, "  (flag meanings: `darkmux run stats <run>` explains a single run's failed checks)");
    }
    out
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct SetView<'a> {
    pub runs: &'a [crate::lab::stats::RunStats],
    pub summary: crate::lab::stats_set::SetSummary,
    pub errors: &'a [SetError],
    pub duplicates: &'a [String],
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct RunSetStats<'a> {
    #[serde(flatten)]
    pub candidate: SetView<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<SetView<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cross_arm_overlap: Option<Vec<String>>,
}

fn set_view(set: &StatsSet) -> SetView<'_> {
    SetView {
        runs: &set.runs,
        summary: crate::lab::stats_set::summarize(&set.runs),
        errors: &set.errors,
        duplicates: &set.duplicates,
    }
}

pub fn sets_json<'a>(cand: &'a StatsSet, base: Option<&'a StatsSet>) -> RunSetStats<'a> {
    RunSetStats {
        candidate: set_view(cand),
        baseline: base.map(set_view),
        cross_arm_overlap: base.map(|b| cross_arm_overlap(cand, b)),
    }
}

/// An unread run fails the command, so a script cannot take a partial set for a whole one; a duplicate does not.
pub fn exit_code(cand: &StatsSet, base: Option<&StatsSet>) -> i32 {
    let errored = !cand.errors.is_empty() || base.is_some_and(|b| !b.errors.is_empty());
    if errored { 1 } else { 0 }
}

#[cfg(test)]
#[path = "stats_render_tests.rs"]
mod tests;
