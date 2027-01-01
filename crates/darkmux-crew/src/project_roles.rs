//! A project's own roles: `.darkmux/roles/<id>.json` and `.md`, read from one commit of the project's repository,
//! each extending a role of this machine's, which gives it every permission it has. Why: #4056.

use anyhow::{anyhow, bail, Result};
use darkmux_types::host_git::HostGit;
use darkmux_types::project_files::{read_committed, ROLES_DIR};
use std::path::Path;

use crate::types::Role;

/// The only keys a project role may set; its tools, family and limits are the role it extends.
const MANIFEST_KEYS: &[&str] = &["schema_version", "id", "description", "extends"];

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default)]
    schema_version: Option<String>,
    id: String,
    description: String,
    extends: String,
}

/// A project role as one run uses it: resolved over its base, with the bytes it was read from.
#[derive(Debug, Clone)]
pub struct ProjectRole {
    pub role: Role,
    pub project: String,
    pub commit: String,
    pub base: String,
    pub json: String,
    pub md: String,
}

impl ProjectRole {
    /// `<project>/<id>`: how a project role is shown, never an id on the wire.
    pub fn display_name(&self) -> String {
        display_name(&self.project, &self.role.id)
    }
}

pub fn display_name(project: &str, id: &str) -> String {
    format!("{project}/{id}")
}

/// The repository paths of role `id`'s two files.
pub fn role_paths(id: &str) -> [String; 2] {
    ["json", "md"].map(|ext| format!("{ROLES_DIR}/{id}.{ext}"))
}

/// Role `id`'s two files as committed in `commit`.
pub fn read_files(git: &HostGit, commit: &str, id: &str) -> Result<(String, String)> {
    check_id("a project role's id", id)?;
    let cap = darkmux_types::user_files::MAX_USER_FILE_BYTES;
    let [json_path, md_path] = role_paths(id);
    let read = |path: &str| {
        let bytes = read_committed(git, commit, path, cap).map_err(|e| anyhow!("project role `{id}`: {e}"))?;
        String::from_utf8(bytes).map_err(|_| anyhow!("project role `{id}`: {path} in commit {commit} is not UTF-8"))
    };
    Ok((read(&json_path)?, read(&md_path)?))
}

/// The role its base becomes: the base's palette, family and limits, the project's id, description and prompt.
/// A project's prompt runs only over a base with no tools, so repo text never drives edits or commands. Why: #4056.
fn check_base(base: &Role, shown: &str) -> Result<()> {
    if !crate::dispatch_internal::palette_has_no_tools(&base.tool_palette) {
        bail!(
            "project role `{shown}` extends `{}`, which has tools. A project role extends a role with no tools, \
             such as `advisor`",
            base.id
        );
    }
    Ok(())
}

/// The daemon's check before it admits a run: the base is on this machine and has no tools. Why: #4056.
pub fn check_base_here(project: &str, id: &str, base: &str) -> Result<()> {
    let roles = crate::loader::load_roles()?;
    let found = roles.iter().find(|r| r.id == base).ok_or_else(|| anyhow!("role {base} is not defined on this machine"))?;
    check_base(found, &display_name(project, id))
}

pub fn resolve(project: &str, commit: &str, json: String, md: String, id: &str, roles: &[Role]) -> Result<ProjectRole> {
    let manifest = manifest(&json, id)?;
    let Some(base) = roles.iter().find(|r| r.id == manifest.extends) else {
        bail!(
            "project role `{}` extends `{}`, which is not a role on this machine. A project role extends one of \
             darkmux's own roles or one in ~/.darkmux/roles",
            display_name(project, id),
            manifest.extends
        );
    };
    check_base(base, &display_name(project, id))?;
    let mut role = base.clone();
    role.id = manifest.id;
    role.description = manifest.description;
    role.prompt_path = None;
    Ok(ProjectRole { role, project: project.to_string(), commit: commit.to_string(), base: manifest.extends, json, md })
}

/// Read from `commit` of the repository at `workdir`, whose folder name is the project. Why: #4056.
pub fn load(workdir: &Path, commit: &str, id: &str) -> Result<ProjectRole> {
    let project = workdir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("{} names no project folder", workdir.display()))?;
    let (json, md) = read_files(&darkmux_types::project_files::project_git(workdir), commit, id)?;
    let roles = crate::loader::load_roles()?;
    resolve(project, commit, json, md, id, &roles)
}

/// The role `json` extends, once the manifest is checked, for a caller that resolves the base itself.
pub fn base_of(json: &str, id: &str) -> Result<String> {
    manifest(json, id).map(|m| m.extends)
}

fn manifest(json: &str, id: &str) -> Result<Manifest> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| anyhow!("project role `{id}`: {ROLES_DIR}/{id}.json is not JSON: {e}"))?;
    let Some(object) = value.as_object() else {
        bail!("project role `{id}`: {ROLES_DIR}/{id}.json is not a JSON object");
    };
    if let Some(key) = object.keys().find(|k| !MANIFEST_KEYS.contains(&k.as_str())) {
        bail!(
            "project role `{id}`: `{key}` is not a key a project role may set. It takes its tools, family and limits \
             from the role it `extends`; it may set only {}",
            MANIFEST_KEYS.join(", ")
        );
    }
    let manifest: Manifest = serde_json::from_value(value).map_err(|e| anyhow!("project role `{id}`: {e}"))?;
    let supported = darkmux_types::data_version::ROLE_SCHEMA_VERSION;
    if manifest.schema_version.as_deref().is_some_and(|v| v != supported) {
        bail!(
            "project role `{id}` declares schema_version {}, and this darkmux reads {supported}. Upgrade darkmux",
            manifest.schema_version.unwrap_or_default()
        );
    }
    if manifest.id != id {
        bail!("{ROLES_DIR}/{id}.json declares id `{}`: a project role's file is named for its id", manifest.id);
    }
    check_id("a project role's `extends`", &manifest.extends)?;
    Ok(manifest)
}

