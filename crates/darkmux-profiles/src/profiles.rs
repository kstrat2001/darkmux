use darkmux_types::{Profile, ProfileRegistry, QuarantinedEntry, QuarantinedEntryKind};
use anyhow::{Context, Result, anyhow, bail};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct LoadedRegistry {
    pub registry: ProfileRegistry,
    pub path: PathBuf,
}

/// Never the working directory: 4.0 dropped project-local discovery (doctor names a leftover).
/// `DARKMUX_PROFILES` short-circuits this list (see `load_registry`).
pub fn default_locations() -> Vec<PathBuf> {
    let mut out = vec![darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).profiles];
    if let Some(home) = dirs::home_dir() {
        out.push(home.join(".config").join("darkmux").join("profiles.json"));
    }
    out
}

/// Unknown keys only: wrong-type values and missing keys are quarantined by name instead: #1282.
pub fn user_file_problem(path: &Path) -> Option<darkmux_types::user_files::FileProblem> {
    use darkmux_types::user_files::{check_path_and, UserFileKind};
    let found = check_path_and::<ProfileRegistry>(UserFileKind::Profiles, path, &|_| None, &registry_shape_issues)?;
    keys_only(found)
}

/// What a write checks before it writes: #3569.
pub fn user_file_problem_text(path: &Path, text: &str) -> Option<darkmux_types::user_files::FileProblem> {
    use darkmux_types::user_files::{check_text_and, UserFileKind};
    let found = check_text_and::<ProfileRegistry>(UserFileKind::Profiles, path, text, &|_| None, &registry_shape_issues)?;
    keys_only(found)
}

fn registry_shape_issues(doc: &serde_json::Value) -> Vec<darkmux_types::user_files::KeyIssue> {
    use darkmux_types::user_files::{Issue, KeyIssue};
    ProfileRegistry::inline_endpoint_rewrites(doc)
        .into_iter()
        .map(|r| KeyIssue { issue: Issue::Removed(r.line()), path: r.path })
        .chain(darkmux_types::bare_utility_in(doc).map(|(path, line)| KeyIssue { issue: Issue::Removed(line), path: path.to_string() }))
        .collect()
}

fn keys_only(mut found: darkmux_types::user_files::FileProblem) -> Option<darkmux_types::user_files::FileProblem> {
    use darkmux_types::user_files::{Issue, Problem};
    if let Problem::Keys(keys) = &mut found.problem {
        keys.retain(|k| !matches!(k.issue, Issue::WrongType { .. } | Issue::Missing { .. }));
        if keys.is_empty() {
            return None;
        }
    }
    Some(found)
}

pub fn load_registry(explicit: Option<&str>) -> Result<LoadedRegistry> {
    load_registry_with(explicit, true)
}

/// Why: #2902.
pub fn load_registry_quiet(explicit: Option<&str>) -> Result<LoadedRegistry> {
    load_registry_with(explicit, false)
}

fn load_registry_with(explicit: Option<&str>, announce: bool) -> Result<LoadedRegistry> {
    if let Some((path, source)) = registry_source(explicit) {
        return load_from(path, source, announce);
    }
    let listed = default_locations()
        .iter()
        .map(|p| format!("  {}", p.display()))
        .collect::<Vec<_>>()
        .join("\n");
    bail!(
        "darkmux: no profile registry found.\n\
         Looked in:\n{}\n\
         Run `darkmux init` to bootstrap one, or create it manually \
         (see profiles.example.json in the darkmux repo).",
        listed
    );
}

/// An override is returned even when its file is absent, so a typo fails fast.
fn registry_source(explicit: Option<&str>) -> Option<(PathBuf, &'static str)> {
    if let Some(p) = explicit {
        return Some((PathBuf::from(p), "--profiles-file flag"));
    }
    // The one audited read of `DARKMUX_PROFILES`: #2632.
    #[cfg(any(test, feature = "test-support"))]
    darkmux_types::env_audit::audit_env_read("DARKMUX_PROFILES");
    if let Ok(p) = env::var("DARKMUX_PROFILES") {
        if !p.is_empty() {
            return Some((PathBuf::from(p), "DARKMUX_PROFILES env var"));
        }
    }
    default_locations().into_iter().find(|p| p.exists()).map(|p| (p, "default search"))
}

/// Whether or not it parses: a check inspects a file the loader refuses.
pub fn registry_path(explicit: Option<&str>) -> Option<PathBuf> {
    registry_source(explicit).map(|(path, _)| path)
}

