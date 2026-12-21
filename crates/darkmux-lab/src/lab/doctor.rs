//! `darkmux lab doctor` — lint the lab registry for schema + path +
//! hash drift, and each workload against the sandbox in effect (#3830).
//!
//! Phase 4 of the lab-reproducibility cluster (#487, #491). Doctor
//! is cheap + offline: schema validation, path existence, content
//! hash recompute, reading each workload document. No expensive
//! operations (no `npm test`, no network, no model dispatch, no
//! sandbox started).

use crate::lab::artifact_dirs::RUN_ARTIFACT_DIRS;
use crate::lab::fixture::FixtureManifest;
use crate::lab::paths::{self, ResolveScope};
use crate::lab::registry::{default_registry_path, LabRegistry, RegisteredFixture};
use crate::lab::sandbox_hash::hash_sandbox_dir;
use anyhow::Result;
use darkmux_sandbox::BackendKind;
use std::path::Path;

/// Result of doctor — operator-formatted output goes through the
/// CLI's print path. `notes` is the sequence of human-readable
/// findings; one entry per check. Doctor is fail-soft: missing
/// registry isn't an error, just a warning with next-step hints.
#[derive(Debug, Default)]
pub struct DoctorReport {
    pub registry_present: bool,
    pub fixture_count: usize,
    pub warnings: Vec<String>,
    pub passes: Vec<String>,
    /// (#3830) Informational findings: printed, but not warnings, so they
    /// never change `lab doctor`'s exit code.
    pub notes: Vec<String>,
}

impl DoctorReport {
    pub fn has_warnings(&self) -> bool {
        !self.warnings.is_empty()
    }
}

pub fn lab_doctor() -> Result<DoctorReport> {
    // (#3830) The one read of `runtime.sandbox`: every workload is checked
    // against the sandbox a run started now would use.
    lab_doctor_under(darkmux_sandbox::selection().map(|s| s.kind))
}

/// [`lab_doctor`] against `sandbox`, the setting as read.
fn lab_doctor_under(sandbox: std::result::Result<BackendKind, String>) -> Result<DoctorReport> {
    let mut report = DoctorReport::default();
    check_registry(&mut report)?;
    check_workloads(&mut report, &sandbox);
    Ok(report)
}