/// The identifier allowlist every role id on the wire is held to. Why: #3741.
fn check_id(label: &str, id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !ok {
        bail!("{label} `{id}` is not an identifier: 1 to 128 of a-z, 0-9, - and _");
    }
    // Why: #4056. Usage accounting files this id's calls as darkmux's own routing job.
    if id == crate::loader::RADIO_ROUTER_ROLE_ID {
        bail!("{label} `{id}` is the id darkmux keeps for its own radio routing; give the project's role another id");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Role {
        serde_json::from_value(serde_json::json!({
            "id": "analyst",
            "description": "base",
            "tool_palette": {"allow": [], "deny": ["read", "search", "write", "edit", "bash"]},
            "escalation_contract": "bail-with-explanation",
            "role_family": "specialist"
        }))
        .unwrap()
    }

    fn manifest_json(extra: &str) -> String {
        format!(r#"{{"schema_version": "1.0", "id": "market-analyst", "description": "Reads the market", "extends": "analyst"{extra}}}"#)
    }

    #[test]
    fn a_project_role_is_its_base_with_its_own_id_and_prompt() {
        let got = resolve("desk", "c0", manifest_json(""), "You read prices.".into(), "market-analyst", &[base()]).unwrap();
        assert_eq!(got.role.id, "market-analyst");
        assert_eq!(got.role.description, "Reads the market");
        assert_eq!((&got.role.tool_palette.allow, &got.role.tool_palette.deny), (&base().tool_palette.allow, &base().tool_palette.deny));
        assert_eq!(got.role.role_family.as_deref(), Some("specialist"));
        assert_eq!((got.base.as_str(), got.md.as_str()), ("analyst", "You read prices."));
        assert_eq!(got.display_name(), "desk/market-analyst");
    }

    #[test]
    fn a_permission_key_is_refused_naming_it() {
        for key in ["tool_palette", "role_family", "prompt_path", "bail_after_compactions", "output_schema"] {
            let json = manifest_json(&format!(r#", "{key}": null"#));
            let err = resolve("desk", "c0", json, String::new(), "market-analyst", &[base()]).unwrap_err().to_string();
            assert!(err.contains(&format!("`{key}`")) && err.contains("extends"), "{key}: {err}");
        }
    }

    #[test]
    fn a_project_role_may_share_a_machine_roles_id_but_not_darkmuxs_own_jobs() {
        let mut same = base();
        same.id = "market-analyst".into();
        let got = resolve("desk", "c0", manifest_json(""), String::new(), "market-analyst", &[base(), same]).unwrap();
        assert_eq!(got.display_name(), "desk/market-analyst", "namespaced by its project");
        let err = check_id("project role", crate::loader::RADIO_ROUTER_ROLE_ID).unwrap_err().to_string();
        assert!(err.contains("radio routing"), "{err}");
    }

    #[test]
    fn a_base_with_any_tool_is_refused() {
        for allow in [vec!["read"], vec!["create_finding"]] {
            let mut tooled = base();
            tooled.tool_palette.allow = allow.iter().map(|t| t.to_string()).collect();
            let err = resolve("desk", "c0", manifest_json(""), String::new(), "market-analyst", &[tooled]).unwrap_err().to_string();
            assert!(err.contains("which has tools") && err.contains("`advisor`"), "{allow:?}: {err}");
        }
        let mut open = base();
        open.tool_palette.deny.clear();
        assert!(resolve("desk", "c0", manifest_json(""), String::new(), "market-analyst", &[open]).is_err(), "two empty lists grant every tool");
    }

    #[test]
    fn a_base_that_is_not_on_this_machine_is_refused() {
        let json = manifest_json("").replace("\"analyst\"", "\"ghost\"");
        let err = resolve("desk", "c0", json, String::new(), "market-analyst", &[base()]).unwrap_err().to_string();
        assert!(err.contains("`ghost`") && err.contains("desk/market-analyst"), "{err}");
    }

    #[test]
    fn an_id_unlike_its_file_or_a_newer_schema_is_refused() {
        let other = manifest_json("").replace("\"market-analyst\"", "\"risk-watch\"");
        assert!(resolve("desk", "c0", other, String::new(), "market-analyst", &[base()]).is_err());
        let newer = manifest_json("").replace("\"1.0\"", "\"9.0\"");
        let err = resolve("desk", "c0", newer, String::new(), "market-analyst", &[base()]).unwrap_err().to_string();
        assert!(err.contains("Upgrade darkmux"), "{err}");
    }

    #[test]
    fn an_id_that_is_not_an_identifier_is_refused_before_any_read() {
        let git = HostGit::trusted(std::env::temp_dir());
        for id in ["../x", "a/b", "A", ""] {
            assert!(read_files(&git, &"0".repeat(40), id).unwrap_err().to_string().contains("not an identifier"), "{id}");
        }
    }
}