fn load_from(path: PathBuf, source: &str, announce: bool) -> Result<LoadedRegistry> {
    if !path.exists() {
        bail!(
            "darkmux: registry not found at {} (specified via {}). \
             The file must exist when this override is used.",
            path.display(),
            source
        );
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("reading registry at {}", path.display()))?;
    let mut registry = parse_registry_lenient(&raw)
        .with_context(|| format!("parsing JSON at {}", path.display()))?;
    validate_registry(&mut registry, &path)?;
    // Why: #316. A value naming no usable engine is refused by every preflight.
    if let Ok(darkmux_types::default_engine::EngineChoice::Endpoint(id)) =
        darkmux_types::default_engine::current(&registry)
    {
        registry.apply_default_engine(&id);
    }
    if announce && !registry.quarantined.is_empty() {
        // One warning line per load; the per-entry detail is `darkmux doctor`'s.
        let listed = registry
            .quarantined
            .iter()
            .map(|q| format!("{} \"{}\" ({})", q.kind, q.name, q.error))
            .collect::<Vec<_>>()
            .join("; ");
        eprintln!(
            "darkmux: warning: {} registry entr{} quarantined at {} — {} — \
             other entries are unaffected; run `darkmux doctor` for details. (#1282)",
            registry.quarantined.len(),
            if registry.quarantined.len() == 1 { "y" } else { "ies" },
            path.display(),
            listed
        );
    }
    Ok(LoadedRegistry { registry, path })
}

/// Syntax fails the file; each broken entry is quarantined alone; a broken shell fails: #1282, #1269.
/// A retired `crews` map lands in `extras` and the unknown-key gate refuses it: #1426.
pub fn parse_registry_lenient(raw: &str) -> Result<ProfileRegistry> {
    let mut root: serde_json::Value = serde_json::from_str(raw)?;

    let mut quarantined: Vec<QuarantinedEntry> = Vec::new();
    let kind = QuarantinedEntryKind::Profile;
    if let Some(map) = root.get_mut("profiles").and_then(|v| v.as_object_mut()) {
        for (name, entry) in map.iter() {
            if let Some(e) = serde_json::from_value::<Profile>(entry.clone()).err() {
                quarantined.push(QuarantinedEntry {
                    kind,
                    name: name.clone(),
                    error: darkmux_types::user_files::load_error(&e),
                });
            }
        }
        for q in &quarantined {
            map.remove(&q.name);
        }
    }
    // `endpoints` entries are quarantined one at a time, and a non-object `endpoints` as a whole,
    // never a failed load: #2902.
    if let Some(obj) = root.as_object_mut() {
        if obj.get("endpoints").is_some_and(|v| !v.is_object()) {
            let raw = obj.remove("endpoints").unwrap_or_default();
            quarantined.push(QuarantinedEntry {
                kind: QuarantinedEntryKind::Endpoint,
                name: "endpoints".to_string(),
                error: format!(
                    "`endpoints` must be an object mapping each endpoint id to its definition \
                     (got {}); no endpoint from it is defined",
                    darkmux_types::user_files::json_type(&raw)
                ),
            });
        }
    }
    if let Some(map) = root.get_mut("endpoints").and_then(|v| v.as_object_mut()) {
        let bad: Vec<QuarantinedEntry> = map
            .iter()
            .filter_map(|(name, entry)| {
                serde_json::from_value::<darkmux_types::ModelEndpoint>(entry.clone()).err().map(|e| QuarantinedEntry {
                    kind: QuarantinedEntryKind::Endpoint,
                    name: name.clone(),
                    error: darkmux_types::user_files::load_error(&e),
                })
            })
            .collect();
        for q in &bad {
            map.remove(&q.name);
        }
        quarantined.extend(bad);
    }

    let mut registry: ProfileRegistry = serde_json::from_value(root)?;
    registry.quarantined = quarantined;
    // An undefined id stays unresolved (refused at use), never the managed default: #2902.
    registry.materialize_endpoints();
    Ok(registry)
}

fn validate_registry(reg: &mut ProfileRegistry, path: &Path) -> Result<()> {
    let mut to_quarantine = Vec::new();
    for (name, profile) in &reg.profiles {
        if let Some(err) = check_empty_models(name, profile, path).or_else(|| check_bad_default_model(name, profile, path)) {
            to_quarantine.push((name.clone(), err));
        }
    }
    for (name, error) in to_quarantine {
        reg.profiles.remove(&name);
        reg.quarantined.push(darkmux_types::QuarantinedEntry {
            name,
            kind: darkmux_types::QuarantinedEntryKind::Profile,
            error,
        });
    }
    // All-quarantined still loads, so doctor can show each error: #1282.
    if reg.profiles.is_empty() && reg.quarantined.is_empty() {
        bail!("{}: registry has no profiles", path.display());
    }
    // Why: #1426.
    Ok(())
}

/// Why: #3083.
fn check_empty_models(name: &str, profile: &Profile, path: &Path) -> Option<String> {
    profile.models.is_empty().then(|| {
        format!("{}: profile \"{}\" must have at least one model", path.display(), name)
    })
}

fn check_bad_default_model(name: &str, profile: &Profile, path: &Path) -> Option<String> {
    // Why: #3074.
    if let Some(default_id) = profile.default_model.as_deref() {
        if !profile.models.iter().any(|m| m.id == default_id) {
            return Some(format!(
                "{}: profile \"{}\" sets default_model \"{}\", which is not one of its models[]",
                path.display(),
                name,
                default_id
            ));
        }
    }
    None
}

