//! `darkmux lab doctor`: cheap and offline. It runs no tests, dispatches no model and starts no sandbox (#491).

use crate::lab::artifact_dirs::RUN_ARTIFACT_DIRS;
use crate::lab::fixture::FixtureManifest;
use crate::lab::paths::{self, ResolveScope};
use crate::lab::registry::{default_registry_path, LabRegistry, RegisteredFixture};
use crate::lab::sandbox_hash::hash_sandbox_dir;
use anyhow::Result;
use darkmux_sandbox::BackendKind;
use std::path::Path;

/// Fail-soft: a missing registry is a warning, not an error (#491).
#[derive(Debug, Default)]
pub struct DoctorReport {
    pub registry_present: bool,
    pub fixture_count: usize,
    pub warnings: Vec<String>,
    pub passes: Vec<String>,
    /// (#3830) Printed, but never changes the exit code.
    pub notes: Vec<String>,
}

impl DoctorReport {
    pub fn has_warnings(&self) -> bool {
        !self.warnings.is_empty()
    }
}

pub fn lab_doctor() -> Result<DoctorReport> {
    // (#3830) The one read of `runtime.sandbox`: the sandbox a run started now would use.
    lab_doctor_under(darkmux_sandbox::selection().map(|s| s.kind))
}

fn lab_doctor_under(sandbox: std::result::Result<BackendKind, String>) -> Result<DoctorReport> {
    let mut report = DoctorReport::default();
    check_registry(&mut report)?;
    check_workloads(&mut report, &sandbox);
    Ok(report)
}

/// (#3830) A note for what a run goes on without; a warning for what refuses the run (#3831) or does not load.
fn check_workloads(report: &mut DoctorReport, sandbox: &std::result::Result<BackendKind, String>) {
    let ids = crate::lab::run::lab_workloads();
    let kind = match sandbox {
        Ok(kind) => *kind,
        Err(why) => {
            report.warnings.push(format!("{} workloads not checked against a sandbox: {why}", ids.len()));
            return;
        }
    };
    // Matches `lab_run`'s workload lookup.
    let user_root = paths::resolve(ResolveScope::ForceUser).root;
    let before = report.warnings.len() + report.notes.len();
    for id in &ids {
        match crate::workloads::load::load(id, Some(&user_root)) {
            Ok(loaded) => {
                let workload = &loaded.manifest.workload;
                report.notes.extend(sandbox_findings(workload, kind).into_iter().map(|f| format!("workload `{id}`: {f}")));
                report.warnings.extend(runtime_findings(workload, kind).into_iter().map(|f| format!("workload `{id}`: {f}")));
            }
            Err(e) => report.warnings.push(format!("workload `{id}`: not checked against the sandbox, it does not load: {e:#}")),
        }
    }
    if report.warnings.len() + report.notes.len() == before {
        report.passes.push(format!(
            "{} workloads checked against the {} sandbox (`runtime.sandbox`)",
            ids.len(),
            darkmux_sandbox::setting_value(kind)
        ));
    }
}

/// (#3831) A run of such a workload is refused at its preflight. Nothing is fetched here.
fn runtime_findings(workload: &crate::workloads::types::WorkloadSpec, sandbox: BackendKind) -> Vec<String> {
    runtime_findings_on(workload, sandbox, darkmux_platform::current().node_release_platform())
}

/// (#3831) Under Docker the image supplies the runtimes. A runtime that runs its own server may not fit a host
/// sandbox (#3834).
fn runtime_findings_on(workload: &crate::workloads::types::WorkloadSpec, sandbox: BackendKind, platform: Option<&str>) -> Vec<String> {
    use darkmux_crew::managed_toolchain::declared;
    let problems = declared::problems(&workload.runtimes);
    if !problems.is_empty() || !sandbox.on_host() {
        return problems;
    }
    let server = declared::local_server_problem(&workload.runtimes, sandbox);
    server.into_iter().chain(declared::resolve(&workload.runtimes, platform).err()).collect()
}

