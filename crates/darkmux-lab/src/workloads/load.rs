//! Search order: registered evals, user dir, on-disk templates, embedded. No tier reads the shell's cwd.
//! Why: #3361, #2553, #2590.

use crate::workloads::types::{EvalDocument, LoadedWorkload, WorkloadManifest, WorkloadSource};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const EMBEDDED_WORKLOADS: &[(&str, &str)] = &[
    (
        "quick-q",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/workloads/quick-q.json")),
    ),
    (
        "crawl-error-discard",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/workloads/crawl-error-discard.json")),
    ),
    // No eval workload is embedded: each one loads from its registered fixture. Why: #3361.
    (
        "quick-coding",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/workloads/quick-coding.json")),
    ),
    (
        "medium-coding",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/workloads/medium-coding.json")),
    ),
    // Its provider generates the sandbox, so it needs no seed directory. Why: #1196.
    (
        "tool-bench",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/workloads/tool-bench.json")),
    ),
    // Must stay embedded: the quickstart names it by id, and a brew install has no source tree. Why: #1530.
    (
        "demo-quickstart",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/workloads/demo-quickstart.json"
        )),
    ),
];

fn find_embedded(id: &str) -> Option<&'static str> {
    EMBEDDED_WORKLOADS
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, json)| *json)
}

/// Never the shell's cwd: a stale worktree's document would parse cleanly and win unseen. The explicit
/// templates override comes first. Why: #2553.
fn builtin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for base in darkmux_types::config_access::templates_override_dirs() {
        dirs.push(base.join("workloads"));
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".darkmux").join("templates").join("builtin").join("workloads"));
    }
    dirs.push(PathBuf::from("/usr/local/share/darkmux/templates/builtin/workloads"));
    dirs
}

/// A registered fixture that defines workloads. Why: #3361.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EvalHome {
    pub name: String,
    pub fixture_dir: PathBuf,
    /// Relative to `fixture_dir`.
    pub eval_dir: String,
    /// This eval's workloads must require exactly this.
    pub satisfies: String,
}

impl EvalHome {
    pub(crate) fn workloads_dir(&self) -> PathBuf {
        self.fixture_dir.join(&self.eval_dir).join("workloads")
    }

    /// `id` is one plain name and no part of the path is a symlink, so a checkout cannot point a workload
    /// outside itself. Why: #3953.
    pub(crate) fn document(&self, id: &str) -> Option<PathBuf> {
        if !crate::lab::fixture::is_plain_name(id) {
            return None;
        }
        let doc = find_in_dir(&self.workloads_dir(), id)?;
        no_symlink_between(&self.fixture_dir, &doc).then_some(doc)
    }
}

fn no_symlink_between(base: &Path, path: &Path) -> bool {
    let Ok(below) = path.strip_prefix(base) else { return false };
    let mut here = base.to_path_buf();
    below.components().all(|c| {
        here.push(c);
        fs::symlink_metadata(&here).is_ok_and(|m| !m.file_type().is_symlink())
    })
}

/// An unreadable registry or manifest defines nothing here; `darkmux lab doctor` reports it. Why: #3361.
pub(crate) fn eval_homes() -> Vec<EvalHome> {
    let reg_path = crate::lab::registry::default_registry_path(&darkmux_types::paths::resolve(
        darkmux_types::paths::ResolveScope::ForceUser,
    ));
    let Ok(registry) = crate::lab::registry::LabRegistry::load(&reg_path) else { return Vec::new() };
    registry
        .fixtures
        .iter()
        .filter_map(|(name, f)| Some(EvalHome { name: name.clone(), ..eval_home_at(&f.path)? }))
        .collect()
}

/// The eval checked out at `dir`, registered or not, named by its manifest.
pub(crate) fn eval_home_at(dir: &Path) -> Option<EvalHome> {
    let manifest = crate::lab::fixture::FixtureManifest::load_from_dir(dir).ok()?;
    Some(EvalHome {
        name: manifest.name,
        fixture_dir: dir.to_path_buf(),
        eval_dir: manifest.eval_dir?,
        satisfies: manifest.satisfies?,
    })
}