/// (#3830) Every workload a `lab run` could name, as the run would load it,
/// against the sandbox in effect: one note per thing it will not get there
/// that a run goes on without (`sandbox_findings`: a pinned image a host
/// sandbox does not use), a warning per declared runtime darkmux cannot
/// supply there (#3831, `runtime_findings`: a run of it is refused), a
/// warning for a workload that does not load, and one pass when nothing was
/// found.
fn check_workloads(report: &mut DoctorReport, sandbox: &std::result::Result<BackendKind, String>) {
    let ids = crate::lab::run::lab_workloads();
    let kind = match sandbox {
        Ok(kind) => *kind,
        Err(why) => {
            report.warnings.push(format!("{} workloads not checked against a sandbox: {why}", ids.len()));
            return;
        }
    };
    // Matches `lab_run`'s workload user-tier resolution.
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

/// (#3831) Each runtime `workload` declares that darkmux cannot supply
/// under `sandbox` on this machine, one line each: a run of it is refused at
/// its preflight. Read only: nothing is fetched.
fn runtime_findings(workload: &crate::workloads::types::WorkloadSpec, sandbox: BackendKind) -> Vec<String> {
    runtime_findings_on(workload, sandbox, darkmux_platform::current().node_release_platform())
}

/// [`runtime_findings`] on `platform`: a declaration no machine could supply
/// (a runtime darkmux does not manage, a version it does not read or pin)
/// under any sandbox; under a sandbox on the host also one with no build
/// pinned for this machine, and (#3834) a runtime that runs a server of its
/// own where the sandbox cannot hold one. Under Docker the image supplies
/// the runtimes.
fn runtime_findings_on(workload: &crate::workloads::types::WorkloadSpec, sandbox: BackendKind, platform: Option<&str>) -> Vec<String> {
    use darkmux_crew::managed_toolchain::declared;
    let problems = declared::problems(&workload.runtimes);
    if !problems.is_empty() || !sandbox.on_host() {
        return problems;
    }
    let server = declared::local_server_problem(&workload.runtimes, sandbox);
    server.into_iter().chain(declared::resolve(&workload.runtimes, platform).err()).collect()
}

/// (#3830) What `workload` needs from `sandbox` that it will not get there
/// and that a run goes on without, one line each: a pinned image a host
/// sandbox does not use.
fn sandbox_findings(workload: &crate::workloads::types::WorkloadSpec, sandbox: BackendKind) -> Vec<String> {
    // The decision a run's manifest records (`isolation.image_not_used`).
    let unused = crate::providers::coding_task::dispatch_isolation(workload.image.as_deref(), Ok(sandbox)).image_not_used;
    unused.iter().map(|image| darkmux_crew::contained_command::image_not_used_note(image)).collect()
}

fn check_registry(report: &mut DoctorReport) -> Result<()> {
    // The same root every other registry consumer resolves (`fixture_cli`'s
    // register/unregister/list, and `resolve_source_sandbox`'s dispatch-time
    // lookup), so doctor reports the registry a dispatch actually consults.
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

/// A project-local registry left behind beside the user one, named so the
/// operator can find what they registered (shared by the missing-registry
/// and empty-registry cases).
fn push_orphan_signpost(report: &mut DoctorReport, reg_path: &Path) {
    if let Some(orphan) = crate::lab::registry::orphaned_project_local_registry(reg_path) {
        report.warnings.push(crate::lab::registry::orphan_signpost_line(&orphan));
    }
}

/// Every registered fixture: its schema, path and hash ([`check_one`]), and
/// leaked run-artifact dirs ([`check_fixture_cleanliness`]).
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

        // Cleanliness walk (#487, #491): surface run-artifact dirs that
        // leaked into the fixture source. These are excluded from the
        // content hash (artifact_dirs.rs), so check_one's hash-drift
        // check is BLIND to them — a stale `.darkmux-runtime/` or
        // `coverage/` passes hash-clean. This is the observability gap.
        // Runs alongside check_one (not inside it) because it can emit
        // 0..N findings, which won't fit check_one's single-Result shape.
        for finding in check_fixture_cleanliness(name, &entry.path) {
            report.warnings.push(finding);
        }
    }
}

/// Walk a registered fixture's source dir for run-artifact directories
/// that shouldn't live in fixture content. Returns one advisory warning
/// per offending dir. ADVISORY ONLY — never deletes, never hard-fails
/// (operator-sovereignty + doctor's fail-soft posture): warn + suggest a
/// next-step, the operator decides.
///
/// A run-artifact dir (e.g. `.darkmux-runtime/`, `coverage/`) is excluded
/// from the content hash by `artifact_dirs::RUN_ARTIFACT_DIRS`, so it
/// never perturbs hash-equality — which is exactly why a stale one passes
/// `check_one`'s drift check completely clean. This walk is the only
/// doctor surface that sees it.
///
/// Shallow walk: the fixture root plus one level down. The real-world
/// contamination case (a leftover `.darkmux-runtime`/`coverage` from a
/// prior run) sits at the fixture root, and doctor's contract is
/// cheap + offline — a deep recursive walk would betray that. We do NOT
/// descend into `node_modules` (huge + legitimate, it's a
/// HASH_ONLY_EXCLUDE not a run-artifact dir), nor into `.git` (repository
/// history, never flagged, #2888), nor into the artifact dirs themselves
/// (no point — finding the dir is the whole signal).
///
/// `RUN_ARTIFACT_DIRS` is consumed directly from `artifact_dirs` rather
/// than re-listed here — re-listing is precisely the cross-copy drift
/// that #487's single-source-of-truth eliminated; this consumer inherits
/// the canonical list.
fn check_fixture_cleanliness(name: &str, root: &Path) -> Vec<String> {
    let mut findings = Vec::new();
    walk_for_artifacts(name, root, true, &mut findings);
    findings
}