/// (#3830) Only what a run goes on without; `runtime_findings` holds what refuses it.
fn sandbox_findings(workload: &crate::workloads::types::WorkloadSpec, sandbox: BackendKind) -> Vec<String> {
    // The decision a run's manifest records as `isolation.image_not_used`.
    let unused = crate::providers::coding_task::dispatch_isolation(workload.image.as_deref(), Ok(sandbox)).image_not_used;
    unused.iter().map(|image| darkmux_crew::contained_command::image_not_used_note(image, sandbox)).collect()
}

fn check_registry(report: &mut DoctorReport) -> Result<()> {
    // The registry a dispatch consults (#2613).
    let paths = paths::resolve(ResolveScope::ForceUser);
    let reg_path = default_registry_path(&paths);

    if !reg_path.exists() {
        report.warnings.push(format!(
            "no registry found at {}\n  Options:\n    (a) Bootstrap built-in synthetic fixtures:  `scripts/lab-init.sh`\n    (b) Register your own fixture:              `dm lab fixture register /path/to/your/fixture/`\n    (c) Hand-write the registry:                see docs/lab-registry.md (when published)\n  Until then, `dm lab run` can't resolve any fixture by name.",
            reg_path.display()
        ));
        push_orphan_signpost(report, &reg_path);
        return Ok(());
    }
    report.registry_present = true;

    let registry = LabRegistry::load(&reg_path)?;
    report.fixture_count = registry.fixtures.len();

    if registry.fixtures.is_empty() {
        report.warnings.push(format!(
            "registry at {} is empty — no fixtures registered.\n  Add one: `dm lab fixture register /path/to/your/fixture/`",
            reg_path.display()
        ));
        push_orphan_signpost(report, &reg_path);
        return Ok(());
    }

    check_fixtures(report, &registry);
    Ok(())
}

fn push_orphan_signpost(report: &mut DoctorReport, reg_path: &Path) {
    if let Some(orphan) = crate::lab::registry::orphaned_project_local_registry(reg_path) {
        report.warnings.push(crate::lab::registry::orphan_signpost_line(&orphan));
    }
}

fn check_fixtures(report: &mut DoctorReport, registry: &LabRegistry) {
    for (name, entry) in &registry.fixtures {
        match check_one(name, entry) {
            Ok(()) => {
                report.passes.push(format!(
                    "{name} → {} (hash: {})",
                    entry.path.display(),
                    short_hash(&entry.content_hash),
                ));
            }
            Err(msg) => {
                report.warnings.push(msg);
            }
        }

        // Leaked artifact dirs are left out of the content hash, so the drift check cannot see them. Why: #487.
        for finding in check_fixture_cleanliness(name, &entry.path) {
            report.warnings.push(finding);
        }
    }
}

/// Advisory, never deletes. Only the root and one level down, because doctor stays cheap (#491).
fn check_fixture_cleanliness(name: &str, root: &Path) -> Vec<String> {
    let mut findings = Vec::new();
    walk_for_artifacts(name, root, true, &mut findings);
    findings
}

fn walk_for_artifacts(name: &str, dir: &Path, descend: bool, findings: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        // Fail-soft: a directory that cannot be read is skipped.
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let file_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };

        // (#2888) In a fixture, `.git` is repository history, and the remedy here is `rm -rf`: never flag it.
        if file_name == ".git" {
            continue;
        }

        if RUN_ARTIFACT_DIRS.contains(&file_name) {
            findings.push(artifact_warning(name, file_name, &path));
            continue;
        }

        // Legitimate fixture content, left out of the hash only.
        if file_name == "node_modules" {
            continue;
        }

        if descend {
            walk_for_artifacts(name, &path, false, findings);
        }
    }
}

/// `.git` must never reach here: the remedy is `rm -rf` (#2888).
fn artifact_warning(name: &str, dir: &str, path: &Path) -> String {
    let p = path.display();
    format!(
        "fixture '{name}': '{dir}' in source ({p}) is a run-artifact dir, not fixture content — it's excluded from the content hash but shouldn't live in a fixture. If it's leftover from a prior run: `rm -rf {p}` then `dm lab fixture register --force <fixture-path>` to re-baseline."
    )
}

