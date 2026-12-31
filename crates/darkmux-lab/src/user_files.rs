//! The lab's user files through the unknown-key gate, and the lab-run preflight. Why: #2993.

use darkmux_types::config_enum::{PreflightRefusal, Scope};
use darkmux_types::paths::{self, ResolveScope};
use darkmux_types::user_files::{check_path_and, check_tiered, FileProblem, Reach, UserFileKind};

use crate::lab::fixture::FixtureManifest;
use crate::lab::registry::{default_registry_path, LabRegistry};
use crate::workloads::types::WorkloadManifest;

/// Every key a past workload schema had and this one does not, taken from `git log`. Why: #2993.
fn workload_retired(path: &str) -> Option<String> {
    let line = match path {
        "workload.expected.test_count_baseline" => {
            "removed in #2833: nothing read it; a coding workload's baseline test count is its fixture's \
             `.fixture.json` `baseline.test_count`. Delete it"
        }
        "workload.agent" => "renamed to `role` (#328): name a darkmux role manifest",
        _ => return None,
    };
    Some(line.to_string())
}

fn fixture_retired(path: &str) -> Option<String> {
    matches!(path, "hash_exclude" | "hash_include").then(|| {
        "removed in #610: nothing read it (the hash excludes are built in). Delete it; a built-in fixture \
         registered from an older darkmux checkout still carries it"
            .to_string()
    })
}

/// A fixture is read only by the run that binds it, so [`Reach::Effective`] has none here. Why: #2993.
pub fn problems(kind: UserFileKind, reach: Reach) -> Vec<FileProblem> {
    match (kind, reach) {
        (UserFileKind::Workload, _) => {
            check_tiered::<WorkloadManifest>(kind, &workload_docs(), &workload_retired, &|_| Vec::new(), reach)
        }
        (UserFileKind::LabFixture, Reach::Effective) => Vec::new(),
        (UserFileKind::LabFixture, Reach::Every) => registered_fixtures()
            .into_iter()
            .filter_map(|(satisfies, manifest)| {
                let mut found =
                    check_path_and::<FixtureManifest>(kind, &manifest, &fixture_retired, &crate::lab::fixture::schema_version_issues)?;
                found.note = Some(match satisfies {
                    Some(s) => format!("only a run that binds `{}` refuses over it", darkmux_types::user_files::escape_text(&s)),
                    None => "it satisfies no requirement, so no run binds it and only a run that binds it would refuse".to_string(),
                });
                Some(found)
            })
            .collect(),
        (
            UserFileKind::Config
            | UserFileKind::Profiles
            | UserFileKind::Role
            | UserFileKind::Skill
            | UserFileKind::Crew
            | UserFileKind::MissionConfig
            | UserFileKind::Rule
            | UserFileKind::WorkspaceSpec,
            _,
        ) => Vec::new(),
    }
}

/// In the order `workloads::load` resolves them: user tier first, and `<id>.json` before `<id>/workload.json`.
/// Why: #2993.
fn workload_docs() -> Vec<(String, std::path::PathBuf)> {
    let user_root = paths::resolve(ResolveScope::ForceUser).root;
    let mut out = Vec::new();
    for dir in crate::workloads::load::on_disk_dirs(&user_root) {
        let (mut flat, mut nested): (Vec<_>, Vec<_>) = crate::workloads::load::documents_in(&dir)
            .into_iter()
            .partition(|p| p.file_name().is_some_and(|n| n != "workload.json"));
        let id_of = |p: &std::path::PathBuf, nested: bool| {
            let named = if nested { p.parent().and_then(|d| d.file_name()) } else { p.file_stem() };
            named.and_then(|n| n.to_str()).map(str::to_string)
        };
        flat.sort();
        nested.sort();
        out.extend(flat.into_iter().filter_map(|p| Some((id_of(&p, false)?, p))));
        out.extend(nested.into_iter().filter_map(|p| Some((id_of(&p, true)?, p))));
    }
    out
}

/// An unreadable registry names no fixtures here; `darkmux lab doctor` reports it. Why: #2993.
fn registered_fixtures() -> Vec<(Option<String>, std::path::PathBuf)> {
    let reg_path = default_registry_path(&paths::resolve(ResolveScope::ForceUser));
    if darkmux_types::user_files::is_operator_state(&reg_path) {
        return Vec::new();
    }
    let Ok(registry) = LabRegistry::load(&reg_path) else { return Vec::new() };
    registry.fixtures.values().map(|f| (f.satisfies.clone(), f.path.join(".fixture.json"))).collect()
}

/// `fixture` is the one this run binds: a bad fixture must not block a run that never reads it. Why: #2993.
pub fn preflight_with(scope: Scope, profiles_file: Option<&str>, fixture: Option<&str>) -> Result<(), PreflightRefusal> {
    preflight_bound(scope, profiles_file, fixture, None)
}

/// A workload its eval defines runs on that eval's fixture, not the first one that satisfies the requirement.
/// Why: #3361.
pub(crate) fn preflight_workload(
    scope: Scope,
    profiles_file: Option<&str>,
    loaded: Option<&crate::workloads::types::LoadedWorkload>,
) -> Result<(), PreflightRefusal> {
    let binds = loaded.and_then(|w| w.manifest.workload.requires_fixture.clone());
    let eval_manifest = loaded
        .and_then(crate::workloads::load::eval_home_of)
        .map(|home| home.fixture_dir.join(".fixture.json"));
    preflight_bound(scope, profiles_file, binds.as_deref(), eval_manifest)
}

/// The same refusals for an eval graded from a checkout that need not be registered.
pub(crate) fn preflight_checkout(scope: Scope, home: &crate::workloads::load::EvalHome, id: &str) -> Result<(), PreflightRefusal> {
    let mut refusal = preflight_bound(scope, None, None, Some(home.fixture_dir.join(".fixture.json")))
        .err()
        .unwrap_or_else(|| PreflightRefusal::none(scope));
    let found = home
        .document(id)
        .and_then(|doc| check_path_and::<WorkloadManifest>(UserFileKind::Workload, &doc, &workload_retired, &|_| Vec::new()));
    refusal.files.extend(found);
    refusal.into_result()
}

fn preflight_bound(
    scope: Scope,
    profiles_file: Option<&str>,
    fixture: Option<&str>,
    bound_manifest: Option<std::path::PathBuf>,
) -> Result<(), PreflightRefusal> {
    let mut refusal = darkmux_crew::user_files::preflight_with(scope, profiles_file)
        .err()
        .unwrap_or_else(|| PreflightRefusal::none(scope));
    refusal.files.extend(UserFileKind::consumed_by(scope).flat_map(|k| problems(k, Reach::Effective)));
    let bound = bound_manifest.or_else(|| {
        registered_fixtures()
            .into_iter()
            .find(|(s, _)| s.as_deref().is_some_and(|s| Some(s) == fixture))
            .map(|(_, manifest)| manifest)
    });
    if let Some(manifest) = bound {
        refusal.files.extend(check_path_and::<FixtureManifest>(
            UserFileKind::LabFixture,
            &manifest,
            &fixture_retired,
            &crate::lab::fixture::schema_version_issues,
        ));
    }
    refusal.into_result()
}

#[cfg(test)]
#[path = "user_files_tests.rs"]
mod tests;