pub(crate) fn eval_home_of(loaded: &LoadedWorkload) -> Option<EvalHome> {
    if loaded.source != WorkloadSource::Eval {
        return None;
    }
    eval_homes().into_iter().find(|h| loaded.base_dir.starts_with(h.workloads_dir()))
}

/// An error when several evals define `id`, or when its document binds another fixture. Why: #3361.
pub(crate) fn load_from_evals(id: &str, homes: &[EvalHome]) -> Result<Option<LoadedWorkload>> {
    let defined: Vec<(&EvalHome, PathBuf)> = homes.iter().filter_map(|h| Some((h, h.document(id)?))).collect();
    let (home, doc) = match defined.as_slice() {
        [] => return Ok(None),
        [one] => one,
        several => bail!(
            "workload \"{id}\" is defined by more than one registered fixture ({}); \
             unregister all but one with `darkmux lab fixture unregister <name>`",
            several.iter().map(|(h, _)| format!("`{}`", h.name)).collect::<Vec<_>>().join(", ")
        ),
    };
    let raw = read_document(doc)?;
    let mut loaded = parse_read(doc, &raw, WorkloadSource::Eval)?;
    check_eval_binding(id, home, doc, &loaded)?;
    loaded.eval_document = Some(eval_document(home, doc, &raw)?);
    Ok(Some(loaded))
}

/// The document names the workload asked for and binds the fixture that defines it.
fn check_eval_binding(id: &str, home: &EvalHome, doc: &Path, loaded: &LoadedWorkload) -> Result<()> {
    if loaded.manifest.workload.id != id {
        bail!(
            "workload document {} declares id \"{}\" but is named for \"{id}\"; \
             name the file after its id, so the one that runs is the one recorded",
            doc.display(),
            loaded.manifest.workload.id
        );
    }
    let requires = loaded.manifest.workload.requires_fixture.as_deref();
    if requires != Some(home.satisfies.as_str()) {
        bail!(
            "workload \"{id}\" at {} is defined by fixture `{}` but requires_fixture is {}; \
             a workload an eval defines must bind its own fixture: set it to \"{}\"",
            doc.display(),
            home.name,
            requires.map_or_else(|| "missing".to_string(), |r| format!("\"{r}\"")),
            home.satisfies
        );
    }
    Ok(())
}

fn eval_document(home: &EvalHome, doc: &Path, raw: &str) -> Result<EvalDocument> {
    let inside = doc
        .strip_prefix(&home.fixture_dir)
        .map_err(|_| anyhow!("{} is not inside the fixture {}", doc.display(), home.fixture_dir.display()))?;
    let parts: Vec<_> = inside.components().map(|c| c.as_os_str().to_string_lossy()).collect();
    Ok(EvalDocument {
        eval_dir: home.eval_dir.clone(),
        workload_path: parts.join("/"),
        workload_sha256: crate::lab::submit::sha256::hex(raw.as_bytes()),
        inputs: Default::default(),
    })
}

pub(crate) fn load(id: &str, user_dir: Option<&Path>) -> Result<LoadedWorkload> {
    if let Some(loaded) = load_from_evals(id, &eval_homes())? {
        return Ok(loaded);
    }
    if let Some(udir) = user_dir {
        let user_workloads = udir.join("workloads");
        if let Some(p) = find_in_dir(&user_workloads, id) {
            return parse(&p, WorkloadSource::User);
        }
    }
    for d in builtin_dirs() {
        if let Some(p) = find_in_dir(&d, id) {
            return parse(&p, WorkloadSource::OnDisk);
        }
    }
    if let Some(json) = find_embedded(id) {
        return parse_str(json, id);
    }
    Err(not_found(id, user_dir))
}

