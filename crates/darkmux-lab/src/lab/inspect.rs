
use crate::lab::paths::{self, ResolveScope};
use crate::workloads::load::load;
use crate::workloads::registry::with_provider;
use crate::workloads::types::InspectionReport;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

/// Never reads the sandbox, which the model can write. With no `trajectory.jsonl` the fold is empty (#364).
pub fn run_trajectory(run_dir: &Path) -> darkmux_trajectory::TrajectoryFold {
    let own = run_dir.join(darkmux_trajectory::TRAJECTORY_FILE);
    if own.exists() {
        return darkmux_trajectory::TrajectoryFold::from_path(&own);
    }
    darkmux_trajectory::TrajectoryFold::default()
}

pub fn resolve_run_path(run_path: &str) -> PathBuf {
    resolve_run_dir(run_path)
}

/// (#2986) No manifest means the run ended before its provider finished: report its status and error instead.
fn report_from_lifecycle(rec: &crate::lab::lifecycle::LifecycleRecord) -> InspectionReport {
    let status = serde_json::to_value(rec.status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    let mut notes = vec![
        "the run ended before its provider finished, so it has no manifest".to_string(),
        format!("status: {status}"),
    ];
    if let Some(e) = &rec.error {
        notes.push(format!("error: {e}"));
    }
    InspectionReport {
        run_id: rec.run_id.clone(),
        workload_id: rec.workload.clone(),
        walltime_ms: rec.ended_at_ms.map_or(0, |end| end.saturating_sub(rec.started_at_ms)) as u128,
        notes,
        ..Default::default()
    }
}

pub fn lab_inspect(run_path: &str) -> Result<InspectionReport> {
    let run_dir = resolve_run_dir(run_path);
    let manifest_path = run_dir.join("manifest.json");
    if !manifest_path.exists() {
        if let Some(rec) = crate::lab::lifecycle::read(&run_dir) {
            return Ok(report_from_lifecycle(&rec));
        }
        bail!(
            "no run manifest at {} — was this dispatched via `darkmux lab run`?",
            manifest_path.display()
        );
    }
    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let meta: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing {}", manifest_path.display()))?;
    // (#3035) A newer darkmux's run may carry fields this build cannot place.
    let known = darkmux_types::data_version::RUN_MANIFEST_SCHEMA_VERSION;
    if let Some(file_version) = darkmux_types::data_version::newer_under(&meta, darkmux_types::data_version::RUN_MANIFEST_KEY, known) {
        let why = darkmux_types::data_version::newer_refusal("run manifest", &file_version, known);
        return Err(anyhow::anyhow!("{}: {why}", manifest_path.display()));
    }
    checked_run_trajectory(&run_dir)?;
    let manifest: crate::lab::manifest::RunManifest = serde_json::from_value(meta)
        .with_context(|| format!("reading {} as a run manifest", manifest_path.display()))?;
    let workload_id = manifest
        .workload
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("manifest missing 'workload' field"))?;
    let provider_id = manifest
        .provider
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("manifest missing 'provider' field"))?;

    // Never a project-local directory. Why: #2590.
    let user_workloads_root = paths::resolve(ResolveScope::ForceUser).root;
    let loaded = load(workload_id, Some(&user_workloads_root))?;

    let report = with_provider(provider_id, |p| p.inspect(&loaded, &run_dir))??;
    Ok(report)
}

/// (#3035) The one check for every strict reader: counts could silently omit what a newer shape added.
pub fn checked_run_trajectory(run_dir: &Path) -> Result<darkmux_trajectory::TrajectoryFold> {
    let fold = run_trajectory(run_dir);
    let known = darkmux_trajectory::TRAJECTORY_SCHEMA_VERSION;
    if let Some(file_version) = &fold.schema_version {
        let version = serde_json::Value::String(file_version.clone());
        if darkmux_types::data_version::is_newer(&version, known) {
            let why = darkmux_types::data_version::newer_refusal("trajectory", file_version, known);
            return Err(anyhow::anyhow!("{}: {why}", run_dir.join(darkmux_trajectory::TRAJECTORY_FILE).display()));
        }
    }
    Ok(fold)
}