/// One level of the cleanliness walk. `descend` gates the single
/// allowed level of recursion (root → one level down, then stop).
fn walk_for_artifacts(name: &str, dir: &Path, descend: bool, findings: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        // Unreadable dir is non-fatal — doctor is fail-soft, and an
        // I/O error here just means we can't inspect this level.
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

        // (#2888) `.git` is in RUN_ARTIFACT_DIRS so the hash skips it and
        // the per-run clone prunes it, but in a fixture it is repository
        // history: a published fixture is a `git clone`. Flagging it here
        // advised `rm -rf` on that history, unpushed commits included.
        // Never flag it, and never descend into it.
        if file_name == ".git" {
            continue;
        }

        if RUN_ARTIFACT_DIRS.contains(&file_name) {
            findings.push(artifact_warning(name, file_name, &path));
            // Do NOT descend into the artifact dir — the dir itself is
            // the whole signal; its contents add nothing.
            continue;
        }

        // `node_modules` is a HASH_ONLY_EXCLUDE, not a run-artifact dir —
        // it's legitimate fixture content. Don't flag it, and never
        // descend into it (huge + irrelevant to this check).
        if file_name == "node_modules" {
            continue;
        }

        if descend {
            walk_for_artifacts(name, &path, false, findings);
        }
    }
}

/// Advisory warning for one run-artifact dir found in a fixture source.
/// The wording is conditional ("if it's leftover from a prior run"),
/// never imperative. `.git` never reaches here (#2888): the walk skips
/// it, because this remedy is `rm -rf`.
fn artifact_warning(name: &str, dir: &str, path: &Path) -> String {
    let p = path.display();
    format!(
        "fixture '{name}': '{dir}' in source ({p}) is a run-artifact dir, not fixture content — it's excluded from the content hash but shouldn't live in a fixture. If it's leftover from a prior run: `rm -rf {p}` then `dm lab fixture register --force <fixture-path>` to re-baseline."
    )
}

/// Run all doctor checks for one registered fixture. Returns Ok when
/// all pass; Err with an operator-formatted message on the first
/// failure.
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

    // (#2833) A `baseline.test_count` that isn't a non-negative integer
    // (a string, a float, negative) fails the write-the-tests work gate
    // CLOSED at run time — it can never leave a raw, ungated verdict
    // standing — but that only surfaces per-run, after a dispatch already
    // happened. Catching the typo here, offline, before a dispatch is
    // wasted on it, is the whole point of `darkmux lab doctor`.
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

    // Recompute hash + compare to recorded.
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

    // Manifest version drift (recorded vs on-disk).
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

