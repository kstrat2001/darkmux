
use crate::lab::dispatch_end::DispatchEnd;
use crate::lab::inspect::{lab_inspect, resolve_run_path};
use crate::lab::lifecycle::{self, LifecycleRecord, LifecycleStatus};
use crate::lab::manifest::RunManifest;
use crate::workloads::types::InspectionReport;
use anyhow::Result;

#[derive(Debug)]
pub struct CompareResult {
    pub a: InspectionReport,
    pub b: InspectionReport,
    pub delta_walltime_ms: i128,
    pub delta_walltime_pct: f64,
    pub delta_turns: i32,
    pub delta_compactions: i32,
    pub notes: Vec<String>,
}

pub fn lab_compare(run_a: &str, run_b: &str) -> Result<CompareResult> {
    let a = lab_inspect(run_a)?;
    let b = lab_inspect(run_b)?;
    let manifest_a = RunManifest::read_lenient(&resolve_run_path(run_a));
    let manifest_b = RunManifest::read_lenient(&resolve_run_path(run_b));
    let d_wall_ms = b.walltime_ms as i128 - a.walltime_ms as i128;
    let pct = if a.walltime_ms > 0 {
        (d_wall_ms as f64 / a.walltime_ms as f64) * 100.0
    } else {
        0.0
    };
    let mut notes = vec![format!("{} → {}", a.run_id, b.run_id)];
    notes.extend(differences(
        (&a.workload_id, &b.workload_id),
        (
            manifest_a.as_ref().and_then(|m| m.profile.as_deref()),
            manifest_b.as_ref().and_then(|m| m.profile.as_deref()),
        ),
    ));
    notes.extend(outcome_notes(
        &recorded_outcome(run_a, &a, manifest_a.as_ref()),
        &recorded_outcome(run_b, &b, manifest_b.as_ref()),
    ));
    notes.extend([
        format!(
            "wall: {}s → {}s ({}{}s, {}{:.1}%)",
            a.walltime_ms / 1000,
            b.walltime_ms / 1000,
            if d_wall_ms >= 0 { "+" } else { "" },
            d_wall_ms / 1000,
            if pct >= 0.0 { "+" } else { "" },
            pct
        ),
        format!("turns: {} → {}", a.turns, b.turns),
        format!("compactions: {} → {}", a.compactions, b.compactions),
    ]);
    if a.mode.is_some() || b.mode.is_some() {
        notes.push(format!(
            "mode: {:?} → {:?}",
            a.mode, b.mode
        ));
    }
    Ok(CompareResult {
        delta_walltime_ms: d_wall_ms,
        delta_walltime_pct: pct,
        delta_turns: b.turns as i32 - a.turns as i32,
        delta_compactions: b.compactions as i32 - a.compactions as i32,
        a,
        b,
        notes,
    })
}

fn recorded_outcome(run: &str, report: &InspectionReport, manifest: Option<&RunManifest>) -> String {
    let lifecycle = lifecycle::read(&resolve_run_path(run));
    outcome(lifecycle.as_ref(), manifest, report.verify.as_ref().map(|v| v.passed))
}

/// Never a bare pass: a failed or escalated dispatch can still pass its verify, and a run that did not finish is said
/// by its lifecycle, whatever its manifest holds. Why: #3761.
fn outcome(lifecycle: Option<&LifecycleRecord>, manifest: Option<&RunManifest>, verify_passed: Option<bool>) -> String {
    if let Some(rec) = lifecycle.filter(|r| r.status != LifecycleStatus::Complete) {
        let error = rec.error.as_ref().map(|e| format!(": {e}")).unwrap_or_default();
        return format!("{}{error}", rec.status.word());
    }
    let verify = match verify_passed {
        Some(true) => "verify passed",
        Some(false) => "verify failed",
        None => "verify not checked",
    };
    format!("{}, {verify}", dispatch_words(manifest))
}

fn dispatch_words(manifest: Option<&RunManifest>) -> String {
    let (escalation, ok) = manifest.map_or((None, None), |m| (m.escalation.as_deref(), m.ok));
    if escalation.is_none() && ok.is_none() {
        return "dispatch result not recorded".to_string();
    }
    let ended = match DispatchEnd::recorded(escalation, ok.unwrap_or(false)) {
        DispatchEnd::Completed => "completed".to_string(),
        DispatchEnd::Escalated { reason } => format!("escalated ({reason})"),
        DispatchEnd::Failed => "failed".to_string(),
    };
    format!("dispatch {ended}")
}