fn not_found(id: &str, user_dir: Option<&Path>) -> anyhow::Error {
    let avail = list_available(user_dir);
    let listed = if avail.is_empty() {
        "(none)".to_string()
    } else {
        avail.join(", ")
    };
    // Names what may hide `id`: a document in the cwd's ignored `.darkmux/` (#2590), or a registered fixture
    // that does not load (#3396).
    let unreadable = unreadable_fixtures();
    if !unreadable.is_empty() {
        return anyhow!(
            "workload \"{id}\" was not found where darkmux could read, and {} registered fixture(s) could not be \
             read, so any workload they define is unknown:\n{}\nFix the manifest, or drop the entry with \
             `darkmux lab fixture unregister <name>`. Available: {listed}",
            unreadable.len(),
            unreadable.join("\n")
        );
    }
    if let Some(note) = ignored_project_local_note(id) {
        return anyhow!("workload \"{id}\" not found. Available: {listed}\n\n{note}");
    }
    anyhow!("workload \"{id}\" not found. Available: {listed}")
}

/// [`eval_homes`] skips these fixtures, which hides the workloads they define. Why: #3396.
fn unreadable_fixtures() -> Vec<String> {
    let reg_path = crate::lab::registry::default_registry_path(&darkmux_types::paths::resolve(
        darkmux_types::paths::ResolveScope::ForceUser,
    ));
    let Ok(registry) = crate::lab::registry::LabRegistry::load(&reg_path) else { return Vec::new() };
    registry
        .fixtures
        .iter()
        .filter_map(|(name, f)| {
            let err = crate::lab::fixture::FixtureManifest::load_from_dir(&f.path).err()?;
            Some(format!("  fixture `{name}` ({}): {err:#}", f.path.join(".fixture.json").display()))
        })
        .collect()
}

/// The cwd's own `.darkmux/` is never read; this names the document being bypassed. Why: #2590.
fn ignored_project_local_note(id: &str) -> Option<String> {
    let project_workloads = env::current_dir().ok()?.join(".darkmux").join("workloads");
    let found = find_in_dir(&project_workloads, id)?;
    Some(format!(
        "Note: `{id}` exists at {} but is ignored: darkmux no longer reads a \
         project-local `.darkmux/` (5.0). Move it to \
         ~/.darkmux/workloads/{id}.json, or export DARKMUX_HOME=<dir> to make \
         that directory the root.",
        display_under_cwd(&found),
    ))
}

/// Spells `p` the way the operator's shell does: `current_dir` resolves symlinks (macOS `/tmp`). Cosmetic,
/// and falls back to `p`. Why: #3953.
fn display_under_cwd(p: &Path) -> String {
    (|| {
        let pwd = PathBuf::from(env::var_os("PWD")?);
        let real_pwd = pwd.canonicalize().ok()?;
        let real_cwd = env::current_dir().ok()?.canonicalize().ok()?;
        if real_pwd != real_cwd {
            return None;
        }
        let rest = p.strip_prefix(&real_cwd).ok()?;
        Some(pwd.join(rest).display().to_string())
    })()
    .unwrap_or_else(|| p.display().to_string())
}

pub fn list_available(user_dir: Option<&Path>) -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    let mut all_dirs: Vec<PathBuf> = eval_homes().iter().map(EvalHome::workloads_dir).collect();
    if let Some(d) = user_dir {
        all_dirs.push(d.join("workloads"));
    }
    all_dirs.extend(builtin_dirs());
    for dir in all_dirs {
        if !dir.exists() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if path.is_file() && name.ends_with(".json") {
                set.insert(name.trim_end_matches(".json").to_string());
            } else if path.is_dir() && path.join("workload.json").exists() {
                set.insert(name.to_string());
            }
        }
    }
    for (id, _) in EMBEDDED_WORKLOADS {
        set.insert((*id).to_string());
    }
    set.into_iter().collect()
}

pub(crate) fn on_disk_dirs(user_root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = eval_homes().iter().map(EvalHome::workloads_dir).collect();
    dirs.push(user_root.join("workloads"));
    dirs.extend(builtin_dirs());
    dirs
}

pub(crate) fn documents_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut docs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| match p.is_dir() {
            true => Some(p.join("workload.json")).filter(|w| w.is_file()),
            false => Some(p).filter(|f| f.extension().is_some_and(|e| e == "json")),
        })
        .collect();
    docs.sort();
    docs
}

