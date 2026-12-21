//! Load mission configs by id: user dir, then on-disk built-in template dirs, then binary-embedded, like
//! `darkmux_lab::workloads::load` (#1284). The on-disk tier is never cwd-sensitive (#2432).

use super::MissionConfig;
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Unlike workloads, a mission config has no filesystem-only fields, so every built-in embeds cleanly.
pub(crate) const EMBEDDED_MISSION_CONFIGS: &[(&str, &str)] = &[
    (
        "coder-phase",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/mission-configs/coder-phase.json"
        )),
    ),
    // (#1959) `crawl` is routed by config id before any document loads; embedded only so `mission config`
    // can list its inputs.
    (
        "crawl",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/mission-configs/crawl.json"
        )),
    ),
    (
        "review",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/mission-configs/review.json"
        )),
    ),
    // (#2918) `machine-status`, so radio's router can route "which models are loaded?"; no special case anywhere.
    (
        "machine-status",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/mission-configs/machine-status.json"
        )),
    ),
];

/// Test-only: golden tests enumerate the whole embedded set, so a newly added config cannot escape them.
/// Why: #1284.
#[cfg(test)]
pub(crate) fn embedded_all() -> &'static [(&'static str, &'static str)] {
    EMBEDDED_MISSION_CONFIGS
}

pub(crate) fn find_embedded(id: &str) -> Option<&'static str> {
    EMBEDDED_MISSION_CONFIGS
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, json)| *json)
}

/// Which tier won the search. Three variants (workloads have two) because `darkmux doctor` names the tier.
/// Why: #1284.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum MissionConfigSource {
    /// `<mission_configs_dir()>/<id>.json` — operator override.
    User,
    /// (#2432) The explicit `DARKMUX_TEMPLATES_DIR`/`config.dirs.templates` override or the home/system candidates;
    /// never the shell's cwd.
    OnDisk,
    /// Compiled into the binary (`EMBEDDED_MISSION_CONFIGS`) — always
    /// resolvable even from a bare `cargo install`, no source tree needed.
    Embedded,
}

impl MissionConfigSource {
    pub fn label(self) -> &'static str {
        match self {
            MissionConfigSource::User => "user",
            MissionConfigSource::OnDisk => "on-disk",
            MissionConfigSource::Embedded => "embedded",
        }
    }
}

impl std::fmt::Display for MissionConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone)]
pub struct LoadedMissionConfig {
    pub config: MissionConfig,
    pub manifest_path: PathBuf,
    pub source: MissionConfigSource,
}

/// (#2432) Never cwd-sensitive: a stale worktree's document with the same `schema_version` would win silently.
/// `DARKMUX_TEMPLATES_DIR=$PWD/templates/builtin` is the explicit way to run a checkout's templates.
fn builtin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for base in darkmux_types::config_access::templates_override_dirs() {
        dirs.push(base.join("mission-configs"));
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(
            home.join(".darkmux")
                .join("templates")
                .join("builtin")
                .join("mission-configs"),
        );
    }
    dirs.push(PathBuf::from(
        "/usr/local/share/darkmux/templates/builtin/mission-configs",
    ));
    dirs
}

pub(crate) fn on_disk_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![crate::loader::mission_configs_dir()];
    dirs.extend(builtin_dirs());
    dirs
}

fn find_in_dir(dir: &Path, id: &str) -> Option<PathBuf> {
    if !dir.exists() {
        return None;
    }
    let flat = dir.join(format!("{id}.json"));
    if flat.is_file() {
        return Some(flat);
    }
    None
}

fn parse(path: &Path, source: MissionConfigSource) -> Result<LoadedMissionConfig> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("reading mission config at {}", path.display()))?;
    let config: MissionConfig = serde_json::from_str(&raw)
        .with_context(|| format!("parsing mission config JSON at {}", path.display()))?;
    Ok(LoadedMissionConfig {
        config,
        manifest_path: path.to_path_buf(),
        source,
    })
}

fn parse_str(raw: &str, id: &str) -> Result<LoadedMissionConfig> {
    let config: MissionConfig = serde_json::from_str(raw)
        .with_context(|| format!("parsing embedded mission config \"{id}\""))?;
    Ok(LoadedMissionConfig {
        config,
        manifest_path: PathBuf::from(format!("<embedded>/{id}.json")),
        source: MissionConfigSource::Embedded,
    })
}

