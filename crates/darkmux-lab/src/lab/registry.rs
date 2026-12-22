//! Name to path, plus a hash to detect drift; everything else stays in the fixture's `.fixture.json`. Why: #489.

use crate::lab::fixture::FixtureManifest;
use crate::lab::paths::DarkmuxPaths;
use crate::lab::sandbox_hash::hash_sandbox_dir;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Callers resolve `paths` at the home tier, so a fixture is visible from every directory. Why: #2613.
pub(crate) fn default_registry_path(paths: &DarkmuxPaths) -> PathBuf {
    paths.root.join("lab-registry.json")
}

/// (#2613) A registry left in the current directory is never read, moved or deleted, only named, so its fixtures do
/// not look lost. `None` when it is the one consulted.
pub(crate) fn orphaned_project_local_registry(consulted: &Path) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let candidate = cwd.join(".darkmux").join("lab-registry.json");
    if !candidate.exists() {
        return None;
    }
    let candidate_canon = candidate.canonicalize().unwrap_or_else(|_| candidate.clone());
    let consulted_canon = consulted.canonicalize().unwrap_or_else(|_| consulted.to_path_buf());
    if candidate_canon == consulted_canon {
        return None;
    }
    Some(candidate)
}

pub(crate) fn orphan_signpost_line(orphan: &Path) -> String {
    format!(
        "Note: {} also exists (in this directory's own `.darkmux/`) but is never consulted — \
         the fixture registry always resolves to the home tier now. It was left on disk \
         untouched; inspect it directly (`cat {}`) and re-register any fixtures you still \
         want from the home tier: `dm lab fixture register <path-to-fixture>`.",
        orphan.display(),
        orphan.display()
    )
}

/// (#3157) What a console panel withholds from a viewer on another machine.
pub fn fixture_locations() -> Vec<String> {
    let reg_path = default_registry_path(&crate::lab::paths::resolve(crate::lab::paths::ResolveScope::ForceUser));
    let mut out: Vec<String> = LabRegistry::load(&reg_path)
        .map(|r| r.fixtures.values().map(|f| f.path.display().to_string()).collect())
        .unwrap_or_default();
    out.extend(orphaned_project_local_registry(&reg_path).map(|p| p.display().to_string()));
    out.push(reg_path.display().to_string());
    out
}