fn find_in_dir(dir: &Path, id: &str) -> Option<PathBuf> {
    if !dir.exists() {
        return None;
    }
    let flat = dir.join(format!("{id}.json"));
    if flat.is_file() {
        return Some(flat);
    }
    let nested = dir.join(id).join("workload.json");
    if nested.is_file() {
        return Some(nested);
    }
    None
}

fn parse(path: &Path, source: WorkloadSource) -> Result<LoadedWorkload> {
    parse_read(path, &read_document(path)?, source)
}

fn read_document(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("reading workload manifest at {}", path.display()))
}

fn parse_read(path: &Path, raw: &str, source: WorkloadSource) -> Result<LoadedWorkload> {
    let manifest: WorkloadManifest = serde_json::from_str(raw)
        .with_context(|| format!("parsing workload JSON at {}", path.display()))?;
    let base_dir = path
        .parent()
        .ok_or_else(|| anyhow!("manifest has no parent dir: {}", path.display()))?
        .to_path_buf();
    Ok(LoadedWorkload {
        manifest,
        base_dir,
        source,
        lab_inputs: None,
        image_runtimes: Default::default(),
        placement: None,
        eval_document: None,
    })
}

/// The `<embedded>` paths do not exist, so a document that needs a file on disk (`promptFile`,
/// `sandboxSeed`) cannot be embedded. Why: #339.
fn parse_str(raw: &str, id: &str) -> Result<LoadedWorkload> {
    let manifest: WorkloadManifest = serde_json::from_str(raw)
        .with_context(|| format!("parsing embedded workload \"{id}\""))?;
    if manifest.workload.prompt_file.is_some() {
        bail!(
            "embedded workload \"{id}\" uses promptFile, which has no resolvable base_dir. \
             Inline the prompt or ship the workload on-disk instead."
        );
    }
    if manifest.workload.provider == "coding-task"
        && manifest.workload.sandbox_seed.is_some()
    {
        bail!(
            "embedded workload \"{id}\" uses provider=coding-task with an explicit sandboxSeed, \
             which has no resolvable base_dir. Drop the sandboxSeed field (so the workload uses \
             external sandbox via DARKMUX_SANDBOX_<workload>), or ship it as a directory under \
             templates/builtin/workloads/<id>/."
        );
    }
    let base = PathBuf::from(format!("<embedded>/{id}"));
    Ok(LoadedWorkload {
        manifest,
        base_dir: base,
        source: WorkloadSource::Embedded,
        lab_inputs: None,
        image_runtimes: Default::default(),
        placement: None,
        eval_document: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn manifest_json(id: &str) -> String {
        format!(
            r#"{{"workload":{{"id":"{id}","provider":"prompt","prompt":"hello world"}}}}"#
        )
    }

    /// Restores the cwd on drop, panics included. Every caller needs `#[serial_test::serial]`.
    struct CwdGuard {
        prev: PathBuf,
    }

    impl CwdGuard {
        fn new(dir: &Path) -> Self {
            let prev = env::current_dir().unwrap();
            env::set_current_dir(dir).unwrap();
            Self { prev }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = env::set_current_dir(&self.prev);
        }
    }

    /// Restores the prior value on drop, panics included.
    struct EnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let prev = env::var_os(key);
            unsafe { env::set_var(key, value) };
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => env::set_var(self.key, v),
                    None => env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn loads_flat_json_from_user_dir() {
        let tmp = TempDir::new().unwrap();
        let user = tmp.path();
        write(&user.join("workloads/my-task.json"), &manifest_json("my-task"));
        let loaded = load("my-task", Some(user)).unwrap();
        assert_eq!(loaded.manifest.workload.id, "my-task");
        assert_eq!(loaded.source, WorkloadSource::User);
        assert_eq!(loaded.base_dir, user.join("workloads"));
    }

    #[test]
    fn loads_nested_workload_json() {
        let tmp = TempDir::new().unwrap();
        let user = tmp.path();
        write(&user.join("workloads/big-task/workload.json"), &manifest_json("big-task"));
        let loaded = load("big-task", Some(user)).unwrap();
        assert_eq!(loaded.manifest.workload.id, "big-task");
        assert_eq!(loaded.base_dir, user.join("workloads/big-task"));
    }

    #[serial_test::serial]
    #[test]
    fn list_available_returns_sorted_unique() {
        let tmp = TempDir::new().unwrap();
        let user = tmp.path();
        write(&user.join("workloads/zebra.json"), &manifest_json("zebra"));
        write(&user.join("workloads/alpha.json"), &manifest_json("alpha"));
        write(&user.join("workloads/beta/workload.json"), &manifest_json("beta"));
        // Pinned to an empty root, or this machine's registered evals would be listed.
        let empty_root = TempDir::new().unwrap();
        let _darkmux_home_guard = EnvVarGuard::set("DARKMUX_HOME", empty_root.path());
        let _templates_guard =
            EnvVarGuard::set("DARKMUX_TEMPLATES_DIR", tmp.path().join("no-builtins-here"));
        let _cwd_guard = CwdGuard::new(tmp.path());
        let avail = list_available(Some(user));
        let on_disk_only: Vec<String> = avail
            .into_iter()
            .filter(|id| !EMBEDDED_WORKLOADS.iter().any(|(eid, _)| eid == id))
            .collect();
        assert_eq!(on_disk_only, vec!["alpha", "beta", "zebra"]);
    }

    #[test]
    fn missing_workload_errors_with_listing() {
        let tmp = TempDir::new().unwrap();
        let user = tmp.path();
        write(&user.join("workloads/known.json"), &manifest_json("known"));
        let err = load("not-here", Some(user)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"));
        assert!(msg.contains("known"));
    }

    #[serial_test::serial]
    #[test]
    fn missing_workload_with_no_workloads_says_none() {
        let tmp = TempDir::new().unwrap();
        let prev = env::current_dir().unwrap();
        env::set_current_dir(tmp.path()).unwrap();
        unsafe { env::set_var("DARKMUX_TEMPLATES_DIR", tmp.path().join("nope")) };

        let err = load("anything", None).unwrap_err();

        unsafe { env::remove_var("DARKMUX_TEMPLATES_DIR") };
        env::set_current_dir(prev).unwrap();

        let msg = err.to_string();
        assert!(msg.contains("not found"));
        for (id, _) in EMBEDDED_WORKLOADS {
            assert!(
                msg.contains(id),
                "expected embedded workload \"{id}\" in error listing: {msg}"
            );
        }
    }

    #[test]
    fn malformed_json_errors_with_path() {
        let tmp = TempDir::new().unwrap();
        let user = tmp.path();
        write(&user.join("workloads/broken.json"), "{not: valid json");
        let err = load("broken", Some(user)).unwrap_err();
        assert!(err.to_string().contains("parsing workload JSON"));
    }

    #[test]
    fn missing_required_field_errors() {
        let tmp = TempDir::new().unwrap();
        let user = tmp.path();
        write(&user.join("workloads/no-id.json"), r#"{"workload":{"provider":"prompt"}}"#);
        let err = load("no-id", Some(user)).unwrap_err();
        assert!(err.to_string().contains("parsing workload JSON"));
    }

    #[test]
    fn user_dir_takes_priority_over_builtin() {
        let tmp = TempDir::new().unwrap();
        write(
            &tmp.path().join("workloads/quick-q.json"),
            &manifest_json("quick-q"),
        );
        let loaded = load("quick-q", Some(tmp.path())).unwrap();
        assert_eq!(loaded.source, WorkloadSource::User);
    }

    // Serial although it only reads: other tests set the same variable. Why: #2530.
    #[serial_test::serial]
    #[test]
    fn builtin_dirs_include_env_override() {
        unsafe { env::set_var("DARKMUX_TEMPLATES_DIR", "/tmp/test-templates") };
        let dirs = builtin_dirs();
        unsafe { env::remove_var("DARKMUX_TEMPLATES_DIR") };
        assert_eq!(
            dirs.first().unwrap(),
            &PathBuf::from("/tmp/test-templates/workloads")
        );
    }


    #[test]
    fn parse_str_loads_valid_inline_prompt() {
        let raw = r#"{"workload":{"id":"hello","provider":"prompt","prompt":"hi"}}"#;
        let loaded = parse_str(raw, "hello").unwrap();
        assert_eq!(loaded.manifest.workload.id, "hello");
        assert_eq!(loaded.manifest.workload.provider, "prompt");
        assert_eq!(loaded.manifest.workload.prompt.as_deref(), Some("hi"));
        assert_eq!(loaded.source, WorkloadSource::Embedded);
        assert_eq!(loaded.base_dir, PathBuf::from("<embedded>/hello"));
    }

    #[test]
    fn parse_str_rejects_prompt_file() {
        let raw =
            r#"{"workload":{"id":"x","provider":"prompt","promptFile":"prompt.txt"}}"#;
        let err = parse_str(raw, "x").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("promptFile"), "got: {msg}");
        assert!(msg.contains("\"x\""), "got: {msg}");
    }

    #[test]
    fn parse_str_allows_coding_task_without_seed() {
        let raw = r#"{"workload":{"id":"y","provider":"coding-task","prompt":"do it"}}"#;
        let loaded = parse_str(raw, "y").unwrap();
        assert_eq!(loaded.manifest.workload.provider, "coding-task");
    }

    #[test]
    fn parse_str_rejects_coding_task_with_sandbox_seed() {
        let raw = r#"{"workload":{"id":"y","provider":"coding-task","prompt":"do it","sandboxSeed":"sandbox"}}"#;
        let err = parse_str(raw, "y").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("coding-task"), "got: {msg}");
        assert!(msg.contains("sandboxSeed"), "got: {msg}");
    }

    #[test]
    fn parse_str_errors_on_malformed_json() {
        let err = parse_str("{not: valid", "broken").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("parsing embedded workload"), "got: {msg}");
        assert!(msg.contains("\"broken\""), "got: {msg}");
    }

    /// Why: #343.
    #[test]
    fn medium_coding_embedded_manifest_has_expected_shape() {
        let json = find_embedded("medium-coding").expect("medium-coding should be embedded");
        let manifest: WorkloadManifest =
            serde_json::from_str(json).expect("medium-coding manifest should parse");
        let w = &manifest.workload;
        assert_eq!(w.id, "medium-coding");
        assert_eq!(w.provider, "coding-task");
        assert_eq!(w.role.as_deref(), Some("coder"));
        let expected_files = [
            "src/__init__.py",
            "src/parser.py",
            "src/validator.py",
            "src/aggregator.py",
            "src/storage.py",
            "tests/__init__.py",
            "tests/test_parser.py",
            "tests/test_validator.py",
            "tests/test_aggregator.py",
        ];
        for path in expected_files {
            assert!(
                w.setup_content.contains_key(path),
                "setupContent missing expected file: {path}"
            );
        }
        // Storage is the module left without a test file, by design.
        assert!(
            !w.setup_content.contains_key("tests/test_storage.py"),
            "tests/test_storage.py should NOT ship (it's the whole-file gap)"
        );
        let verify = w.verify.as_ref().expect("verify spec required");
        let cmd = verify.command.as_deref().expect("verify command required");
        assert!(
            cmd.contains("unittest discover"),
            "verify command should use unittest discover: {cmd}"
        );
        assert_eq!(verify.cwd.as_deref(), Some("${SANDBOX_DIR}"));
        assert_eq!(verify.must_contain, vec!["OK".to_string()]);
        assert_eq!(verify.must_not_contain, vec!["FAILED".to_string()]);
        // The prompt's gap list names the storage module, so it must match the files asserted above.
        let prompt = w.prompt.as_deref().expect("prompt required");
        assert!(
            prompt.contains("COVERAGE AUDIT"),
            "prompt should retain its anchor heading"
        );
        assert!(
            prompt.contains("${SANDBOX_DIR}/src/storage.py"),
            "prompt should reference the storage module (the whole-file gap)"
        );
    }

    #[serial_test::serial]
    #[test]
    fn embedded_workload_resolves_with_no_on_disk_templates() {
        let tmp = TempDir::new().unwrap();
        let prev = env::current_dir().unwrap();
        env::set_current_dir(tmp.path()).unwrap();
        unsafe { env::set_var("DARKMUX_TEMPLATES_DIR", tmp.path().join("nope")) };
        let result = load("quick-q", None);
        unsafe { env::remove_var("DARKMUX_TEMPLATES_DIR") };
        env::set_current_dir(prev).unwrap();
        let loaded = result.expect("quick-q should load from the embedded const");
        assert_eq!(loaded.manifest.workload.id, "quick-q");
        assert_eq!(loaded.source, WorkloadSource::Embedded);
    }

    /// Not a stem: that also passes wrong answers using another inflection. Why: #3953. Serial, because other
    /// tests point the templates override at their own `quick-q`.
    #[test]
    #[serial_test::serial]
    fn quick_q_verify_keyword_is_the_bare_word_not_a_widened_stem() {
        let loaded = load("quick-q", None).expect("quick-q should load from the embedded const");
        let verify = loaded
            .manifest
            .workload
            .verify
            .as_ref()
            .expect("quick-q ships a verify spec");
        assert_eq!(
            verify.must_contain,
            vec!["active".to_string()],
            "quick-q's must_contain keyword regressed to a stem — see #2493 follow-up"
        );
    }

    /// Why: #1530.
    #[serial_test::serial]
    #[test]
    fn onboarding_demo_quickstart_resolves_with_no_on_disk_templates() {
        let tmp = TempDir::new().unwrap();
        let prev = env::current_dir().unwrap();
        env::set_current_dir(tmp.path()).unwrap();
        unsafe { env::set_var("DARKMUX_TEMPLATES_DIR", tmp.path().join("nope")) };
        let result = load("demo-quickstart", None);
        unsafe { env::remove_var("DARKMUX_TEMPLATES_DIR") };
        env::set_current_dir(prev).unwrap();
        let loaded = result.expect(
            "demo-quickstart is the documented first run — it must resolve from the binary \
             on a machine with no source checkout",
        );
        assert_eq!(loaded.manifest.workload.id, "demo-quickstart");
        assert_eq!(loaded.source, WorkloadSource::Embedded);
        assert!(
            loaded.manifest.workload.sandbox_seed.is_none(),
            "demo-quickstart must not declare a sandboxSeed, or it can't be embedded"
        );
    }

    /// Why: #3361.
    #[test]
    fn no_eval_workload_is_built_in() {
        assert!(EMBEDDED_WORKLOADS.iter().all(|(id, _)| *id != "pepper-grinder"));
    }


    /// Why: #2553.
    #[test]
    #[serial_test::serial]
    fn on_disk_tier_ignores_cwd_templates() {
        let home_tmp = TempDir::new().unwrap();
        let _home_guard = EnvVarGuard::set("HOME", home_tmp.path());
        let _templates_guard =
            EnvVarGuard::set("DARKMUX_TEMPLATES_DIR", home_tmp.path().join("nope"));

        let cwd_tmp = TempDir::new().unwrap();
        write(
            &cwd_tmp.path().join("templates/builtin/workloads/quick-q.json"),
            r#"{"workload":{"id":"quick-q","provider":"prompt","prompt":"cwd should never win"}}"#,
        );
        let _cwd_guard = CwdGuard::new(cwd_tmp.path());

        let loaded =
            load("quick-q", None).expect("quick-q must still resolve via the embedded tier");
        assert_eq!(
            loaded.source,
            WorkloadSource::Embedded,
            "a document sitting in cwd's templates/ must not outrank the embedded built-in"
        );
        assert_ne!(
            loaded.manifest.workload.prompt.as_deref(),
            Some("cwd should never win"),
            "the cwd-local document's content must not win"
        );
    }

    /// Why: #2553.
    #[test]
    #[serial_test::serial]
    fn on_disk_tier_does_not_resolve_a_cwd_only_id() {
        let home_tmp = TempDir::new().unwrap();
        let _home_guard = EnvVarGuard::set("HOME", home_tmp.path());
        let _templates_guard =
            EnvVarGuard::set("DARKMUX_TEMPLATES_DIR", home_tmp.path().join("nope"));

        let cwd_tmp = TempDir::new().unwrap();
        write(
            &cwd_tmp
                .path()
                .join("templates/builtin/workloads/cwd-only-2553.json"),
            &manifest_json("cwd-only-2553"),
        );
        let _cwd_guard = CwdGuard::new(cwd_tmp.path());

        let err = load("cwd-only-2553", None).unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }


    /// Why: #2590.
    #[test]
    #[serial_test::serial]
    fn not_found_names_an_ignored_project_local_document() {
        let home_tmp = TempDir::new().unwrap();
        let _home_guard = EnvVarGuard::set("HOME", home_tmp.path());
        let _templates_guard =
            EnvVarGuard::set("DARKMUX_TEMPLATES_DIR", home_tmp.path().join("nope"));
        // An ambient darkmux home would relocate the root.
        let _darkmux_home_guard = EnvVarGuard::set("DARKMUX_HOME", "");

        let cwd_tmp = TempDir::new().unwrap();
        write(
            &cwd_tmp.path().join(".darkmux/workloads/cwd-only-ignored.json"),
            &manifest_json("cwd-only-ignored"),
        );
        let _cwd_guard = CwdGuard::new(cwd_tmp.path());

        let forced_user_root = home_tmp.path().join(".darkmux");
        let err = load("cwd-only-ignored", Some(&forced_user_root)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"), "{msg}");
        assert!(
            msg.contains("cwd-only-ignored.json"),
            "expected the ignored project-local document's path named in the error: {msg}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn not_found_stays_bare_when_nothing_is_actually_ignored() {
        let home_tmp = TempDir::new().unwrap();
        let _home_guard = EnvVarGuard::set("HOME", home_tmp.path());
        let _templates_guard =
            EnvVarGuard::set("DARKMUX_TEMPLATES_DIR", home_tmp.path().join("nope"));
        let _darkmux_home_guard = EnvVarGuard::set("DARKMUX_HOME", "");

        let cwd_tmp = TempDir::new().unwrap();
        let _cwd_guard = CwdGuard::new(cwd_tmp.path());

        let forced_user_root = home_tmp.path().join(".darkmux");
        let err = load("nothing-anywhere", Some(&forced_user_root)).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not found"), "{msg}");
        assert!(
            !msg.contains("is ignored"),
            "nothing was actually bypassed here — the note should not fire: {msg}"
        );
    }

    /// Why: #3953.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn display_under_cwd_prefers_the_logical_pwd_spelling_over_the_resolved_one() {
        let tmp = TempDir::new().unwrap();
        let real_dir = tmp.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let symlinked = tmp.path().join("symlinked");
        std::os::unix::fs::symlink(&real_dir, &symlinked).unwrap();

        let _cwd_guard = CwdGuard::new(&symlinked);
        let _pwd_guard = EnvVarGuard::set("PWD", &symlinked);

        let target = env::current_dir().unwrap().join("some-file.json");
        let shown = display_under_cwd(&target);

        // Without this difference the test proves nothing.
        assert_ne!(
            target.display().to_string(),
            symlinked.join("some-file.json").display().to_string(),
            "the symlink must make the resolved and logical spellings differ"
        );
        assert_eq!(
            shown,
            symlinked.join("some-file.json").display().to_string(),
            "must re-spell using $PWD's logical form, matching what the \
             operator's shell already showed them"
        );
    }

    /// The only test that shows the templates override reaching workload resolution. Why: #2553.
    #[test]
    #[serial_test::serial]
    fn on_disk_override_beats_embedded_for_a_known_id() {
        let home_tmp = TempDir::new().unwrap();
        let _home_guard = EnvVarGuard::set("HOME", home_tmp.path());

        let templates_tmp = TempDir::new().unwrap();
        write(
            &templates_tmp.path().join("workloads/quick-q.json"),
            r#"{"workload":{"id":"quick-q","provider":"prompt","prompt":"on-disk override should win"}}"#,
        );
        let _templates_guard = EnvVarGuard::set("DARKMUX_TEMPLATES_DIR", templates_tmp.path());

        let loaded =
            load("quick-q", None).expect("quick-q must resolve via the on-disk override");
        assert_eq!(loaded.source, WorkloadSource::OnDisk);
        assert_eq!(
            loaded.manifest.workload.prompt.as_deref(),
            Some("on-disk override should win")
        );
    }
}
