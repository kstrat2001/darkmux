
use crate::lab::inspect::{lab_inspect, resolve_run_path};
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
    let manifest_a = crate::lab::manifest::RunManifest::read_lenient(&resolve_run_path(run_a));
    let manifest_b = crate::lab::manifest::RunManifest::read_lenient(&resolve_run_path(run_b));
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
    let (out_a, out_b) = (outcome_label(&a, manifest_a.as_ref()), outcome_label(&b, manifest_b.as_ref()));
    notes.push(format!("outcome: {out_a} → {out_b}"));
    if out_a != out_b {
        notes.push(format!(
            "note: outcomes differ ({out_a} vs {out_b}), so the timing deltas below are not like-for-like"
        ));
    }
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

fn outcome_label(r: &InspectionReport, manifest: Option<&crate::lab::manifest::RunManifest>) -> String {
    if let Some(v) = r.verify.as_ref() {
        return if v.passed { "pass".to_string() } else { "verify-fail".to_string() };
    }
    if let Some(m) = manifest {
        if let Some(esc) = m.escalation.as_ref() {
            return format!("escalated ({esc})");
        }
        if let Some(ok) = m.ok {
            return if ok { "ok (no verify)".to_string() } else { "dispatch-fail".to_string() };
        }
    }
    // Lifecycle-only runs carry status/error lines in `notes` (see `report_from_lifecycle`): #3761.
    if let Some(err) = r.notes.iter().find(|n| n.starts_with("error:") || n.starts_with("status:")) {
        return err.clone();
    }
    "unknown".to_string()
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

    /// Why: #3761.
    #[test]
    fn outcome_label_distinguishes_pass_fail_manifest_and_lifecycle_error() {
        let base = InspectionReport {
            run_id: "r1".into(),
            workload_id: "w".into(),
            walltime_ms: 1000,
            rest_ms: 0,
            turns: 1,
            compactions: 0,
            mode: None,
            verify: Some(crate::workloads::types::VerifyReport {
                passed: true,
                details: String::new(),
            }),
            notes: vec![],
        };
        assert_eq!(outcome_label(&base, None), "pass");
        let failed = InspectionReport {
            verify: Some(crate::workloads::types::VerifyReport {
                passed: false,
                details: "exit 1".into(),
            }),
            ..base.clone()
        };
        assert_eq!(outcome_label(&failed, None), "verify-fail");
        let errored = InspectionReport {
            verify: None,
            notes: vec!["status: error".into(), "error: model failed to load".into()],
            ..base.clone()
        };
        assert_eq!(outcome_label(&errored, None), "status: error");
        let no_verify = InspectionReport { verify: None, notes: vec![], ..base };
        let mut m = crate::lab::manifest::RunManifest::default();
        m.ok = Some(false);
        assert_eq!(outcome_label(&no_verify, Some(&m)), "dispatch-fail");
        m.ok = Some(true);
        assert_eq!(outcome_label(&no_verify, Some(&m)), "ok (no verify)");
    }
}
