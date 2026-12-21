//! (#1959) Workspace spec, a generic mission input: named sources at a ref materialized read-only, filtered by
//! `include`/`exclude` globs, with named edges. The crawl planner does not consume `Materialized` yet.

pub mod glob;
mod materialize;

pub use materialize::{
    materialize, tree_head, MaterializeOptions, Materialized, MaterializedSource, SkippedFile, WorkspaceLock,
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub use darkmux_types::data_version::WORKSPACE_SPEC_SCHEMA_VERSION;

/// Used only when a spec names no `exclude`; a spec's own `exclude` (even `[]`) replaces it, no union.
pub const DEFAULT_EXCLUDE: &[&str] = &[
    "**/.git/**",
    "**/node_modules/**",
    "**/target/**",
    "**/dist/**",
    "**/build/**",
    "**/.venv/**",
    "**/__pycache__/**",
    "**/.next/**",
    "**/vendor/**",
];

/// Exactly one of a git clone URL or a local clone path, at a ref (default `main`).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SourceSpec {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

impl SourceSpec {
    pub fn resolved_ref(&self) -> &str {
        self.git_ref.as_deref().unwrap_or("main")
    }

    /// Validation guarantees exactly one of `git`/`path` is set by the time this is called.
    pub fn origin(&self) -> Option<&str> {
        self.git.as_deref().or(self.path.as_deref())
    }
}

/// Permissive about which scheme: it only tells a URL from a path.
fn has_url_scheme(s: &str) -> bool {
    match s.find("://") {
        Some(idx) if idx > 0 => {
            s[..idx].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        }
        _ => false,
    }
}

/// git's scp-like shorthand (`[user@]host:path`): needs an `@` or `.` before the first colon, so a relative path
/// never matches. POSIX only, so no drive-letter case.
fn has_scp_like_host(s: &str) -> bool {
    let Some(colon) = s.find(':') else { return false };
    if s[colon..].starts_with("://") {
        return false; // already a URL — `has_url_scheme` owns that case
    }
    let host = &s[..colon];
    !host.is_empty() && (host.contains('@') || host.contains('.'))
}

/// A local path that would resolve against darkmux's ambient cwd. Applies to `git` and `path` alike, since
/// [`SourceSpec::origin`] prefers `git` and it accepts a local path. Why: #2577, #2612.
pub(crate) fn origin_is_relative_local(origin: &str) -> bool {
    !has_url_scheme(origin) && !has_scp_like_host(origin) && !Path::new(origin).is_absolute()
}

/// A dependency edge the workspace declares: `consumer` imports `package`
/// from `library`, both named sources in the same spec.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EdgeSpec {
    pub consumer: String,
    pub library: String,
    pub package: String,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// A generic mission input. `rules` is the one crawl-shaped field: a default rule binding the crawl launcher
/// reads when `--param rules=` is absent.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkspaceSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    /// Defaults to the spec file's stem (`acme.json` -> `"acme"`)
    /// when absent — see [`WorkspaceSpec::load`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `~`-expanded; defaults to `<darkmux root>/workspaces/<name>`. An explicit `root:` is an unvalidated operator
    /// override, never derived from remote input; only the default arm is contained. Why: #2455.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub sources: Vec<SourceSpec>,
    /// `None` (no key) takes the default in [`WorkspaceSpec::effective_include`]; `Some(vec![])` matches nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
    /// Same `None`-vs-`Some(vec![])` distinction as `include` — see
    /// [`WorkspaceSpec::effective_exclude`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,
    #[serde(default)]
    pub edges: Vec<EdgeSpec>,
    /// Optional default rule-id binding — see the struct doc. Not
    /// interpreted by this module.
    #[serde(default)]
    pub rules: Vec<String>,
    /// Forward-compat overflow — unknown top-level keys land here and
    /// re-serialize flat (a newer spec read by an older binary).
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

impl WorkspaceSpec {
    /// Validated at load, so a malformed spec fails here rather than partway through `materialize`.
    pub fn load(path: &Path) -> Result<(Self, Vec<String>)> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading workspace spec {}", path.display()))?;
        // An unknown key is refused here, where the launch consumes the spec (`darkmux_types::user_files`).
        if let Some(problem) = darkmux_types::user_files::check_text::<WorkspaceSpec>(
            darkmux_types::user_files::UserFileKind::WorkspaceSpec,
            path,
            &text,
            &darkmux_types::user_files::no_retired,
        ) {
            bail!("{problem}");
        }
        let mut spec: WorkspaceSpec = serde_json::from_str(&text)
            .with_context(|| format!("parsing workspace spec {}", path.display()))?;
        if spec.name.as_deref().map(str::trim).unwrap_or("").is_empty() {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("workspace")
                .to_string();
            spec.name = Some(stem);
        }
        // Why: #2577, #2612. A relative local origin (`path` or `git`) is absolutized against the spec file's own
        // directory; a leading `~` is left alone so it reaches `resolve_one`'s named refusal.
        let spec_dir = path.canonicalize().ok().and_then(|p| p.parent().map(Path::to_path_buf));
        if let Some(spec_dir) = spec_dir {
            for source in &mut spec.sources {
                if let Some(p) = &source.path {
                    if origin_is_relative_local(p) && !p.starts_with('~') {
                        source.path = Some(spec_dir.join(Path::new(p)).to_string_lossy().into_owned());
                    }
                }
                if let Some(g) = &source.git {
                    if origin_is_relative_local(g) && !g.starts_with('~') {
                        source.git = Some(spec_dir.join(Path::new(g)).to_string_lossy().into_owned());
                    }
                }
            }
        }
        let warnings = spec.validate()?;
        Ok((spec, warnings))
    }

    /// Always set after [`WorkspaceSpec::load`]; a spec built directly falls back to `"workspace"`.
    pub fn effective_name(&self) -> &str {
        self.name.as_deref().unwrap_or("workspace")
    }

    /// Only an absent key takes `["**/*"]`; an explicit `"include": []` matches nothing.
    pub fn effective_include(&self) -> Vec<String> {
        match &self.include {
            Some(v) => v.clone(),
            None => vec!["**/*".to_string()],
        }
    }

    /// Only an absent key takes [`DEFAULT_EXCLUDE`]; an explicit `"exclude": []` is an override.
    pub fn effective_exclude(&self) -> Vec<String> {
        match &self.exclude {
            Some(v) => v.clone(),
            None => DEFAULT_EXCLUDE.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Returns non-fatal warnings (an older `schema_version` major) on success.
    pub fn validate(&self) -> Result<Vec<String>> {
        let mut warnings = Vec::new();
        let name = self.effective_name().to_string();

        // (#2455) The ergonomic half: refuses a bad name naming the operator's config. The load-bearing containment
        // is in `resolved_root()`, since a spec built as a literal never reaches `validate()`.
        if !valid_source_id(&name) {
            // Why: #2455. `load()` substitutes the file stem for a missing `name`, so the remedy names both origins.
            bail!(
                "workspace spec '{name}': the workspace name is invalid — it becomes a single \
                 path component under `<darkmux root>/workspaces/`, so it must match \
                 ^[A-Za-z0-9][A-Za-z0-9._-]*$ (start with a letter or digit; then letters, \
                 digits, `.`, `_` or `-` only — no `/`, no spaces, no leading dot). Fix it in \
                 one of three ways: set a valid `\"name\"` in the spec; or, if the spec sets no \
                 `name` at all, rename the spec FILE (the name defaults to its stem); or set an \
                 explicit `root:` to place this workspace at a path of your choosing"
            );
        }

        if let Some(sv) = &self.schema_version {
            if let (Some(got), Some(want)) =
                (schema_major(sv), schema_major(WORKSPACE_SPEC_SCHEMA_VERSION))
            {
                if got != want {
                    warnings.push(format!(
                        "workspace spec '{name}': schema_version '{sv}' is an older major version than this binary's spec schema ('{WORKSPACE_SPEC_SCHEMA_VERSION}'): fields may not resolve as expected"
                    ));
                }
            }
        }

        let mut seen = std::collections::BTreeSet::new();
        let mut seen_lower: std::collections::BTreeMap<String, &str> = std::collections::BTreeMap::new();
        for s in &self.sources {
            if !valid_source_id(&s.id) {
                bail!(
                    "workspace spec '{name}': source id '{}' is invalid — ids must match \
                     ^[A-Za-z0-9][A-Za-z0-9._-]*$ and must not be '.' or '..'",
                    s.id
                );
            }
            if !seen.insert(s.id.as_str()) {
                bail!("workspace spec '{name}': duplicate source id '{}'", s.id);
            }
            let lower = s.id.to_lowercase();
            if let Some(prev) = seen_lower.get(lower.as_str()) {
                bail!(
                    "workspace spec '{name}': source ids '{}' and '{}' collide case-insensitively \
                     (APFS treats these as the same path)",
                    prev,
                    s.id
                );
            }
            seen_lower.insert(lower, s.id.as_str());
            match (&s.git, &s.path) {
                (None, None) => bail!(
                    "workspace spec '{name}': source '{}' names neither `git` nor `path`",
                    s.id
                ),
                (Some(_), Some(_)) => bail!(
                    "workspace spec '{name}': source '{}' names BOTH `git` and `path` — exactly one is required",
                    s.id
                ),
                _ => {}
            }
        }
        for e in &self.edges {
            if !seen.contains(e.consumer.as_str()) {
                bail!(
                    "workspace spec '{name}': edge names unknown consumer source '{}'",
                    e.consumer
                );
            }
            if !seen.contains(e.library.as_str()) {
                bail!(
                    "workspace spec '{name}': edge names unknown library source '{}'",
                    e.library
                );
            }
        }
        Ok(warnings)
    }

    /// (#2455) The default arm is contained here, at the join, since a literal spec skips `validate()`. Only the
    /// single-component test, not the charset: `owner/.github` must still work. Explicit `root:` is not contained.
    pub fn resolved_root(&self) -> Result<PathBuf> {
        if let Some(r) = &self.root {
            if !r.trim().is_empty() {
                return Ok(expand_tilde(r));
            }
        }
        let name = self.effective_name();
        if !single_path_component(name) {
            bail!(
                "workspace '{name}': the workspace name must be a single non-escaping path \
                 component — it is joined onto `<darkmux root>/workspaces/`, and `Path::join` \
                 REPLACES the whole accumulated path when the joined value is absolute (and \
                 never strips a `..` segment) — rename the workspace, or set an explicit \
                 `root:` if you meant to place it somewhere specific"
            );
        }
        Ok(darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser)
            .root
            .join("workspaces")
            .join(name))
    }
}

/// One component that cannot escape the root: no absolute, `..`, `.`, separator or empty name. No `canonicalize`,
/// since `<darkmux root>/workspaces/` may not exist yet.
fn single_path_component(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(std::path::Component::Normal(_))) && components.next().is_none()
}