fn check_one(name: &str, entry: &RegisteredFixture) -> std::result::Result<(), String> {
    if !entry.path.exists() {
        return Err(format!(
            "{name}: registered path no longer exists → {}\n  Either restore the dir OR `dm lab fixture unregister {name}`",
            entry.path.display()
        ));
    }
    if !entry.path.is_dir() {
        return Err(format!(
            "{name}: registered path is not a directory → {}",
            entry.path.display()
        ));
    }

    let manifest = FixtureManifest::load_from_dir(&entry.path)
        .map_err(|e| format!("{name}: .fixture.json invalid: {e}"))?;

    // (#2833) A malformed count fails the work gate closed on every run; catch it before a dispatch is wasted.
    if let Some(test_count) = manifest.baseline.get("test_count") {
        if test_count.as_u64().is_none() {
            return Err(format!(
                "{name}: .fixture.json declares baseline.test_count = {test_count}, which is \
                 not a non-negative integer (e.g. a quoted string or a decimal) — every run \
                 against this fixture will fail the write-the-tests work gate closed until \
                 this is fixed to a plain unquoted integer, e.g. \"test_count\": 14",
            ));
        }
    }

    let missing = manifest.missing_required_files(&entry.path);
    if !missing.is_empty() {
        return Err(format!(
            "{name}: {} required file(s) missing: {}",
            missing.len(),
            missing.join(", ")
        ));
    }

    let current_hash = hash_sandbox_dir(&entry.path)
        .map_err(|e| format!("{name}: hash recompute failed: {e}"))?;
    if current_hash != entry.content_hash {
        return Err(format!(
            "{name}: content drift — recorded {} vs current {}\n  Either restore the fixture, OR\n  `dm lab fixture register --force {}` to accept the new state",
            short_hash(&entry.content_hash),
            short_hash(&current_hash),
            entry.path.display()
        ));
    }

    if entry.manifest_version != manifest.version {
        return Err(format!(
            "{name}: manifest version drift — recorded {} vs on-disk {}\n  `dm lab fixture register --force {}` to accept",
            entry.manifest_version,
            manifest.version,
            entry.path.display()
        ));
    }

    Ok(())
}