fn outcome_notes(a: &str, b: &str) -> Vec<String> {
    let mut notes = vec![format!("outcome: {a} → {b}")];
    if a != b {
        notes.push("note: the runs did not end the same way, so the deltas below are not like-for-like".to_string());
    }
    notes
}

/// A profile missing from either manifest is unknown, not a difference. Why: #3038.
fn differences(workloads: (&str, &str), profiles: (Option<&str>, Option<&str>)) -> Vec<String> {
    let mut out = Vec::new();
    if workloads.0 != workloads.1 {
        out.push(format!(
            "note: different workloads ({} vs {}), so the deltas below are not like-for-like",
            workloads.0, workloads.1
        ));
    }
    if let (Some(a), Some(b)) = profiles {
        if a != b {
            out.push(format!(
                "note: different profiles ({a} vs {b}), so the deltas below mix the profile's effect with the run's"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn differences_names_a_workload_and_a_profile_change() {
        let d = differences(("refresh-rotation", "pepper-grinder"), (Some("deep"), Some("small")));
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(d[0].contains("refresh-rotation vs pepper-grinder"), "{}", d[0]);
        assert!(d[1].contains("deep vs small"), "{}", d[1]);
    }

    #[test]
    fn differences_is_quiet_for_like_for_like_and_for_an_unrecorded_profile() {
        assert!(differences(("w", "w"), (Some("p"), Some("p"))).is_empty());
        assert!(differences(("w", "w"), (None, Some("p"))).is_empty());
    }

    #[test]
    fn compare_errors_when_run_dirs_missing() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let err = lab_compare(a.to_str().unwrap(), b.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("no run manifest"));
    }

    fn run_dir(tmp: &TempDir, name: &str, manifest: Option<&str>, lifecycle: Option<(&str, &str)>) -> String {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(rest) = manifest {
            let body = format!(r#"{{"workload":"refresh-rotation","provider":"coding-task","profile":"p","run_id":"{name}","duration_ms":600000{rest}}}"#);
            std::fs::write(dir.join("manifest.json"), body).unwrap();
        }
        if let Some((status, rest)) = lifecycle {
            let body = format!(
                r#"{{"schema_version":"1.1","run_id":"{name}","kind":"lab","workload":"refresh-rotation","profile":"p","started_at_ms":1000,"ended_at_ms":6000,"status":"{status}"{rest}}}"#
            );
            std::fs::write(dir.join("lifecycle.json"), body).unwrap();
        }
        dir.to_string_lossy().to_string()
    }

    /// Why: #3761.
    #[test]
    #[serial_test::serial]
    fn the_notes_say_how_each_run_ended_before_any_delta() {
        let _ = crate::providers::register_builtins();
        let tmp = TempDir::new().unwrap();
        const PASSED: &str = r#","verify":{"passed":true,"details":""}"#;
        const GOOD: &str = "dispatch completed, verify passed";
        let manifest = |rest: &str| Some(format!("{rest}{PASSED}"));
        let good = run_dir(&tmp, "good", manifest(r#","ok":true"#).as_deref(), Some(("complete", "")));
        let cases = [
            (manifest(r#","ok":false"#), None, "dispatch failed, verify passed"),
            (manifest(r#","ok":false,"escalation":"escalation_x""#), None, "dispatch escalated (escalation_x), verify passed"),
            (Some(r#","ok":true,"verify":{"passed":false,"details":"3 failing"}"#.into()), None, "dispatch completed, verify failed"),
            (Some(r#","ok":true"#.into()), None, "dispatch completed, verify not checked"),
            (manifest(""), None, "dispatch result not recorded, verify passed"),
            (None, Some(("error", r#","error":"model failed to load""#)), "error: model failed to load"),
            (None, Some(("interrupted", "")), "interrupted"),
            (manifest(r#","ok":true"#), Some(("running", "")), "running"),
        ];
        for (i, (m, life, want)) in cases.into_iter().enumerate() {
            let other = run_dir(&tmp, &format!("other-{i}"), m.as_deref(), life);
            let notes = lab_compare(&good, &other).unwrap().notes;
            assert_eq!(notes[1], format!("outcome: {GOOD} → {want}"));
            assert!(notes[2].starts_with("note: the runs did not end the same way"), "{notes:?}");
            assert!(notes[3].starts_with("wall: 600s → "), "{notes:?}");
        }
        let twin = run_dir(&tmp, "twin", manifest(r#","ok":true"#).as_deref(), None);
        let notes = lab_compare(&good, &twin).unwrap().notes;
        assert_eq!(notes[1], format!("outcome: {GOOD} → {GOOD}"));
        assert!(notes[2].starts_with("wall: "), "runs that ended alike get no warning: {notes:?}");
    }
}