/// No path-traversal or hidden-file component, so it is safe to join onto a filesystem root.
fn valid_source_id(id: &str) -> bool {
    if id == "." || id == ".." {
        return false;
    }
    let mut chars = id.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn schema_major(v: &str) -> Option<&str> {
    v.split('.').next().filter(|s| !s.is_empty())
}

fn expand_tilde(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix('~') {
        if rest.is_empty() {
            if let Some(home) = dirs::home_dir() {
                return home;
            }
        } else if let Some(rest) = rest.strip_prefix('/') {
            if let Some(home) = dirs::home_dir() {
                return home.join(rest);
            }
        }
    }
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(dir: &TempDir, name: &str, contents: &str) -> PathBuf {
        let p = dir.path().join(name);
        fs::write(&p, contents).unwrap();
        p
    }

    fn minimal_spec_json() -> serde_json::Value {
        serde_json::json!({
            "schema_version": "1.0",
            "name": "example",
            "sources": [
                {"id": "lib", "git": "git@github.com:org/lib.git", "ref": "main"},
                {"id": "app", "path": "/some/local/clone", "ref": "main"}
            ],
            "edges": [{"consumer": "app", "library": "lib", "package": "@org/lib"}]
        })
    }

    #[test]
    fn loads_valid_spec() {
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &minimal_spec_json().to_string());
        let (s, _) = WorkspaceSpec::load(&path).unwrap();
        assert_eq!(s.name.as_deref(), Some("example"));
        assert_eq!(s.sources.len(), 2);
        assert_eq!(s.edges.len(), 1);
    }

    #[test]
    fn name_defaults_to_file_stem_when_absent() {
        let mut json = minimal_spec_json();
        json.as_object_mut().unwrap().remove("name");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "acme.json", &json.to_string());
        let (s, _) = WorkspaceSpec::load(&path).unwrap();
        assert_eq!(s.name.as_deref(), Some("acme"));
    }

    #[test]
    fn duplicate_source_id_rejected() {
        let mut json = minimal_spec_json();
        json["sources"][1]["id"] = serde_json::json!("lib");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        assert!(err.to_string().contains("duplicate source id"), "{err}");
    }

    #[test]
    fn source_with_neither_git_nor_path_rejected() {
        let mut json = minimal_spec_json();
        json["sources"][0].as_object_mut().unwrap().remove("git");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        assert!(err.to_string().contains("names neither"), "{err}");
    }

    #[test]
    fn source_with_both_git_and_path_rejected() {
        let mut json = minimal_spec_json();
        json["sources"][0]["path"] = serde_json::json!("/x");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        assert!(err.to_string().contains("names BOTH"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn load_absolutizes_a_relative_path_source_against_the_spec_files_own_directory() {
        let spec_dir = TempDir::new().unwrap();
        std::fs::create_dir(spec_dir.path().join("sibling-repo")).unwrap();
        let mut json = minimal_spec_json();
        json["sources"][1]["path"] = serde_json::json!("sibling-repo");
        let spec_path = write(&spec_dir, "workspace.json", &json.to_string());

        // An ambient cwd that does not contain `sibling-repo`, so a fallback to cwd would fail the join below.
        let elsewhere = TempDir::new().unwrap();
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(elsewhere.path()).unwrap();
        let result = WorkspaceSpec::load(&spec_path);
        std::env::set_current_dir(&prev).unwrap();

        let (spec, _) = result.unwrap();
        let app = spec.sources.iter().find(|s| s.id == "app").unwrap();
        let resolved = PathBuf::from(app.path.as_deref().unwrap());
        assert!(resolved.is_absolute(), "{resolved:?}");
        assert_eq!(
            resolved.canonicalize().unwrap(),
            spec_dir.path().join("sibling-repo").canonicalize().unwrap(),
            "a relative `path:` must resolve against the SPEC FILE's own directory, not the \
             ambient cwd it happened to load from"
        );
    }

    #[test]
    fn edge_with_unknown_source_rejected() {
        let mut json = minimal_spec_json();
        json["edges"][0]["consumer"] = serde_json::json!("ghost");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        assert!(err.to_string().contains("unknown consumer source"), "{err}");
    }

    #[test]
    fn source_id_with_path_traversal_shape_is_rejected() {
        let mut json = minimal_spec_json();
        json["sources"][0]["id"] = serde_json::json!("../../victim");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("../../victim"), "{msg}");
        assert!(msg.contains("invalid"), "{msg}");
    }

    #[test]
    fn source_ids_differing_only_by_case_are_rejected_together() {
        let mut json = minimal_spec_json();
        json["sources"][0]["id"] = serde_json::json!("app");
        json["sources"][1]["id"] = serde_json::json!("App");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("app"), "{msg}");
        assert!(msg.contains("App"), "{msg}");
        assert!(msg.contains("case-insensitively"), "{msg}");
    }

    #[test]
    fn resolved_root_expands_tilde() {
        let mut json = minimal_spec_json();
        json["root"] = serde_json::json!("~/somewhere/workspace-x");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let (s, _) = WorkspaceSpec::load(&path).unwrap();
        let root = s.resolved_root().unwrap();
        assert!(!root.to_string_lossy().starts_with('~'), "{root:?}");
        assert!(root.ends_with("somewhere/workspace-x"), "{root:?}");
    }

    #[test]
    #[serial_test::serial]
    fn resolved_root_defaults_under_darkmux_root_workspaces() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let json = minimal_spec_json();
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let (s, _) = WorkspaceSpec::load(&path).unwrap();
        let root = s.resolved_root().unwrap();
        unsafe {
            match &prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(root, tmp.path().join("workspaces").join("example"));
    }

    #[test]
    fn an_unknown_key_is_refused_naming_the_closest() {
        let probes: [(&str, &str, &str); 3] = [
            ("/", "future_field", ""),
            ("/sources/0", "reff", "sources[0].ref"),
            ("/", "sourcs", "sources"),
        ];
        for (pointer, key, closest) in probes {
            let mut json = minimal_spec_json();
            let at = if pointer == "/" { &mut json } else { json.pointer_mut(pointer).unwrap() };
            at.as_object_mut().unwrap().insert(key.into(), serde_json::json!(1));
            let dir = TempDir::new().unwrap();
            let path = write(&dir, "workspace.json", &json.to_string());
            let err = WorkspaceSpec::load(&path).unwrap_err().to_string();
            assert!(err.contains(&path.display().to_string()), "names the file: {err}");
            let full = if pointer == "/" { key.to_string() } else { format!("sources[0].{key}") };
            assert!(err.contains(&format!("unknown key `{full}`: did you mean `")), "{err}");
            if !closest.is_empty() {
                assert!(err.contains(&format!("did you mean `{closest}`?")), "{err}");
            }
        }
    }

    #[test]
    fn an_older_schema_major_warns_not_fails() {
        let mut json = minimal_spec_json();
        json["schema_version"] = serde_json::json!("0.9");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let (s, warnings) = WorkspaceSpec::load(&path).unwrap();
        assert_eq!(s.name.as_deref(), Some("example"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("0.9"), "{warnings:?}");
    }

    #[test]
    fn a_newer_schema_is_refused_by_the_gate() {
        let mut json = minimal_spec_json();
        json["schema_version"] = serde_json::json!("2.0");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux") && err.contains("Upgrade darkmux."), "{err}");
    }

    #[test]
    fn schema_version_matching_major_is_silent() {
        let json = minimal_spec_json(); // schema_version: "1.0"
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let (_, warnings) = WorkspaceSpec::load(&path).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }


    #[test]
    fn effective_include_defaults_to_everything_when_absent() {
        let spec: WorkspaceSpec = serde_json::from_value(minimal_spec_json()).unwrap();
        assert_eq!(spec.effective_include(), vec!["**/*".to_string()]);
    }

    #[test]
    fn effective_exclude_defaults_to_noise_dirs_when_absent() {
        let spec: WorkspaceSpec = serde_json::from_value(minimal_spec_json()).unwrap();
        let ex = spec.effective_exclude();
        assert!(ex.iter().any(|p| p.contains("node_modules")), "{ex:?}");
        assert!(ex.iter().any(|p| p.contains(".git")), "{ex:?}");
    }

    #[test]
    fn an_explicit_empty_exclude_array_overrides_the_default_wholesale() {
        let mut json = minimal_spec_json();
        json["exclude"] = serde_json::json!([]);
        let spec: WorkspaceSpec = serde_json::from_value(json).unwrap();
        assert!(spec.effective_exclude().is_empty());
    }


    #[test]
    fn absolute_name_is_rejected() {
        let mut json = minimal_spec_json();
        json["name"] = serde_json::json!("/tmp/anywhere");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/tmp/anywhere"), "{msg}");
        assert!(msg.contains("name"), "{msg}");
    }

    #[test]
    fn dotdot_name_is_rejected() {
        let mut json = minimal_spec_json();
        json["name"] = serde_json::json!("..");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        assert!(err.to_string().contains("name"), "{err}");
    }

    #[test]
    fn nested_dotdot_name_that_only_escapes_after_joining_is_rejected() {
        let mut json = minimal_spec_json();
        json["name"] = serde_json::json!("../../../../etc/passwd");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("../../../../etc/passwd"), "{msg}");
        assert!(msg.contains("name"), "{msg}");
    }

    #[test]
    fn bare_separator_name_is_rejected() {
        let mut json = minimal_spec_json();
        json["name"] = serde_json::json!("a/b");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let err = WorkspaceSpec::load(&path).unwrap_err();
        assert!(err.to_string().contains("name"), "{err}");
    }

    #[test]
    #[serial_test::serial]
    fn ordinary_name_still_resolves_exactly_where_it_did_before() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let mut json = minimal_spec_json();
        json["name"] = serde_json::json!("perfectly-ordinary_name.v2");
        let dir = TempDir::new().unwrap();
        let path = write(&dir, "workspace.json", &json.to_string());
        let loaded = WorkspaceSpec::load(&path);
        let root = loaded.as_ref().ok().map(|(s, _)| s.resolved_root().unwrap());
        unsafe {
            match &prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        loaded.unwrap();
        assert_eq!(
            root.unwrap(),
            tmp.path().join("workspaces").join("perfectly-ordinary_name.v2")
        );
    }

    /// Through `validate()` directly: `load()` substitutes the file stem for a blank `name`, so `""` never reaches it.
    #[test]
    fn validate_refuses_the_whole_bad_name_charset() {
        let cases: &[(&str, &str)] = &[
            ("", "empty"),
            ("   ", "whitespace only"),
            (".", "bare current-dir"),
            ("..", "bare parent-dir"),
            ("...", "leading dot"),
            (".hidden", "leading dot (hidden file)"),
            ("-flag", "leading hyphen (reads as a CLI flag downstream)"),
            ("_scratch", "leading underscore"),
            ("a/b", "embedded separator"),
            ("a\\b", "embedded backslash"),
            ("/abs", "absolute"),
            ("../escape", "traversal"),
            ("a/../../b", "traversal that only escapes after joining"),
            ("q1 corpus", "embedded space"),
            ("caf\u{e9}", "non-ASCII"),
            ("nam\u{435}", "Cyrillic homoglyph that renders as ASCII"),
            ("a\u{2044}b", "FRACTION SLASH — renders like a separator"),
            ("a\nb", "embedded newline"),
            ("a\0b", "embedded NUL"),
        ];
        for (name, why) in cases {
            let mut json = minimal_spec_json();
            json["name"] = serde_json::json!(name);
            let spec: WorkspaceSpec = serde_json::from_value(json).unwrap();
            let err = spec
                .validate()
                .err()
                .unwrap_or_else(|| panic!("name {name:?} ({why}) must be refused"));
            assert!(
                err.to_string().contains("the workspace name is invalid"),
                "name {name:?} ({why}) was refused for the WRONG reason: {err}"
            );
        }
    }

    #[test]
    fn a_blank_name_becomes_the_file_stem_before_validate_sees_it() {
        let mut json = minimal_spec_json();
        json["name"] = serde_json::json!("   ");
        let dir = TempDir::new().unwrap();

        let ok = write(&dir, "perfectly-fine.json", &json.to_string());
        let (spec, _) = WorkspaceSpec::load(&ok).unwrap();
        assert_eq!(spec.effective_name(), "perfectly-fine");

        let bad = write(&dir, "q1 corpus.json", &json.to_string());
        let err = WorkspaceSpec::load(&bad).unwrap_err().to_string();
        assert!(err.contains("q1 corpus"), "{err}");
        assert!(
            err.contains("rename the spec FILE"),
            "the remedy must cover the file-stem origin, since no `name` was written: {err}"
        );
    }

    #[test]
    fn validate_still_accepts_realistic_names() {
        for name in ["a", "9", "acme", "q1-corpus", "crawl_v2.1-final", "darkmux-self", "Repo.Name"] {
            let mut json = minimal_spec_json();
            json["name"] = serde_json::json!(name);
            let dir = TempDir::new().unwrap();
            let path = write(&dir, "workspace.json", &json.to_string());
            WorkspaceSpec::load(&path).unwrap_or_else(|e| panic!("name {name:?} must load: {e}"));
        }
    }

    #[test]
    fn resolved_root_refuses_every_name_that_could_escape_the_join() {
        for name in [
            "",
            "   /..",
            ".",
            "..",
            "a/b",
            "a//b",
            "/abs",
            "/",
            "../escape",
            "a/../../b",
            "./a",
        ] {
            let spec = WorkspaceSpec {
                schema_version: None,
                name: Some(name.to_string()),
                root: None,
                sources: Vec::new(),
                include: None,
                exclude: None,
                edges: Vec::new(),
                rules: Vec::new(),
                extras: BTreeMap::new(),
            };
            let err = spec
                .resolved_root()
                .err()
                .unwrap_or_else(|| panic!("name {name:?} must be refused at the join"));
            assert!(
                err.to_string().contains("single non-escaping path component"),
                "name {name:?} refused for the wrong reason: {err}"
            );
        }
    }

    /// A trailing separator is not an escape: `Path::components()` normalizes it away. The load-time charset still
    /// rejects it.
    #[test]
    #[serial_test::serial]
    fn a_trailing_separator_is_normalized_away_not_an_escape() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let spec = WorkspaceSpec {
            schema_version: None,
            name: Some("a/".to_string()),
            root: None,
            sources: Vec::new(),
            include: None,
            exclude: None,
            edges: Vec::new(),
            rules: Vec::new(),
            extras: BTreeMap::new(),
        };
        let root = spec.resolved_root();
        unsafe {
            match &prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(root.unwrap(), tmp.path().join("workspaces").join("a"));
        assert!(!valid_source_id("a/"), "the load-time charset still refuses it");
    }

    #[test]
    #[serial_test::serial]
    fn resolved_root_accepts_a_structurally_safe_name_the_charset_would_reject() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let spec = WorkspaceSpec {
            schema_version: None,
            name: Some(".github".to_string()),
            root: None,
            sources: Vec::new(),
            include: None,
            exclude: None,
            edges: Vec::new(),
            rules: Vec::new(),
            extras: BTreeMap::new(),
        };
        let root = spec.resolved_root();
        unsafe {
            match &prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(root.unwrap(), tmp.path().join("workspaces").join(".github"));
        // Fails loudly if someone later "unifies" the two guards.
        assert!(!valid_source_id(".github"));
    }

    #[test]
    fn resolved_root_leaves_an_explicit_root_override_alone() {
        let spec = WorkspaceSpec {
            schema_version: None,
            name: Some("..".to_string()),
            root: Some("/some/operator/chosen/place".to_string()),
            sources: Vec::new(),
            include: None,
            exclude: None,
            edges: Vec::new(),
            rules: Vec::new(),
            extras: BTreeMap::new(),
        };
        assert_eq!(spec.resolved_root().unwrap(), PathBuf::from("/some/operator/chosen/place"));
    }

}