pub fn get_profile<'a>(reg: &'a ProfileRegistry, name: &str) -> Result<&'a Profile> {
    reg.profiles.get(name).ok_or_else(|| {
        // The entry's own parse error, not "not found": #1282.
        if let Some(msg) = reg.quarantine_error_for(name) {
            return anyhow!(msg);
        }
        let available: Vec<&String> = reg.profiles.keys().collect();
        let listed = available
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow!(
            "darkmux: profile \"{}\" not found. Available: {}",
            name,
            if listed.is_empty() { "(none)" } else { &listed }
        )
    })
}

/// (#1475 packet 1/3) How a role's profile was resolved — a per-run launch
/// override, the machine's `role_profiles` map, or a fall-through to
/// `default_profile` (the fresh-user single-model floor). Lets a caller (and
/// `darkmux doctor`) tell an override from a deliberate map binding from the
/// default fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoleProfileSource {
    /// (#1475 packet 3) The role was bound by a profile the run itself names:
    /// a task's or step's `profile_name` (`review`'s `mod_seat_profile` input
    /// reaches its seat this way). Highest precedence, above the
    /// `role_profiles` map and `default_profile`. `mission launch` takes no
    /// `--param <role>=<profile>` override (an undeclared input is refused).
    Overridden,
    /// The role was bound to this profile by the `role_profiles` map.
    Mapped,
    /// The role was unmapped; it fell back to the registry's `default_profile`.
    DefaultFallback,
}

impl RoleProfileSource {
    pub fn label(self) -> &'static str {
        match self {
            RoleProfileSource::Overridden => "named by the task or step",
            RoleProfileSource::Mapped => "role_profiles map",
            RoleProfileSource::DefaultFallback => "default_profile fallback",
        }
    }
}

/// Precedence is decided by the caller; the resolver only reads which tier won: #1475.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleBinding {
    /// Highest precedence.
    Overridden(String),
    Mapped(String),
    /// Resolves through `default_profile`, the fresh-user floor.
    Unmapped,
}

/// Why: #1475.
#[derive(Debug)]
pub struct ResolvedRoleProfile<'a> {
    pub role_id: String,
    pub profile_name: String,
    pub profile: &'a Profile,
    pub source: RoleProfileSource,
}

/// Unmapped falls back to `default_profile` silently; a dangling mapping is a loud error (contract 7): #1475.
pub fn resolve_role_profile<'a>(
    role_id: &str,
    registry: &'a ProfileRegistry,
) -> Result<ResolvedRoleProfile<'a>> {
    // `Overridden` enters only through `resolve_role_profile_with` (the mission launch staffing gate).
    let binding = match darkmux_types::config_access::role_profile(role_id) {
        Some(p) => RoleBinding::Mapped(p),
        None => RoleBinding::Unmapped,
    };
    resolve_role_profile_with(role_id, &binding, registry)
}

/// One message for "no profile resolves", so every entry point names the same fix. `requested` (#1054);
/// `undefined_default` is a `default_profile` that names no profile (#3726).
pub fn no_profile_message(
    role_id: Option<&str>,
    requested: Option<&str>,
    undefined_default: Option<&str>,
    registry_path: Option<&std::path::Path>,
) -> String {
    let file = registry_path.map_or_else(|| "profiles.json".to_string(), |p| p.display().to_string());
    let for_role = role_id.map(|r| format!(" for role `{r}`")).unwrap_or_default();
    let asked = match (requested, role_id) {
        (Some(req), _) => format!("`--profile {req}` is not defined"),
        (None, Some(r)) => format!("no --profile, no `role_profiles.{r}` binding"),
        (None, None) => "no --profile".to_string(),
    };
    let (default, fix) = match undefined_default {
        Some(name) => (
            format!("default_profile `{name}` is not defined in {file}"),
            format!("Set `\"default_profile\"` in {file} to a profile defined there (`darkmux profile list`)"),
        ),
        None => (format!("no default_profile in {file}"), format!("Set `\"default_profile\": \"<name>\"` in {file}")),
    };
    let bind = role_id
        .map(|r| format!(", or bind the role: `darkmux config set role_profiles.{r} <profile>`"))
        .unwrap_or_default();
    format!("no profile resolves{for_role} ({asked}, and {default}). {fix}{bind}.")
}