fn short_hash(h: &str) -> String {
    if let Some(rest) = h.strip_prefix("blake3:") {
        if rest.len() > 8 {
            return format!("blake3:{}…", &rest[..8]);
        }
    }
    h.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn plant_user_workload(state: &darkmux_types::test_isolation::IsolatedState, id: &str, image: Option<&str>) {
        let dir = state.join("workloads");
        std::fs::create_dir_all(&dir).unwrap();
        let mut workload = serde_json::json!({"id": id, "provider": "prompt", "prompt": "hi"});
        if let Some(image) = image {
            workload["image"] = image.into();
        }
        std::fs::write(dir.join(format!("{id}.json")), serde_json::json!({"workload": workload}).to_string()).unwrap();
    }

    fn register_clean_fixture(state: &darkmux_types::test_isolation::IsolatedState) {
        let dir = state.join("fx");
        write_fixture(&dir, "demo");
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        reg.save(&default_registry_path(&paths::resolve(ResolveScope::ForceUser))).unwrap();
    }

    const PASS_LINE: &str = "workloads checked against the";

    /// Why: #3830.
    #[test]
    #[serial_test::serial]
    fn a_pinned_image_a_host_sandbox_will_not_use_is_noted_not_warned() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        register_clean_fixture(&state);
        plant_user_workload(&state, "pins-node", Some("node:22"));
        plant_user_workload(&state, "pins-nothing", None);
        for host in [BackendKind::Seatbelt, BackendKind::Landlock] {
            let note = darkmux_crew::contained_command::image_not_used_note("node:22", host);
            let report = lab_doctor_under(Ok(host)).unwrap();
            let hits: Vec<&String> = report.notes.iter().filter(|n| n.contains(&note)).collect();
            assert_eq!(hits.len(), 1, "{host:?}: {:?}", report.notes);
            assert!(hits[0].contains("`pins-node`"), "{}", hits[0]);
            assert!(!report.notes.iter().any(|n| n.contains("pins-nothing")), "{:?}", report.notes);
            assert!(report.warnings.is_empty(), "{host:?}: a note is not a warning: {:?}", report.warnings);
            assert!(!report.has_warnings(), "{host:?}: so `lab doctor` exits 0");
            assert!(!report.passes.iter().any(|p| p.contains(PASS_LINE)), "{host:?}: no pass line beside a finding: {:?}", report.passes);
        }
        let docker = lab_doctor_under(Ok(BackendKind::Docker)).unwrap();
        assert!(docker.notes.is_empty() && docker.warnings.is_empty(), "Docker runs the image: {docker:?}");
        assert!(docker.passes.iter().any(|p| p.contains("workloads checked against the docker sandbox")), "{:?}", docker.passes);
    }

    /// Why: #3831.
    #[test]
    #[serial_test::serial]
    fn a_declared_runtime_darkmux_cannot_supply_is_a_warning() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        register_clean_fixture(&state);
        let dir = state.join("workloads");
        std::fs::create_dir_all(&dir).unwrap();
        for (id, runtimes) in [("wants-node-25", serde_json::json!({"node": "25"})), ("wants-node-24", serde_json::json!({"node": "24"}))] {
            let doc = serde_json::json!({"schema_version": "1.3", "workload": {"id": id, "provider": "prompt", "prompt": "hi", "runtimes": runtimes}});
            std::fs::write(dir.join(format!("{id}.json")), doc.to_string()).unwrap();
        }
        for kind in [BackendKind::Seatbelt, BackendKind::Docker] {
            let report = lab_doctor_under(Ok(kind)).unwrap();
            let hits: Vec<&String> = report.warnings.iter().filter(|w| w.contains("`wants-node-25`")).collect();
            assert_eq!(hits.len(), 1, "{kind:?}: {:?}", report.warnings);
            assert!(hits[0].contains("Node 25") && hits[0].contains("it pins"), "{}", hits[0]);
            assert!(!report.warnings.iter().any(|w| w.contains("wants-node-24")), "{kind:?}: {:?}", report.warnings);
        }
        assert!(!darkmux_types::config_access::toolchains_dir().join("node-24.22.3-darwin-arm64").exists(), "doctor fetched");
        let spec = |runtimes: serde_json::Value| {
            serde_json::from_value::<crate::workloads::types::WorkloadSpec>(serde_json::json!({"id": "w", "provider": "prompt", "runtimes": runtimes})).unwrap()
        };
        let python = spec(serde_json::json!({"python": "3.13"}));
        let intel = runtime_findings_on(&python, BackendKind::Seatbelt, Some("darwin-x64"));
        assert!(intel.len() == 1 && intel[0].contains("no Python build for this machine (darwin-x64)"), "{intel:?}");
        assert!(runtime_findings_on(&python, BackendKind::Docker, Some("darwin-x64")).is_empty(), "Docker: the image supplies it");
        assert!(runtime_findings_on(&python, BackendKind::Seatbelt, Some("darwin-arm64")).is_empty());
        assert!(runtime_findings_on(&spec(serde_json::json!({"rubby": "3"})), BackendKind::Docker, Some("darwin-arm64"))[0].contains("`rubby`"));
        // (#3834) A runtime that runs a server of its own.
        let pg = spec(serde_json::json!({"postgres": "17"}));
        let landlock = runtime_findings_on(&pg, BackendKind::Landlock, Some("linux-x64"));
        assert!(landlock.len() == 1 && landlock[0].contains("PostgreSQL, which runs a server of its own"), "{landlock:?}");
        assert!(runtime_findings_on(&pg, BackendKind::Seatbelt, Some("darwin-arm64")).is_empty());
        assert!(runtime_findings_on(&pg, BackendKind::Docker, Some("linux-x64")).is_empty());
    }

    /// Why: #3830.
    #[test]
    #[serial_test::serial]
    fn a_workload_that_does_not_load_warns_and_no_workload_passes() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        register_clean_fixture(&state);
        std::fs::create_dir_all(state.join("workloads")).unwrap();
        std::fs::write(state.join("workloads/broken.json"), "not json").unwrap();
        let report = lab_doctor_under(Ok(BackendKind::Docker)).unwrap();
        let hits: Vec<&String> = report.warnings.iter().filter(|w| w.contains("`broken`")).collect();
        assert_eq!(hits.len(), 1, "{:?}", report.warnings);
        assert!(hits[0].contains("does not load"), "{}", hits[0]);
        assert!(report.has_warnings());
        assert!(!report.passes.iter().any(|p| p.contains(PASS_LINE)), "{:?}", report.passes);
    }

    /// Why: #3830.
    #[test]
    #[serial_test::serial]
    fn a_refused_sandbox_setting_is_named_and_no_workload_passes() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        plant_user_workload(&state, "pins-node", Some("node:22"));
        let report = lab_doctor_under(Err("`runtime.sandbox` is `bogus`".into())).unwrap();
        assert!(report.warnings.iter().any(|w| w.contains("not checked against a sandbox") && w.contains("`bogus`")), "{:?}", report.warnings);
        assert!(!report.passes.iter().any(|p| p.contains("workloads checked")), "{:?}", report.passes);
    }

    /// Why: #3830.
    #[test]
    fn sandbox_findings_name_an_unused_image_only_under_a_host_sandbox() {
        let spec = |image: Option<&str>| {
            let mut w: crate::workloads::types::WorkloadSpec =
                serde_json::from_value(serde_json::json!({"id": "w", "provider": "prompt"})).unwrap();
            w.image = image.map(str::to_string);
            w
        };
        assert_eq!(sandbox_findings(&spec(Some("node:22")), BackendKind::Docker), Vec::<String>::new());
        assert_eq!(sandbox_findings(&spec(Some("node:22")), BackendKind::Seatbelt).len(), 1);
        assert_eq!(sandbox_findings(&spec(Some("node:22")), BackendKind::Landlock).len(), 1);
        assert!(sandbox_findings(&spec(None), BackendKind::Seatbelt).is_empty());
    }

    fn write_fixture(dir: &std::path::Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(".fixture.json"),
            format!(r#"{{"name": "{name}"}}"#),
        )
        .unwrap();
        std::fs::write(dir.join("source.txt"), "baseline content").unwrap();
    }

    #[test]
    fn check_fixtures_passes_clean_fixtures_and_warns_on_drift_and_leaked_artifacts() {
        let tmp = TempDir::new().unwrap();
        let clean = tmp.path().join("clean");
        let drifted = tmp.path().join("drifted");
        write_fixture(&clean, "clean");
        write_fixture(&drifted, "drifted");
        let mut reg = LabRegistry::default();
        reg.register(&clean, None, false).unwrap();
        reg.register(&drifted, None, false).unwrap();
        std::fs::write(drifted.join("source.txt"), "MUTATED").unwrap();
        std::fs::create_dir_all(clean.join(RUN_ARTIFACT_DIRS[0])).unwrap();
        let mut report = DoctorReport::default();
        check_fixtures(&mut report, &reg);
        assert_eq!(report.passes.len(), 1, "{:?}", report.passes);
        assert!(report.passes[0].starts_with("clean → "), "{:?}", report.passes);
        assert!(report.warnings.iter().any(|w| w.contains("drifted") && w.contains("content drift")), "{:?}", report.warnings);
        assert!(report.warnings.iter().any(|w| w.contains("clean") && w.contains(RUN_ARTIFACT_DIRS[0])), "{:?}", report.warnings);
    }

    #[test]
    fn check_one_passes_for_unchanged_fixture() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        write_fixture(&dir, "demo");
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();
        assert!(check_one("demo", entry).is_ok());
    }

    #[test]
    fn check_one_warns_on_missing_path() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        write_fixture(&dir, "demo");
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let entry = reg.get("demo").unwrap();
        let err = check_one("demo", entry).unwrap_err();
        assert!(err.contains("no longer exists"), "got: {err}");
    }

    #[test]
    fn check_one_detects_hash_drift() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        write_fixture(&dir, "demo");
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        std::fs::write(dir.join("source.txt"), "MUTATED").unwrap();
        let entry = reg.get("demo").unwrap();
        let err = check_one("demo", entry).unwrap_err();
        assert!(err.contains("content drift"), "got: {err}");
        assert!(err.contains("dm lab fixture register --force"), "got: {err}");
    }

    #[test]
    fn check_one_detects_missing_required_files() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".fixture.json"),
            r#"{"name": "demo", "required_files": ["src/important.ts"]}"#,
        )
        .unwrap();
        std::fs::write(dir.join("placeholder.txt"), "x").unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();
        let err = check_one("demo", entry).unwrap_err();
        assert!(err.contains("required file(s) missing"), "got: {err}");
        assert!(err.contains("src/important.ts"), "got: {err}");
    }

    /// Why: #2833.
    #[test]
    fn check_one_detects_malformed_baseline_test_count() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".fixture.json"),
            r#"{"name": "demo", "baseline": {"test_count": "14"}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("source.txt"), "x").unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();
        let err = check_one("demo", entry).unwrap_err();
        assert!(err.contains("not a non-negative integer"), "got: {err}");
        assert!(err.contains("test_count"), "got: {err}");
    }

    #[test]
    fn check_one_passes_a_valid_baseline_test_count() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(".fixture.json"),
            r#"{"name": "demo", "baseline": {"test_count": 14}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("source.txt"), "x").unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();
        assert!(check_one("demo", entry).is_ok());
    }

    #[test]
    fn cleanliness_check_warns_on_stale_artifact_dir() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        write_fixture(&dir, "demo");
        let stale = dir.join(".darkmux-runtime");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("trajectory.jsonl"), "{}").unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();

        // Drift passes: only the cleanliness walk sees this.
        assert!(check_one("demo", entry).is_ok());

        let findings = check_fixture_cleanliness("demo", &entry.path);
        assert_eq!(findings.len(), 1, "exactly one finding; got: {findings:?}");
        assert!(
            findings[0].contains(".darkmux-runtime"),
            "got: {}",
            findings[0]
        );
        assert!(
            findings[0].contains("run-artifact dir"),
            "got: {}",
            findings[0]
        );
    }

    #[test]
    fn cleanliness_check_silent_on_clean_fixture() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        write_fixture(&dir, "demo");
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("lib.rs").as_path(), "pub fn x() {}").unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();

        let findings = check_fixture_cleanliness("demo", &entry.path);
        assert!(
            findings.is_empty(),
            "expected zero findings; got: {findings:?}"
        );
    }

    #[test]
    fn cleanliness_check_ignores_node_modules() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        write_fixture(&dir, "demo");
        let nm = dir.join("node_modules").join("left-pad");
        std::fs::create_dir_all(&nm).unwrap();
        std::fs::write(nm.join("index.js"), "module.exports = {};").unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();

        let findings = check_fixture_cleanliness("demo", &entry.path);
        assert!(
            findings.is_empty(),
            "node_modules must not trigger a cleanliness warning; got: {findings:?}"
        );
    }

    /// Why: #2888.
    #[test]
    fn cleanliness_check_never_flags_a_git_checkout() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        write_fixture(&dir, "demo");
        let git = dir.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let sub_git = dir.join("vendor").join(".git");
        std::fs::create_dir_all(&sub_git).unwrap();
        std::fs::write(sub_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();

        let findings = check_fixture_cleanliness("demo", &entry.path);
        assert!(
            findings.is_empty(),
            "a git checkout must not trigger a cleanliness warning (its remedy is rm -rf); got: {findings:?}"
        );
    }

    /// Why: #2888.
    #[test]
    fn cleanliness_check_still_warns_on_artifacts_beside_git() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("fx");
        write_fixture(&dir, "demo");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("coverage")).unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();

        let findings = check_fixture_cleanliness("demo", &entry.path);
        assert_eq!(findings.len(), 1, "exactly the coverage finding; got: {findings:?}");
        assert!(findings[0].contains("'coverage'"), "got: {}", findings[0]);
    }

    #[test]
    fn short_hash_truncates_blake3() {
        assert_eq!(
            short_hash("blake3:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
            "blake3:01234567…"
        );
        assert_eq!(short_hash("xyz"), "xyz");
    }
}