/// Never calls `MissionConfig::validate`: parsing and semantic validation stay separate (contract 7).
pub fn load(id: &str) -> Result<LoadedMissionConfig> {
    let user_dir = crate::loader::mission_configs_dir();
    if let Some(p) = find_in_dir(&user_dir, id) {
        return parse(&p, MissionConfigSource::User);
    }
    for d in builtin_dirs() {
        if let Some(p) = find_in_dir(&d, id) {
            return parse(&p, MissionConfigSource::OnDisk);
        }
    }
    if let Some(json) = find_embedded(id) {
        return parse_str(json, id);
    }
    let avail = list_ids();
    let listed = if avail.is_empty() {
        "(none)".to_string()
    } else {
        avail.join(", ")
    };
    let hint = darkmux_types::user_files::closest(id, avail.iter().map(String::as_str))
        .map(|c| format!("; the closest is `{c}`"))
        .unwrap_or_default();
    bail!("mission config \"{id}\" not found{hint}. Available: {listed}")
}

/// Does not report which tier resolves each id: a caller that needs it calls [`load`] per id.
pub fn list_ids() -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    for dir in on_disk_dirs() {
        if !dir.exists() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if path.is_file() && name.ends_with(".json") {
                set.insert(name.trim_end_matches(".json").to_string());
            }
        }
    }
    for (id, _) in EMBEDDED_MISSION_CONFIGS {
        set.insert((*id).to_string());
    }
    set.into_iter().collect()
}