/// The pure core, testable without the process-wide `config()`: #1475.
pub fn resolve_role_profile_with<'a>(
    role_id: &str,
    binding: &RoleBinding,
    registry: &'a ProfileRegistry,
) -> Result<ResolvedRoleProfile<'a>> {
    let (bound_name, source) = match binding {
        RoleBinding::Overridden(p) => (Some(p.as_str()), RoleProfileSource::Overridden),
        RoleBinding::Mapped(p) => (Some(p.as_str()), RoleProfileSource::Mapped),
        RoleBinding::Unmapped => (None, RoleProfileSource::DefaultFallback),
    };
    if let Some(profile_name) = bound_name {
        // Contract 7: a dangling binding is a clear error, never a silent default.
        let profile = registry.profiles.get(profile_name).ok_or_else(|| {
            if let Some(msg) = registry.quarantine_error_for(profile_name) {
                return anyhow!(msg);
            }
            let available: Vec<&str> = registry.profiles.keys().map(String::as_str).collect();
            let listed = if available.is_empty() { "(none)".to_string() } else { available.join(", ") };
            // The fix follows the tier: a run's profile where it is named, a map binding via `config set`.
            let (how, fix) = match source {
                RoleProfileSource::Overridden => (
                    "is staffed by the run with",
                    "check the profile the task or step names (its `profile_name`; `review`'s \
                     `mod_seat_profile` input sets one)"
                        .to_string(),
                ),
                _ => (
                    "is mapped to",
                    format!("`darkmux config set role_profiles.{role_id} <profile>`"),
                ),
            };
            anyhow!(
                "darkmux: role \"{role_id}\" {how} profile \"{profile_name}\", \
                 which is not in the profile registry. Available: {listed}. \
                 Fix the binding — {fix} — or verify with `darkmux doctor`. (#1475)"
            )
        })?;
        return Ok(ResolvedRoleProfile {
            role_id: role_id.to_string(),
            profile_name: profile_name.to_string(),
            profile,
            source,
        });
    }

    let default_name = registry
        .default_profile
        .as_deref()
        .ok_or_else(|| anyhow!("darkmux: {}", no_profile_message(Some(role_id), None, None, None)))?;
    // Through `get_profile`, so a dangling default fails with the standard message.
    let profile = get_profile(registry, default_name)?;
    Ok(ResolvedRoleProfile {
        role_id: role_id.to_string(),
        profile_name: default_name.to_string(),
        profile,
        source: RoleProfileSource::DefaultFallback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    /// Why: 4.0 dropped project-local discovery.
    #[serial_test::serial]
    #[test]
    fn a_cwd_darkmux_registry_is_never_a_candidate_or_the_loaded_registry() {
        let cwd = TempDir::new().unwrap();
        fs::create_dir_all(cwd.path().join(".darkmux")).unwrap();
        write(&cwd.path().join(".darkmux").join("profiles.json"), minimal_json());
        write(&cwd.path().join(".darkmux.json"), minimal_json());
        let root = TempDir::new().unwrap();
        write(&root.path().join("profiles.json"), minimal_json());
        let prev_cwd = env::current_dir().unwrap();
        env::set_current_dir(cwd.path()).unwrap();
        let prev_home = env::var("DARKMUX_HOME").ok();
        unsafe { env::set_var("DARKMUX_HOME", root.path()) };
        let locs = default_locations();
        let loaded = load_registry(None);
        unsafe {
            match prev_home {
                Some(v) => env::set_var("DARKMUX_HOME", v),
                None => env::remove_var("DARKMUX_HOME"),
            }
        }
        env::set_current_dir(prev_cwd).unwrap();
        let cwd_real = cwd.path().canonicalize().unwrap();
        assert!(
            !locs.iter().any(|p| p.starts_with(cwd.path()) || p.starts_with(&cwd_real)),
            "a cwd candidate is back in the registry search: {locs:?}"
        );
        assert_eq!(loaded.unwrap().path, root.path().join("profiles.json"));
    }

    /// Why: #2450.
    #[serial_test::serial]
    #[test]
    fn default_locations_lead_with_the_darkmux_root() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()); }
        let with_home = default_locations();
        unsafe { std::env::remove_var("DARKMUX_HOME"); }
        let without_home = default_locations();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(with_home.first(), Some(&tmp.path().join("profiles.json")));
        assert_eq!(
            without_home.first(),
            dirs::home_dir().map(|h| h.join(".darkmux").join("profiles.json")).as_ref(),
            "unset DARKMUX_HOME leads with ~/.darkmux, never a cwd candidate"
        );
    }

    fn write(path: &Path, contents: &str) {
        let mut f = fs::File::create(path).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
    }

    fn minimal_json() -> &'static str {
        r#"{
            "profiles": {
                "fast": {
                    "description": "tiny",
                    "models": [
                        {"id": "model-a", "n_ctx": 32000}
                    ]
                }
            },
            "default_profile": "fast"
        }"#
    }

    #[test]
    fn loads_explicit_path() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(&p, minimal_json());
        let loaded = load_registry(Some(p.to_str().unwrap())).unwrap();
        assert_eq!(loaded.path, p);
        assert!(loaded.registry.profiles.contains_key("fast"));
        assert_eq!(loaded.registry.default_profile.as_deref(), Some("fast"));
    }

    #[test]
    fn missing_path_errors_clearly() {
        let err = load_registry(Some("/no/such/path.json")).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("registry not found") || msg.contains("no profile registry"),
            "unexpected error: {msg}"
        );
        assert!(msg.contains("--profiles-file flag"), "should attribute the source: {msg}");
    }

    /// A typo must not fall through to the default chain.
    #[serial_test::serial]
    #[test]
    fn darkmux_config_env_var_fails_fast_on_missing() {
        unsafe { env::set_var("DARKMUX_PROFILES", "/tmp/darkmux-no-such-file.json") };
        let err = load_registry(None).unwrap_err();
        unsafe { env::remove_var("DARKMUX_PROFILES") };
        let msg = err.to_string();
        assert!(msg.contains("registry not found"), "got: {msg}");
        assert!(msg.contains("DARKMUX_PROFILES"), "should attribute the source: {msg}");
    }

    #[serial_test::serial]
    #[test]
    fn darkmux_config_env_var_honored_when_file_exists() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("env-profiles.json");
        write(&p, minimal_json());
        unsafe { env::set_var("DARKMUX_PROFILES", p.to_str().unwrap()) };
        let result = load_registry(None);
        unsafe { env::remove_var("DARKMUX_PROFILES") };
        let loaded = result.unwrap();
        assert_eq!(loaded.path, p);
    }

    #[serial_test::serial]
    #[test]
    fn darkmux_config_empty_falls_through() {
        let root = TempDir::new().unwrap();
        let p = root.path().join("profiles.json");
        write(&p, minimal_json());
        let prev_home = env::var("DARKMUX_HOME").ok();
        unsafe {
            env::set_var("DARKMUX_HOME", root.path());
            env::set_var("DARKMUX_PROFILES", "");
        }
        let result = load_registry(None);
        unsafe {
            env::remove_var("DARKMUX_PROFILES");
            match prev_home {
                Some(v) => env::set_var("DARKMUX_HOME", v),
                None => env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(result.unwrap().path, p);
    }

    #[test]
    fn a_profile_with_no_models_is_quarantined_not_fatal() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{
                    "valid":{"models":[{"id":"m","n_ctx":1000}]},
                    "empty":{"models":[]}
                },
                "default_profile":"valid"}"#,
        );
        let loaded = load_registry(Some(p.to_str().unwrap())).expect("one empty profile never fails the file");
        assert!(loaded.registry.profiles.contains_key("valid"));
        assert!(!loaded.registry.profiles.contains_key("empty"));
        let q = loaded.registry.quarantined.iter().find(|q| q.name == "empty").expect("quarantined");
        assert_eq!(q.kind, darkmux_types::QuarantinedEntryKind::Profile);
        assert!(q.error.contains("at least one model"), "error names the problem: {}", q.error);
    }

    #[test]
    fn validates_multiple_models_no_role_constraint() {
        // Why: #590.
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{"ok":{"models":[
                {"id":"a","n_ctx":1},
                {"id":"b","n_ctx":2}
            ]}}}"#,
        );
        let reg = load_registry(Some(p.to_str().unwrap())).unwrap().registry;
        let prof = reg.profiles.get("ok").unwrap();
        assert_eq!(prof.models.len(), 2);
        assert_eq!(prof.default_model_id(), Some("a"));
    }

    #[test]
    fn validates_default_model_must_name_a_real_model() {
        // Why: #3074.
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{"bad":{"default_model":"ghost","models":[
                {"id":"a","n_ctx":1}
            ]}}}"#,
        );
        let loaded = load_registry(Some(p.to_str().unwrap())).expect("quarantined, not fatal");
        assert!(!loaded.registry.profiles.contains_key("bad"));
        let q = loaded.registry.quarantined.iter().find(|q| q.name == "bad").expect("quarantined");
        assert!(q.error.contains("not one of its models"));
    }

    #[test]
    fn validates_empty_registry() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(&p, r#"{"profiles":{}}"#);
        let err = load_registry(Some(p.to_str().unwrap())).unwrap_err();
        assert!(err.to_string().contains("no profiles"));
    }

    #[test]
    fn rejects_invalid_json() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(&p, "this is not: valid: json: at all\n");
        let err = load_registry(Some(p.to_str().unwrap())).unwrap_err();
        assert!(err.to_string().contains("parsing JSON") || err.to_string().contains("JSON"));
    }

    // Per-entry quarantine at parse: #1282.

    #[test]
    fn quarantined_profile_keeps_siblings_healthy_and_names_the_field() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{
                    "fast":{"models":[{"id":"a","n_ctx":1000}]},
                    "broken":{"models":[{"n_ctx":32000}]}
                },
                "default_profile":"fast"}"#,
        );
        let loaded = load_registry(Some(p.to_str().unwrap())).unwrap();

        let fast = get_profile(&loaded.registry, "fast").unwrap();
        assert_eq!(fast.models.len(), 1);

        assert_eq!(loaded.registry.quarantined.len(), 1);
        let q = &loaded.registry.quarantined[0];
        assert_eq!(q.kind, darkmux_types::QuarantinedEntryKind::Profile);
        assert_eq!(q.name, "broken");
        assert!(q.error.contains("missing field `id`"), "got: {}", q.error);
        assert!(!loaded.registry.profiles.contains_key("broken"));

        let err = get_profile(&loaded.registry, "broken").unwrap_err().to_string();
        assert!(err.contains("quarantined"), "got: {err}");
        assert!(err.contains("missing field `id`"), "got: {err}");
        assert!(err.contains("darkmux doctor"), "got: {err}");
    }

    #[test]
    fn registry_whose_only_profile_is_quarantined_still_loads() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(&p, r#"{"profiles":{"broken":{"models":[{"n_ctx":1}]}}}"#);
        let loaded = load_registry(Some(p.to_str().unwrap())).unwrap();
        assert!(loaded.registry.profiles.is_empty());
        assert_eq!(loaded.registry.quarantined.len(), 1);
        assert_eq!(loaded.registry.quarantined[0].name, "broken");
    }

    /// Why: #1282.
    #[test]
    fn endpoint_profile_without_n_ctx_loads_and_round_trips() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{"azure-x":{"models":[
                    {"id":"gpt-4o","endpoint":"azure"}
                ]}},
                "endpoints":{"azure":{"url":"https://example.azure.com/openai"}}}"#,
        );
        let loaded = load_registry(Some(p.to_str().unwrap())).unwrap();
        assert!(loaded.registry.quarantined.is_empty());
        let prof = get_profile(&loaded.registry, "azure-x").unwrap();
        assert_eq!(prof.models[0].n_ctx, None);
        assert!(!prof.models[0].is_managed());

        let round = tmp.path().join("profiles-round.json");
        write(&round, &serde_json::to_string(&loaded.registry).unwrap());
        let reloaded = load_registry(Some(round.to_str().unwrap())).unwrap();
        let prof2 = get_profile(&reloaded.registry, "azure-x").unwrap();
        assert_eq!(prof2.models[0].n_ctx, None);
        assert!(!fs::read_to_string(&round).unwrap().contains("n_ctx"));
    }

    /// Why: 4.0 removed the bare-string form.
    #[test]
    fn a_bare_string_utility_fails_the_load_naming_the_object_form() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(&p, r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":1}]}},"internal":{"utility":"util-4b"}}"#);
        let err = format!("{:#}", load_registry(Some(p.to_str().unwrap())).unwrap_err());
        assert!(err.contains("bare string") && err.contains(r#""utility": { "id": "util-4b", "n_ctx": "#), "{err}");
        write(&p, r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":1}]}},"internal":{"utility":{"id":"util-4b","n_ctx":8000}}}"#);
        assert!(load_registry(Some(p.to_str().unwrap())).is_ok());
    }

    /// Why: #2902.
    #[test]
    fn loader_materializes_named_endpoints_and_keeps_a_dangling_id_unresolved() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{
                    "named":{"models":[{"id":"gpt-4o","endpoint":"azure"}]},
                    "dangling":{"models":[{"id":"gpt-4o","endpoint":"nope"}]}},
                "endpoints":{"azure":{"url":"https://example.azure.com/openai"}}}"#,
        );
        let loaded = load_registry(Some(p.to_str().unwrap())).unwrap();
        assert!(loaded.registry.quarantined.is_empty());
        let named = &get_profile(&loaded.registry, "named").unwrap().models[0];
        assert_eq!(
            named.endpoint.as_ref().unwrap().url.as_deref(),
            Some("https://example.azure.com/openai")
        );
        assert_eq!(named.endpoint_kind().unwrap(), darkmux_types::EndpointKind::Unmanaged);
        let dangling = &get_profile(&loaded.registry, "dangling").unwrap().models[0];
        assert!(dangling.endpoint_kind().unwrap_err().to_string().contains("nope"));
    }

    /// Why: #2902.
    #[test]
    fn a_bad_endpoints_entry_is_quarantined_alone() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{
                    "local":{"models":[{"id":"m","n_ctx":1000}]},
                    "on-bad":{"models":[{"id":"gpt","endpoint":"bad"}]},
                    "on-good":{"models":[{"id":"gpt","endpoint":"good"}]}},
                "endpoints":{
                    "bad":{"url":5},
                    "good":{"url":"https://h.example/v1"},
                    "newer":{"managed":"machine"},
                    "typo":{"url":"https://h.example/v1","dialect":"responses","limits":{"tokens_per_dispatch":"500k"}}},
                "default_profile":"local"}"#,
        );
        let loaded = load_registry(Some(p.to_str().unwrap())).expect("one bad endpoint never fails the file");
        let q: Vec<(String, String)> =
            loaded.registry.quarantined.iter().map(|q| (q.kind.to_string(), q.name.clone())).collect();
        assert_eq!(q, vec![("endpoint".to_string(), "bad".to_string())]);
        assert!(loaded.registry.endpoints.contains_key("newer") && loaded.registry.endpoints.contains_key("typo"));
        let on_bad = &get_profile(&loaded.registry, "on-bad").unwrap().models[0];
        assert!(on_bad.endpoint_kind().unwrap_err().to_string().contains("bad"));
        let on_good = &get_profile(&loaded.registry, "on-good").unwrap().models[0];
        assert!(on_good.endpoint_kind().is_ok());
        let issues: Vec<String> = loaded.registry.validate();
        assert!(
            issues.iter().any(|m| m.contains("\"bad\"") && m.contains("quarantined")),
            "the reference names the quarantine: {issues:?}"
        );
    }

    /// The reason reaches warnings and doctor, so it never quotes an entry (a URL's credentials).
    #[test]
    fn a_quarantine_reason_never_quotes_the_entry() {
        let secret = "https://user:hunter2@h.example/v1";
        for doc in [
            format!(r#"{{"profiles":{{"l":{{"models":[{{"id":"m","n_ctx":1}}]}}}},"endpoints":{{"azure":"{secret}"}}}}"#),
            format!(r#"{{"profiles":{{"l":{{"models":[{{"id":"m","n_ctx":1}}]}}}},"endpoints":"{secret}"}}"#),
            format!(r#"{{"profiles":{{"l":{{"models":[{{"id":"m","n_ctx":"{secret}"}}]}}}}}}"#),
            format!(r#"{{"profiles":{{"l":{{"models":[{{"id":"m","n_ctx":1}}]}}}},"endpoints":{{"e":{{"managed":"{secret}"}}}}}}"#),
        ] {
            let tmp = TempDir::new().unwrap();
            let p = tmp.path().join("profiles.json");
            write(&p, &doc);
            let loaded = load_registry(Some(p.to_str().unwrap())).unwrap();
            let reasons: Vec<&str> = loaded.registry.quarantined.iter().map(|q| q.error.as_str()).collect();
            assert!(!reasons.is_empty() || doc.contains("managed"), "{doc}: quarantined");
            for r in reasons {
                assert!(!r.contains("hunter2") && !r.contains("h.example"), "the value leaked: {r}");
            }
        }
    }

    #[test]
    fn a_bad_default_model_is_quarantined_not_fatal() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{
                    "valid":{"models":[{"id":"m","n_ctx":1000}]},
                    "bad-default":{"default_model":"missing","models":[{"id":"m","n_ctx":1000}]}
                },
                "default_profile":"valid"}"#,
        );
        let loaded = load_registry(Some(p.to_str().unwrap())).expect("one bad default_model never fails the file");
        assert!(loaded.registry.profiles.contains_key("valid"));
        assert!(!loaded.registry.profiles.contains_key("bad-default"));
        let q = loaded.registry.quarantined.iter().find(|q| q.name == "bad-default").expect("quarantined");
        assert_eq!(q.kind, darkmux_types::QuarantinedEntryKind::Profile);
        assert!(q.error.contains("default_model"), "error names the problem: {}", q.error);
        assert!(get_profile(&loaded.registry, "bad-default").is_err());
    }

    /// Why: #2902.
    #[test]
    fn a_non_object_endpoints_value_is_quarantined_not_fatal() {
        for bad in ["null", "[]", "\"todo\"", "5", "true"] {
            let tmp = TempDir::new().unwrap();
            let p = tmp.path().join("profiles.json");
            write(
                &p,
                &format!(r#"{{"profiles":{{"local":{{"models":[{{"id":"m","n_ctx":1000}}]}}}},"endpoints":{bad},"default_profile":"local"}}"#),
            );
            let loaded = load_registry(Some(p.to_str().unwrap()))
                .unwrap_or_else(|e| panic!("`endpoints: {bad}` must not fail the file: {e:#}"));
            assert!(loaded.registry.endpoints.is_empty(), "{bad}");
            assert!(get_profile(&loaded.registry, "local").is_ok(), "{bad}");
            let q = loaded.registry.quarantined.iter().find(|q| q.name == "endpoints").expect("quarantined");
            assert_eq!(q.kind, QuarantinedEntryKind::Endpoint, "{bad}");
            assert!(q.error.contains("object"), "{bad}: {}", q.error);
        }
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(&p, r#"{"profiles":{"h":{"models":[{"id":"gpt","endpoint":"x"}]}},"endpoints":[]}"#);
        let loaded = load_registry(Some(p.to_str().unwrap())).unwrap();
        let issues: Vec<String> = loaded.registry.validate();
        assert!(issues.iter().any(|m| m.contains("\"x\"") && m.contains("quarantined")), "{issues:?}");
    }

    /// Why: #1269.
    #[test]
    fn local_profile_without_n_ctx_loads_at_parse() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(&p, r#"{"profiles":{"ctxless":{"models":[{"id":"local-a"}]}}}"#);
        let loaded = load_registry(Some(p.to_str().unwrap())).unwrap();
        assert!(loaded.registry.quarantined.is_empty());
        let prof = get_profile(&loaded.registry, "ctxless").unwrap();
        assert_eq!(prof.models[0].n_ctx, None);
        let err = prof.models[0].require_n_ctx().unwrap_err().to_string();
        assert!(err.contains("local-a") && err.contains("n_ctx"), "got: {err}");
    }

    #[test]
    fn get_profile_finds() {
        let reg: ProfileRegistry = serde_json::from_str(minimal_json()).unwrap();
        let p = get_profile(&reg, "fast").unwrap();
        assert_eq!(p.models.len(), 1);
        // Why: #590.
        assert_eq!(p.default_model_id(), Some("model-a"));
    }

    #[test]
    fn get_profile_missing_lists_alternatives() {
        let reg: ProfileRegistry = serde_json::from_str(minimal_json()).unwrap();
        let err = get_profile(&reg, "nonexistent").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"));
        assert!(msg.contains("fast"));
    }

    #[test]
    fn get_profile_missing_with_empty_registry() {
        let reg = ProfileRegistry::default();
        let err = get_profile(&reg, "anything").unwrap_err();
        assert!(err.to_string().contains("(none)"));
    }

    // Role -> profile resolution: #1475.

    fn two_profile_reg() -> ProfileRegistry {
        serde_json::from_str(
            r#"{
                "profiles": {
                    "qwen35b": {"models": [{"id": "qwen3.5-35b", "n_ctx": 40000}]},
                    "qwen4b":  {"models": [{"id": "qwen3-4b", "n_ctx": 16000}]}
                },
                "default_profile": "qwen4b"
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn resolve_mapped_role_binds_to_its_profile() {
        let reg = two_profile_reg();
        let r = resolve_role_profile_with("judge", &RoleBinding::Mapped("qwen35b".into()), &reg).unwrap();
        assert_eq!(r.profile_name, "qwen35b");
        assert_eq!(r.profile.models[0].id, "qwen3.5-35b");
        assert_eq!(r.source, RoleProfileSource::Mapped);
        assert_eq!(r.role_id, "judge");
    }

    #[test]
    fn resolve_overridden_role_binds_and_records_overridden_source() {
        // Why: #1475.
        let reg = two_profile_reg();
        let r = resolve_role_profile_with("judge", &RoleBinding::Overridden("qwen35b".into()), &reg).unwrap();
        assert_eq!(r.profile_name, "qwen35b");
        assert_eq!(r.source, RoleProfileSource::Overridden);
    }

    #[test]
    fn resolve_overridden_to_nonexistent_profile_names_where_the_profile_was_named() {
        let reg = two_profile_reg();
        let err = resolve_role_profile_with("judge", &RoleBinding::Overridden("ghost35b".into()), &reg)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is staffed by the run with profile \"ghost35b\""), "names the tier: {err}");
        assert!(err.contains("`profile_name`"), "points at where it was named: {err}");
        assert!(!err.contains("--param"), "no launch takes a role override: {err}");
    }

    #[test]
    fn the_overridden_label_says_where_the_profile_was_named() {
        assert_eq!(RoleProfileSource::Overridden.label(), "named by the task or step");
        assert!(!RoleProfileSource::Overridden.label().contains("--param"));
    }

    #[test]
    fn resolve_unmapped_role_falls_back_to_default_profile() {
        let reg = two_profile_reg();
        let r = resolve_role_profile_with("probe-high", &RoleBinding::Unmapped, &reg).unwrap();
        assert_eq!(r.profile_name, "qwen4b", "unmapped → default_profile");
        assert_eq!(r.source, RoleProfileSource::DefaultFallback);
    }

    #[test]
    fn resolve_mapped_to_nonexistent_profile_is_a_loud_error() {
        let reg = two_profile_reg();
        let err = resolve_role_profile_with("judge", &RoleBinding::Mapped("ghost35b".into()), &reg)
            .unwrap_err()
            .to_string();
        assert!(err.contains("judge"), "names the role: {err}");
        assert!(err.contains("ghost35b"), "names the bad profile: {err}");
        assert!(err.contains("not in the profile registry"), "explains the failure: {err}");
        assert!(err.contains("darkmux config set role_profiles.judge"), "names the fix: {err}");
    }

    #[test]
    fn resolve_unmapped_with_no_default_profile_errors() {
        let reg: ProfileRegistry = serde_json::from_str(
            r#"{"profiles": {"qwen35b": {"models": [{"id": "m", "n_ctx": 40000}]}}}"#,
        )
        .unwrap();
        let err = resolve_role_profile_with("judge", &RoleBinding::Unmapped, &reg).unwrap_err().to_string();
        assert!(err.contains("no profile resolves for role `judge`"), "names the unbound role: {err}");
        assert!(err.contains("no default_profile"), "explains the missing floor: {err}");
        assert!(err.contains("darkmux config set role_profiles.judge"), "names the fix: {err}");
    }

    #[test]
    fn resolve_mapped_to_quarantined_profile_surfaces_quarantine_reason() {
        // Why: #1282.
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("profiles.json");
        write(
            &p,
            r#"{"profiles":{
                    "qwen4b":{"models":[{"id":"a","n_ctx":1000}]},
                    "broken":{"models":[{"n_ctx":32000}]}
                },
                "default_profile":"qwen4b"}"#,
        );
        let reg = load_registry(Some(p.to_str().unwrap())).unwrap().registry;
        let err = resolve_role_profile_with("judge", &RoleBinding::Mapped("broken".into()), &reg)
            .unwrap_err()
            .to_string();
        assert!(err.contains("quarantined"), "got: {err}");
        assert!(err.contains("darkmux doctor"), "points at doctor: {err}");
    }

    #[test]
    #[serial_test::serial]
    #[serial_test::serial]
    fn default_locations_does_not_include_env() {
        unsafe {
            std::env::set_var("DARKMUX_PROFILES", "/tmp/test-darkmux.json");
        }
        let locs = default_locations();
        unsafe {
            std::env::remove_var("DARKMUX_PROFILES");
        }
        assert!(
            !locs.iter().any(|p| p.to_str().unwrap().contains("test-darkmux.json")),
            "default_locations leaked DARKMUX_PROFILES into the fallback chain: {:?}",
            locs
        );
    }
}