/// A bare id is always under the lab dir, never a same-named directory in the cwd (#1882).
pub(crate) fn resolve_run_dir(path: &str) -> PathBuf {
    if path.contains('/') {
        return PathBuf::from(path);
    }
    darkmux_types::config_access::lab_dir().join(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// The cwd is process-global: every caller must be `#[serial_test::serial]`.
    struct CwdGuard {
        prev: PathBuf,
    }

    impl CwdGuard {
        fn new(dir: &Path) -> Self {
            let prev = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            Self { prev }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.prev);
        }
    }

    /// Moves the real home: the override variable short-circuits the lookup under test (#2590).
    struct RealHomeGuard {
        prev_home: Option<std::ffi::OsString>,
        prev_darkmux_home: Option<std::ffi::OsString>,
    }

    impl RealHomeGuard {
        fn set(dir: &Path) -> Self {
            let prev_home = std::env::var_os("HOME");
            let prev_darkmux_home = std::env::var_os("DARKMUX_HOME");
            unsafe {
                std::env::set_var("HOME", dir);
                std::env::remove_var("DARKMUX_HOME");
            }
            Self {
                prev_home,
                prev_darkmux_home,
            }
        }
    }

    impl Drop for RealHomeGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev_home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
                match &self.prev_darkmux_home {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    /// Why: #2590.
    #[serial_test::serial]
    #[test]
    fn lab_inspect_ignores_a_cwd_local_darkmux_dir_for_workload_lookup() {
        let project = TempDir::new().unwrap();
        std::fs::create_dir_all(project.path().join(".darkmux").join("workloads")).unwrap();
        std::fs::write(
            project
                .path()
                .join(".darkmux")
                .join("workloads")
                .join("cwd-only-ghost.json"),
            r#"{"workload":{"id":"cwd-only-ghost","provider":"prompt","prompt":"hi"}}"#,
        )
        .unwrap();

        // Gets past the manifest check, to the workload lookup under test.
        let run_dir = TempDir::new().unwrap();
        std::fs::write(
            run_dir.path().join("manifest.json"),
            r#"{"workload":"cwd-only-ghost","provider":"prompt"}"#,
        )
        .unwrap();

        // Defines nothing, so the id could only resolve through the cwd.
        let home = TempDir::new().unwrap();
        let _home_guard = RealHomeGuard::set(home.path());
        let _cwd_guard = CwdGuard::new(project.path());

        let err = lab_inspect(run_dir.path().to_str().unwrap()).unwrap_err();

        assert!(
            err.to_string().contains("not found"),
            "lab_inspect must not resolve a cwd-only workload id when \
             inspecting a run — the user tier is forced home (#2590); \
             got: {err}"
        );
    }

    /// Why: #3035.
    #[test]
    fn lab_inspect_refuses_a_run_manifest_from_a_newer_darkmux() {
        let run_dir = TempDir::new().unwrap();
        std::fs::write(
            run_dir.path().join("manifest.json"),
            r#"{"manifest_schema_version":"999.0","workload":"w","provider":"prompt"}"#,
        )
        .unwrap();
        let err = lab_inspect(run_dir.path().to_str().unwrap()).unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux (run manifest `999.0`") && err.contains("Upgrade darkmux."), "{err}");
    }

    #[test]
    fn lab_inspect_refuses_a_trajectory_from_a_newer_darkmux() {
        let run_dir = TempDir::new().unwrap();
        std::fs::write(run_dir.path().join("manifest.json"), r#"{"workload":"w","provider":"prompt"}"#).unwrap();
        std::fs::write(
            run_dir.path().join(darkmux_trajectory::TRAJECTORY_FILE),
            "{\"type\":\"trajectory.header\",\"schema_version\":\"999.0\"}\n",
        )
        .unwrap();
        let err = lab_inspect(run_dir.path().to_str().unwrap()).unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux (trajectory `999.0`") && err.contains("Upgrade darkmux."), "{err}");
    }

    #[test]
    fn resolve_run_dir_absolute() {
        let p = resolve_run_dir("/tmp/some/run");
        assert_eq!(p, PathBuf::from("/tmp/some/run"));
    }

    #[test]
    fn resolve_run_dir_relative() {
        let p = resolve_run_dir("./local/run");
        assert_eq!(p, PathBuf::from("./local/run"));
    }

    /// Serial: another test could re-point `lab_dir()` between the two reads.
    #[test]
    #[serial_test::serial]
    fn resolve_run_dir_id_resolves_under_the_lab_dir_even_when_missing() {
        let p = resolve_run_dir("just-an-id");
        // Existence is checked later, and that error names the place that was looked in.
        assert_eq!(p, darkmux_types::config_access::lab_dir().join("just-an-id"));
    }

    #[test]
    fn lab_inspect_errors_on_missing_manifest() {
        let tmp = TempDir::new().unwrap();
        let err = lab_inspect(tmp.path().to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("no run manifest"));
    }

    #[test]
    fn a_run_without_its_own_trajectory_folds_to_nothing() {
        let run = TempDir::new().unwrap();
        let sandbox = TempDir::new().unwrap();
        let rt = sandbox.path().join(".darkmux-runtime");
        std::fs::create_dir_all(&rt).unwrap();
        std::fs::write(rt.join("trajectory.jsonl"), "{\"type\":\"model.completed\",\"seq\":1}\n").unwrap();
        std::fs::write(
            run.path().join("manifest.json"),
            serde_json::json!({ "sandbox": sandbox.path() }).to_string(),
        )
        .unwrap();
        std::fs::write(run.path().join("metrics.json"), r#"{"turns":9,"total_prompt_tokens":175557}"#).unwrap();
        assert_eq!(run_trajectory(run.path()).turns(), 0, "neither the sandbox nor metrics.json is read");

        std::fs::write(run.path().join("trajectory.jsonl"), "{\"type\":\"model.completed\",\"seq\":1}\n").unwrap();
        assert_eq!(run_trajectory(run.path()).turns(), 1, "the run's own copy is the one read");
    }
}