/// (#1917) [`load`] reports only the winning tier, so `darkmux doctor` asks separately whether deleting the
/// user copy still resolves to something.
pub fn has_non_user_fallback(id: &str) -> bool {
    for d in builtin_dirs() {
        if find_in_dir(&d, id).is_some() {
            return true;
        }
    }
    find_embedded(id).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn doc_json(id: &str) -> String {
        format!(r#"{{"id":"{id}","name":"Test {id}"}}"#)
    }

    /// A sibling copy of `loader::tests::CrewDirGuard`, which is private to that module.
    struct CrewDirGuard {
        prev: Option<String>,
        _tmp: TempDir,
    }

    impl CrewDirGuard {
        fn new(tmp: TempDir) -> Self {
            let prev = std::env::var("DARKMUX_HOME").ok();
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
            Self { prev, _tmp: tmp }
        }

        fn path(&self) -> &Path {
            self._tmp.path()
        }
    }

    impl Drop for CrewDirGuard {
        fn drop(&mut self) {
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_HOME", v),
                    None => std::env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    struct NoBuiltinTemplatesGuard {
        prev: Option<String>,
    }

    impl NoBuiltinTemplatesGuard {
        fn new(empty_dir: &Path) -> Self {
            let prev = std::env::var("DARKMUX_TEMPLATES_DIR").ok();
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe { std::env::set_var("DARKMUX_TEMPLATES_DIR", empty_dir) };
            Self { prev }
        }
    }

    impl Drop for NoBuiltinTemplatesGuard {
        fn drop(&mut self) {
            // SAFETY: serialized via #[serial_test::serial] on every caller.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_TEMPLATES_DIR", v),
                    None => std::env::remove_var("DARKMUX_TEMPLATES_DIR"),
                }
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn loads_from_user_dir() {
        let tmp = TempDir::new().unwrap();
        let guard = CrewDirGuard::new(tmp);
        write(
            &guard.path().join("mission-configs/my-mission.json"),
            &doc_json("my-mission"),
        );
        let loaded = load("my-mission").unwrap();
        assert_eq!(loaded.config.id, "my-mission");
        assert_eq!(loaded.source, MissionConfigSource::User);
        assert_eq!(
            loaded.manifest_path,
            guard.path().join("mission-configs/my-mission.json")
        );
    }

    #[test]
    #[serial_test::serial]
    fn user_dir_takes_priority_over_on_disk_and_embedded() {
        let tmp = TempDir::new().unwrap();
        let guard = CrewDirGuard::new(tmp);
        write(&guard.path().join("mission-configs/review.json"), &doc_json("review"));
        let loaded = load("review").unwrap();
        assert_eq!(loaded.source, MissionConfigSource::User);
    }

    #[test]
    #[serial_test::serial]
    fn resolves_on_disk_when_present_and_no_user_override() {
        let user_tmp = TempDir::new().unwrap();
        let _crew_guard = CrewDirGuard::new(user_tmp); // empty user dir
        let templates_tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_TEMPLATES_DIR").ok();
        // SAFETY: serialized via #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_TEMPLATES_DIR", templates_tmp.path()) };
        write(
            &templates_tmp.path().join("mission-configs/on-disk-only.json"),
            &doc_json("on-disk-only"),
        );
        let loaded = load("on-disk-only").unwrap();
        // SAFETY: serialized via #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_TEMPLATES_DIR", v),
                None => std::env::remove_var("DARKMUX_TEMPLATES_DIR"),
            }
        }
        assert_eq!(loaded.source, MissionConfigSource::OnDisk);
        assert_eq!(loaded.config.id, "on-disk-only");
    }

    #[test]
    #[serial_test::serial]
    fn embedded_resolves_with_no_user_or_on_disk_copy() {
        let user_tmp = TempDir::new().unwrap();
        let _crew_guard = CrewDirGuard::new(user_tmp);
        let empty = TempDir::new().unwrap();
        let _templates_guard = NoBuiltinTemplatesGuard::new(empty.path());
        let loaded = load("review").expect("review should resolve from the embedded const");
        assert_eq!(loaded.source, MissionConfigSource::Embedded);
        assert_eq!(loaded.config.id, "review");
    }

    #[test]
    #[serial_test::serial]
    fn missing_mission_config_errors_with_listing() {
        let tmp = TempDir::new().unwrap();
        let _guard = CrewDirGuard::new(tmp);
        let err = load("does-not-exist").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"));
        assert!(msg.contains("review"), "embedded ids should be listed: {msg}");
    }

    #[test]
    #[serial_test::serial]
    fn a_misspelled_mission_config_id_names_the_closest() {
        let tmp = TempDir::new().unwrap();
        let _guard = CrewDirGuard::new(tmp);
        let msg = load("coder-phse").unwrap_err().to_string();
        assert!(msg.contains("not found; the closest is `coder-phase`"), "{msg}");
    }

    #[test]
    #[serial_test::serial]
    fn malformed_json_errors_with_path() {
        let tmp = TempDir::new().unwrap();
        let guard = CrewDirGuard::new(tmp);
        write(&guard.path().join("mission-configs/broken.json"), "{not: valid json");
        let err = load("broken").unwrap_err();
        assert!(err.to_string().contains("parsing mission config JSON"));
    }

    #[test]
    #[serial_test::serial]
    fn missing_required_id_field_errors_at_load() {
        let tmp = TempDir::new().unwrap();
        let guard = CrewDirGuard::new(tmp);
        write(&guard.path().join("mission-configs/no-id.json"), r#"{"name":"No Id"}"#);
        let err = load("no-id").unwrap_err();
        assert!(err.to_string().contains("parsing mission config JSON"));
    }

    #[test]
    #[serial_test::serial]
    fn list_ids_includes_embedded_builtins() {
        let tmp = TempDir::new().unwrap();
        let _guard = CrewDirGuard::new(tmp);
        let ids = list_ids();
        assert!(ids.contains(&"review".to_string()));
        assert!(ids.contains(&"coder-phase".to_string()));
    }

    #[test]
    #[serial_test::serial]
    fn list_ids_unions_user_dir_with_embedded() {
        let tmp = TempDir::new().unwrap();
        let guard = CrewDirGuard::new(tmp);
        write(&guard.path().join("mission-configs/custom.json"), &doc_json("custom"));
        let ids = list_ids();
        assert!(ids.contains(&"custom".to_string()));
        assert!(ids.contains(&"review".to_string()));
    }

    #[test]
    fn embedded_configs_parse_as_valid_json_strings() {
        for (id, _) in EMBEDDED_MISSION_CONFIGS {
            let loaded = parse_str(find_embedded(id).unwrap(), id)
                .unwrap_or_else(|e| panic!("embedded mission config \"{id}\" must parse: {e}"));
            assert_eq!(loaded.config.id, *id);
            assert_eq!(loaded.source, MissionConfigSource::Embedded);
        }
    }

    /// (#3074) A spliced placeholder is shell text that runs before any check sees it: values come from `env`.
    #[test]
    fn no_embedded_shell_command_splices_a_placeholder() {
        fn walk(value: &serde_json::Value, path: &str, found: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, child) in map {
                        let here = format!("{path}/{key}");
                        match child.as_str() {
                            Some(text) if key == "command" && text.contains("{{") => found.push(here),
                            _ => walk(child, &here, found),
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    for (i, child) in items.iter().enumerate() {
                        walk(child, &format!("{path}[{i}]"), found);
                    }
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        for (id, json) in EMBEDDED_MISSION_CONFIGS {
            let doc: serde_json::Value = serde_json::from_str(json).unwrap();
            walk(&doc, id, &mut found);
        }
        assert!(found.is_empty(), "a placeholder is spliced into a shell command at: {found:?}");
    }

    #[test]
    #[serial_test::serial]
    fn has_non_user_fallback_true_for_an_embedded_builtin() {
        let user_tmp = TempDir::new().unwrap();
        let _crew_guard = CrewDirGuard::new(user_tmp);
        let empty = TempDir::new().unwrap();
        let _templates_guard = NoBuiltinTemplatesGuard::new(empty.path());
        assert!(has_non_user_fallback("review"), "review is embedded — a fallback exists");
    }

    /// A synthetic id, so this cannot collide with a real `~/.darkmux/templates/...` tree.
    #[test]
    #[serial_test::serial]
    fn has_non_user_fallback_false_for_a_user_only_id() {
        let empty = TempDir::new().unwrap();
        let _templates_guard = NoBuiltinTemplatesGuard::new(empty.path());
        assert!(
            !has_non_user_fallback("definitely-fake-id-1917"),
            "a made-up id has no built-in counterpart — nothing to fall back to"
        );
    }

    /// Every caller must be `#[serial_test::serial]`: cwd is process-global.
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

    #[test]
    #[serial_test::serial]
    fn on_disk_tier_ignores_cwd_templates() {
        let user_tmp = TempDir::new().unwrap();
        let _crew_guard = CrewDirGuard::new(user_tmp);
        let no_override = TempDir::new().unwrap();
        let _templates_guard = NoBuiltinTemplatesGuard::new(no_override.path());

        let cwd_tmp = TempDir::new().unwrap();
        write(
            &cwd_tmp.path().join("templates/builtin/mission-configs/review.json"),
            r#"{"id":"review","name":"cwd should never win","schema_version":"1.0"}"#,
        );
        let _cwd_guard = CwdGuard::new(cwd_tmp.path());

        let loaded = load("review").expect("review must still resolve via the embedded tier");
        assert_eq!(
            loaded.source,
            MissionConfigSource::Embedded,
            "a document sitting in cwd's templates/ must not outrank the embedded built-in"
        );
        assert_ne!(
            loaded.config.name, "cwd should never win",
            "the cwd-local document's content must not win"
        );
    }

    #[test]
    #[serial_test::serial]
    fn on_disk_tier_does_not_resolve_a_cwd_only_id() {
        let user_tmp = TempDir::new().unwrap();
        let _crew_guard = CrewDirGuard::new(user_tmp);
        let no_override = TempDir::new().unwrap();
        let _templates_guard = NoBuiltinTemplatesGuard::new(no_override.path());

        let cwd_tmp = TempDir::new().unwrap();
        write(
            &cwd_tmp
                .path()
                .join("templates/builtin/mission-configs/cwd-only-2432.json"),
            &doc_json("cwd-only-2432"),
        );
        let _cwd_guard = CwdGuard::new(cwd_tmp.path());

        let err = load("cwd-only-2432").unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    /// (#2432) The only test that goes red if the embedded check is hoisted above the `builtin_dirs()` loop.
    #[test]
    #[serial_test::serial]
    fn on_disk_override_beats_embedded_for_a_known_id() {
        let user_tmp = TempDir::new().unwrap();
        let _crew_guard = CrewDirGuard::new(user_tmp); // empty user dir
        let templates_tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_TEMPLATES_DIR").ok();
        // SAFETY: serialized via #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_TEMPLATES_DIR", templates_tmp.path()) };
        write(
            &templates_tmp.path().join("mission-configs/review.json"),
            r#"{"id":"review","name":"on-disk override should win"}"#,
        );
        let loaded = load("review");
        // SAFETY: serialized via #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_TEMPLATES_DIR", v),
                None => std::env::remove_var("DARKMUX_TEMPLATES_DIR"),
            }
        }
        let loaded = loaded.expect("review must resolve via the on-disk override");
        assert_eq!(loaded.source, MissionConfigSource::OnDisk);
        assert_eq!(loaded.config.name, "on-disk override should win");
    }

    #[test]
    fn source_label_and_display_agree() {
        for src in [
            MissionConfigSource::User,
            MissionConfigSource::OnDisk,
            MissionConfigSource::Embedded,
        ] {
            assert_eq!(src.label(), src.to_string());
        }
    }
}