/// (#496) A sidecar, because locking the registry itself would create an empty file where there was none.
fn registry_lock_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RegisteredFixture {
    pub path: PathBuf,
    pub content_hash: String,
    /// ISO 8601 UTC.
    pub hashed_at: String,
    /// As registered, so a later change on disk shows as drift (#489).
    pub manifest_version: String,
    #[serde(default)]
    pub satisfies: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct LabRegistry {
    #[serde(default)]
    pub fixtures: BTreeMap<String, RegisteredFixture>,
}

impl LabRegistry {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        let doc: serde_json::Value = serde_json::from_str(&raw).with_context(|| {
            format!("parsing {} as lab registry: the file is not valid JSON", path.display())
        })?;
        // (#3035) Refused, so a registry from a newer darkmux is never rewritten.
        let known = darkmux_types::data_version::LAB_REGISTRY_SCHEMA_VERSION;
        if let Some(v) = darkmux_types::data_version::newer(&doc, known) {
            anyhow::bail!("{}: {}", path.display(), darkmux_types::data_version::newer_refusal("lab registry", &v, known));
        }
        let reg: LabRegistry = serde_json::from_value(doc).with_context(|| {
            format!(
                "parsing {} as lab registry — the file appears corrupt. \
                 New writes are atomic (#543), so this is most likely a legacy \
                 torn write or a bad hand-edit. Back it up and remove it to rebuild \
                 from `scripts/lab-init.sh` (+ re-`darkmux lab fixture register` any custom fixtures).",
                path.display()
            )
        })?;
        Ok(reg)
    }

    /// (#496) Load, change and save under one exclusive lock; an `Err` from `f` saves nothing. Off unix there is no
    /// cross-process lock.
    #[cfg(unix)]
    pub(crate) fn with_locked<F, T>(path: &Path, f: F) -> Result<T>
    where
        F: FnOnce(&mut LabRegistry) -> Result<T>,
    {
        let lock_path = registry_lock_path(path);
        darkmux_types::flock::with_locked_file(&lock_path, |_lock_file| {
            let mut registry = Self::load(path)?;
            let out = f(&mut registry)?;
            registry.save(path)?;
            Ok(out)
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn with_locked<F, T>(path: &Path, f: F) -> Result<T>
    where
        F: FnOnce(&mut LabRegistry) -> Result<T>,
    {
        let mut registry = Self::load(path)?;
        let out = f(&mut registry)?;
        registry.save(path)?;
        Ok(out)
    }

    /// Not safe across processes by itself: mutating verbs use [`Self::with_locked`] (#496).
    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
        }
        let mut doc = serde_json::to_value(self).context("serializing lab registry")?;
        darkmux_types::data_version::stamp(&mut doc, darkmux_types::data_version::LAB_REGISTRY_SCHEMA_VERSION);
        let json = serde_json::to_string_pretty(&doc).context("serializing lab registry")?;

        // Temp file plus rename, so an unlocked reader never sees a torn file (#543). The counter keeps two threads off
        // one temp name (#898).
        use std::sync::atomic::{AtomicU64, Ordering};
        static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
        let tmp = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            SAVE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&tmp, json)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| {
            // Best effort: the rename error is the one to report.
            let _ = std::fs::remove_file(&tmp);
            format!("atomically replacing {}", path.display())
        })?;
        Ok(())
    }

    /// In memory only: the caller saves. Returns the resolved key, since two entries can share content.
    pub(crate) fn register(
        &mut self,
        fixture_dir: &Path,
        name_override: Option<String>,
        force: bool,
    ) -> Result<(String, &RegisteredFixture)> {
        let manifest = FixtureManifest::load_from_dir(fixture_dir)
            .with_context(|| format!("loading manifest from {}", fixture_dir.display()))?;
        let name = name_override.unwrap_or_else(|| manifest.name.clone());

        if !force && self.fixtures.contains_key(&name) {
            return Err(anyhow!(
                "fixture `{}` already registered; pass --force to replace",
                name
            ));
        }

        let abs_path = fixture_dir
            .canonicalize()
            .with_context(|| format!("canonicalizing {}", fixture_dir.display()))?;
        let content_hash = hash_sandbox_dir(&abs_path)
            .with_context(|| format!("hashing {}", abs_path.display()))?;
        let hashed_at = darkmux_flow::ts_utc_now();

        let entry = RegisteredFixture {
            path: abs_path,
            content_hash,
            hashed_at,
            manifest_version: manifest.version,
            satisfies: manifest.satisfies,
        };
        self.fixtures.insert(name.clone(), entry);
        Ok((
            name.clone(),
            self.fixtures.get(&name).expect("just inserted"),
        ))
    }

    /// In memory only: the caller saves. The fixture's directory stays untouched.
    pub(crate) fn unregister(&mut self, name: &str) -> Result<RegisteredFixture> {
        self.fixtures
            .remove(name)
            .ok_or_else(|| anyhow!("fixture `{}` not registered", name))
    }

    pub fn get(&self, name: &str) -> Option<&RegisteredFixture> {
        self.fixtures.get(name)
    }

    /// Exact string match; `resolve_source_sandbox` refuses version ranges first (#490, #496). The first match by
    /// name wins.
    pub(crate) fn find_satisfying(&self, requirement: &str) -> Option<(&String, &RegisteredFixture)> {
        self.fixtures
            .iter()
            .find(|(_, f)| f.satisfies.as_deref() == Some(requirement))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_fixture(dir: &Path, name: &str, satisfies: Option<&str>) {
        let manifest = if let Some(s) = satisfies {
            format!(r#"{{"name": "{}", "satisfies": "{}"}}"#, name, s)
        } else {
            format!(r#"{{"name": "{}"}}"#, name)
        };
        std::fs::write(dir.join(".fixture.json"), manifest).unwrap();
        std::fs::write(dir.join("placeholder.txt"), name).unwrap();
    }

    #[test]
    fn empty_registry_loads_from_missing_file() {
        let tmp = TempDir::new().unwrap();
        let reg_path = tmp.path().join("nonexistent.json");
        let reg = LabRegistry::load(&reg_path).unwrap();
        assert!(reg.fixtures.is_empty());
    }

    /// Why: #3035.
    #[test]
    fn the_registry_is_stamped_and_a_newer_one_is_refused() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("registry.json");
        LabRegistry::default().save(&path).unwrap();
        let mut doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["schema_version"], darkmux_types::data_version::LAB_REGISTRY_SCHEMA_VERSION);
        doc["schema_version"] = serde_json::json!("999.0");
        std::fs::write(&path, doc.to_string()).unwrap();
        let err = LabRegistry::load(&path).unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux (lab registry `999.0`") && err.contains("Upgrade darkmux."), "{err}");
    }

    #[test]
    fn save_then_load_roundtrips() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", Some("tiny-python-suite@1.0"));

        let reg_path = tmp.path().join("registry.json");
        let mut reg = LabRegistry::default();
        reg.register(&fixture_dir, None, false).unwrap();
        reg.save(&reg_path).unwrap();

        let loaded = LabRegistry::load(&reg_path).unwrap();
        assert!(loaded.fixtures.contains_key("demo"));
        assert_eq!(
            loaded.fixtures["demo"].satisfies.as_deref(),
            Some("tiny-python-suite@1.0")
        );
    }

    #[test]
    fn register_computes_hash_at_register_time() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", None);

        let mut reg = LabRegistry::default();
        let (name, entry) = reg.register(&fixture_dir, None, false).unwrap();
        assert_eq!(name, "demo");
        assert!(entry.content_hash.starts_with("blake3:"));
        assert!(!entry.hashed_at.is_empty());
    }

    #[test]
    fn register_returns_resolved_name_with_override() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "from-manifest", None);
        let mut reg = LabRegistry::default();
        let (name, _) = reg
            .register(&fixture_dir, Some("override-name".to_string()), false)
            .unwrap();
        assert_eq!(name, "override-name");
    }

    #[test]
    fn register_rejects_duplicate_without_force() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", None);

        let mut reg = LabRegistry::default();
        reg.register(&fixture_dir, None, false).unwrap();
        let err = reg.register(&fixture_dir, None, false).unwrap_err();
        assert!(err.to_string().contains("already registered"), "got: {err}");
    }

    #[test]
    fn register_replaces_with_force() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", None);

        let mut reg = LabRegistry::default();
        reg.register(&fixture_dir, None, false).unwrap();
        let first_hash = reg.fixtures["demo"].content_hash.clone();
        std::fs::write(fixture_dir.join("new.txt"), "added").unwrap();
        reg.register(&fixture_dir, None, true).unwrap();
        let second_hash = reg.fixtures["demo"].content_hash.clone();
        assert_ne!(first_hash, second_hash);
    }

    #[test]
    fn name_override_uses_supplied_name() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", None);

        let mut reg = LabRegistry::default();
        reg.register(&fixture_dir, Some("custom-name".to_string()), false)
            .unwrap();
        assert!(reg.fixtures.contains_key("custom-name"));
        assert!(!reg.fixtures.contains_key("demo"));
    }

    #[test]
    fn unregister_removes_entry_but_not_dir() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", None);

        let mut reg = LabRegistry::default();
        reg.register(&fixture_dir, None, false).unwrap();
        let removed = reg.unregister("demo").unwrap();
        assert!(!reg.fixtures.contains_key("demo"));
        assert!(removed.path.exists());
        assert!(removed.path.join(".fixture.json").exists());
    }

    #[test]
    fn unregister_missing_name_errors() {
        let mut reg = LabRegistry::default();
        let err = reg.unregister("never-registered").unwrap_err();
        assert!(err.to_string().contains("not registered"), "got: {err}");
    }

    #[test]
    fn find_satisfying_matches_first_in_sorted_order() {
        let tmp = TempDir::new().unwrap();
        let mut reg = LabRegistry::default();
        for name in &["zeta", "alpha", "middle"] {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            write_fixture(&dir, name, Some("tiny-python-suite@1.0"));
            reg.register(&dir, None, false).unwrap();
        }
        let (matched, _) = reg.find_satisfying("tiny-python-suite@1.0").unwrap();
        assert_eq!(matched, "alpha");
    }

    #[test]
    fn find_satisfying_returns_none_when_no_match() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", Some("known@1.0"));
        let mut reg = LabRegistry::default();
        reg.register(&fixture_dir, None, false).unwrap();
        assert!(reg.find_satisfying("other@1.0").is_none());
    }

    #[test]
    fn save_creates_parent_dir() {
        let tmp = TempDir::new().unwrap();
        let reg_path = tmp.path().join("nested/deep/registry.json");
        let reg = LabRegistry::default();
        reg.save(&reg_path).unwrap();
        assert!(reg_path.exists());
    }

    /// Why: #543.
    #[test]
    fn save_atomic_overwrite_leaves_registry_intact_and_no_temp() {
        let tmp = TempDir::new().unwrap();
        let reg_path = tmp.path().join("lab-registry.json");

        // The overwrite is where a truncating write could tear the file.
        LabRegistry::default().save(&reg_path).unwrap();
        let fixture_dir = tmp.path().join("fix");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "f1", None);
        let mut reg = LabRegistry::load(&reg_path).unwrap();
        reg.register(&fixture_dir, None, false).unwrap();
        reg.save(&reg_path).unwrap();

        let reloaded = LabRegistry::load(&reg_path).unwrap();
        assert!(reloaded.get("f1").is_some(), "registry survived overwrite");

        let leftover: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains("json.tmp.")
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "save() left a temp file behind: {leftover:?}"
        );
    }

    /// Why: #898.
    #[test]
    fn save_concurrent_writers_to_same_path_dont_collide() {
        let dir = TempDir::new().unwrap();
        let reg_path = std::sync::Arc::new(dir.path().join("lab-registry.json"));
        for _ in 0..8 {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let p = std::sync::Arc::clone(&reg_path);
                    std::thread::spawn(move || LabRegistry::default().save(&p))
                })
                .collect();
            for h in handles {
                h.join().unwrap().expect("each concurrent save succeeds");
            }
            LabRegistry::load(&reg_path).expect("registry parseable after concurrent saves");
            let leftover: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains("json.tmp."))
                .collect();
            assert!(leftover.is_empty(), "orphan temp after concurrent saves: {leftover:?}");
        }
    }

    /// Why: #496.
    #[test]
    fn with_locked_persists_mutation() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", None);
        let reg_path = tmp.path().join("registry.json");

        let name = LabRegistry::with_locked(&reg_path, |reg| {
            let (name, _) = reg.register(&fixture_dir, None, false)?;
            Ok(name)
        })
        .unwrap();
        assert_eq!(name, "demo");

        let loaded = LabRegistry::load(&reg_path).unwrap();
        assert!(loaded.fixtures.contains_key("demo"));
        assert!(registry_lock_path(&reg_path).exists());
    }

    /// Why: #496.
    #[test]
    fn with_locked_does_not_save_on_closure_error() {
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "demo", None);
        let reg_path = tmp.path().join("registry.json");

        LabRegistry::with_locked(&reg_path, |reg| {
            reg.register(&fixture_dir, None, false).map(|_| ())
        })
        .unwrap();
        let err = LabRegistry::with_locked(&reg_path, |reg| {
            reg.register(&fixture_dir, None, false).map(|_| ())
        })
        .unwrap_err();
        assert!(err.to_string().contains("already registered"), "got: {err}");

        let loaded = LabRegistry::load(&reg_path).unwrap();
        assert_eq!(loaded.fixtures.len(), 1);
    }

    /// Why: #496.
    #[cfg(unix)]
    #[test]
    fn with_locked_concurrent_register_keeps_every_entry() {
        const N: usize = 12;
        let tmp = TempDir::new().unwrap();
        let fixture_dir = tmp.path().join("fx");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        write_fixture(&fixture_dir, "shared", None);
        let reg_path = tmp.path().join("registry.json");

        let mut handles = Vec::with_capacity(N);
        for i in 0..N {
            let reg_path = reg_path.clone();
            let fixture_dir = fixture_dir.clone();
            handles.push(std::thread::spawn(move || {
                LabRegistry::with_locked(&reg_path, |reg| {
                    reg.register(&fixture_dir, Some(format!("fix-{i:02}")), false)
                        .map(|_| ())
                })
                .expect("locked register");
            }));
        }
        for h in handles {
            h.join().expect("join register thread");
        }

        let loaded = LabRegistry::load(&reg_path).unwrap();
        let missing: Vec<String> = (0..N)
            .map(|i| format!("fix-{i:02}"))
            .filter(|k| !loaded.fixtures.contains_key(k))
            .collect();
        assert!(
            missing.is_empty(),
            "concurrent register lost entries: {missing:?}; have {} of {N}",
            loaded.fixtures.len()
        );
    }
}