/// Truncate a `blake3:<hex>` to a short readable form for output.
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

    /// A user-tier workload pinning `image` (or none), under the isolated root.
    fn plant_user_workload(state: &darkmux_types::test_isolation::IsolatedState, id: &str, image: Option<&str>) {
        let dir = state.join("workloads");
        std::fs::create_dir_all(&dir).unwrap();
        let mut workload = serde_json::json!({"id": id, "provider": "prompt", "prompt": "hi"});
        if let Some(image) = image {
            workload["image"] = image.into();
        }
        std::fs::write(dir.join(format!("{id}.json")), serde_json::json!({"workload": workload}).to_string()).unwrap();
    }

    /// A clean registered fixture under the isolated root, so the registry
    /// part of the report warns about nothing.
    fn register_clean_fixture(state: &darkmux_types::test_isolation::IsolatedState) {
        let dir = state.join("fx");
        write_fixture(&dir, "demo");
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        reg.save(&default_registry_path(&paths::resolve(ResolveScope::ForceUser))).unwrap();
    }

    const PASS_LINE: &str = "workloads checked against the";

    /// (#3830, review: Seatbelt is the default and must not look broken) A
    /// workload pinning an image a host sandbox (Seatbelt, Landlock) will not
    /// use is NOTED, in the words a run says it with (`image_not_used_note`),
    /// naming the workload: a run goes on without it (with the runtimes the
    /// workload declares, #3831), so it is no warning and leaves the exit
    /// code alone.
    /// The workloads' pass line is absent while there is a note. Under Docker
    /// nothing is noted and the pass line is there. A workload pinning
    /// nothing is never noted.
    #[test]
    #[serial_test::serial]
    fn a_pinned_image_a_host_sandbox_will_not_use_is_noted_not_warned() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        register_clean_fixture(&state);
        plant_user_workload(&state, "pins-node", Some("node:22"));
        plant_user_workload(&state, "pins-nothing", None);
        let note = darkmux_crew::contained_command::image_not_used_note("node:22");
        for host in [BackendKind::Seatbelt, BackendKind::Landlock] {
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

    /// (#3831) A workload whose declared runtimes darkmux cannot supply is a
    /// WARNING naming it (a run of it is refused at its preflight): under
    /// every sandbox for a declaration no machine could supply, and under a
    /// sandbox on the host for one with no build pinned for this machine.
    /// A declaration darkmux supplies here is no finding. Nothing is fetched.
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
        // (#3834) A runtime that runs a server of its own, where the sandbox
        // cannot hold one.
        let pg = spec(serde_json::json!({"postgres": "17"}));
        let landlock = runtime_findings_on(&pg, BackendKind::Landlock, Some("linux-x64"));
        assert!(landlock.len() == 1 && landlock[0].contains("PostgreSQL, which runs a server of its own"), "{landlock:?}");
        assert!(runtime_findings_on(&pg, BackendKind::Seatbelt, Some("darwin-arm64")).is_empty());
        assert!(runtime_findings_on(&pg, BackendKind::Docker, Some("linux-x64")).is_empty());
    }

    /// (#3830) A workload that does not load cannot be checked: a warning
    /// naming it, and no workloads' pass line.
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

    /// (#3830) With `runtime.sandbox` refused, no workload can be checked
    /// against a sandbox, and doctor says so rather than passing.
    #[test]
    #[serial_test::serial]
    fn a_refused_sandbox_setting_is_named_and_no_workload_passes() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        plant_user_workload(&state, "pins-node", Some("node:22"));
        let report = lab_doctor_under(Err("`runtime.sandbox` is `bogus`".into())).unwrap();
        assert!(report.warnings.iter().any(|w| w.contains("not checked against a sandbox") && w.contains("`bogus`")), "{:?}", report.warnings);
        assert!(!report.passes.iter().any(|p| p.contains("workloads checked")), "{:?}", report.passes);
    }

    /// (#3830) Only a host sandbox leaves a pinned image unused; a workload
    /// that pins none needs nothing from any sandbox.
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

    /// Every registered fixture is checked: a clean one passes, a drifted one
    /// warns, and a run-artifact dir left in a fixture warns on its own.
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
        // Now delete the dir.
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
        // Mutate a file → hash changes.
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

    /// (#2833) A mistyped `baseline.test_count` (here: a quoted string
    /// instead of a plain integer) must be caught offline by doctor, before
    /// a dispatch is wasted on a fixture whose write-the-tests gate will
    /// fail closed on every run.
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
        // Leak a stale run-artifact dir (with content) into the source.
        let stale = dir.join(".darkmux-runtime");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("trajectory.jsonl"), "{}").unwrap();
        let mut reg = LabRegistry::default();
        reg.register(&dir, None, false).unwrap();
        let entry = reg.get("demo").unwrap();

        // Hash-drift check passes clean (the artifact dir is excluded
        // from the hash) — proving the cleanliness walk is the only
        // surface that catches this.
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
        // Real content only: a top-level file plus a src/ dir with a file.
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

    /// `node_modules` is a HASH_ONLY_EXCLUDE, not a run-artifact dir —
    /// it's legitimate fixture content and must NOT trigger a warning.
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

    /// (#2888) A fixture that is a git checkout is the normal case for a
    /// published one (`git clone` is how a reader gets pepper-grinder), so
    /// `.git` is repository history, not a run artifact. The warning's
    /// remedy is `rm -rf <path>`, which would delete that history,
    /// unpushed commits included. No finding at the root or one level
    /// down (a vendored submodule).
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

    /// (#2888) Skipping `.git` must not quiet the walk around it: a real
    /// run artifact beside a `.git` still warns.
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
        // Non-prefixed pass-through.
        assert_eq!(short_hash("xyz"), "xyz");
    }
}
