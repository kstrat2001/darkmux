//! The darkmux root: `$DARKMUX_HOME`, else `~/.darkmux/`. A `./.darkmux/` in the working directory
//! never moves it.

use anyhow::{Context, Result};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Project,
    User,
}

/// The resolved darkmux directories. `profiles` is the canonical registry
/// path (`<root>/profiles.json`).
#[derive(Debug, Clone)]
pub struct DarkmuxPaths {
    pub root: PathBuf,
    /// `pub(crate)`: go through `config_access::lab_dir()`, which adds the env tier and test isolation.
    /// Why: #1882.
    pub(crate) lab: PathBuf,
    pub sandboxes: PathBuf,
    pub profiles: PathBuf,
    /// (#661) The config.json location (`<root>/config.json`). The config
    /// subsystem reads + `darkmux init` writes here.
    pub config: PathBuf,
    pub scope: Scope,
}

/// No auto-detecting variant; `ForceProject` exists for the per-repo lessons database only.
#[derive(Debug, Clone, Copy)]
pub enum ResolveScope {
    ForceProject,
    ForceUser,
}

/// Test-only constructor: every darkmux directory under one throwaway root. Why: #1882.
#[cfg(any(test, feature = "test-support"))]
impl DarkmuxPaths {
    pub fn under_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        DarkmuxPaths {
            lab: root.join("lab"),
            sandboxes: root.join("sandboxes"),
            profiles: root.join("profiles.json"),
            config: root.join("config.json"),
            scope: Scope::User,
            root,
        }
    }
}

/// `darkmux-doctor`'s temp-residue check reports this family by name. Why: #2777.
#[cfg(any(test, feature = "test-support"))]
pub const TEST_ISOLATED_DIR_NAME: &str = "darkmux-test-isolated";

/// `<system temp>/darkmux-test-isolated-<pid>`: never the operator's real `~/.darkmux`, and one per
/// test process. Why: #2653, #2777.
#[cfg(any(test, feature = "test-support"))]
pub fn test_isolated_root() -> PathBuf {
    crate::test_isolation::process_scratch_dir(TEST_ISOLATED_DIR_NAME)
}

/// Why: #2777.
#[cfg(any(test, feature = "test-support"))]
pub fn test_isolated_dir(name: &str) -> PathBuf {
    test_isolated_root().join(name)
}

/// Why: #2972.
pub const RESUME_ORIGIN_SUFFIX: &str = ".resume_origin.json";

/// The host-only resume-origin record for `out_dir`: the one place the path is
/// derived. `None` when `out_dir` has no name to derive from.
pub fn resume_origin_record_path(out_dir: &Path) -> Option<PathBuf> {
    let parent = out_dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = out_dir.file_name()?.to_str()?;
    Some(parent.join(format!("{name}{RESUME_ORIGIN_SUFFIX}")))
}

/// Beside the out-dir, never inside the directory the container mounts read-write.
pub const EXECUTION_LOCK_SUFFIX: &str = ".execution.lock";

/// The execution lock file for `out_dir`: the one place the path is derived.
/// `None` when `out_dir` has no name to derive from.
pub fn execution_lock_path(out_dir: &Path) -> Option<PathBuf> {
    let parent = out_dir.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = out_dir.file_name()?.to_str()?;
    Some(parent.join(format!("{name}{EXECUTION_LOCK_SUFFIX}")))
}

/// Every path that removes a dispatch out-dir goes through here, so no sibling record outlives it.
pub fn remove_out_dir(dir: &Path) -> std::io::Result<()> {
    let result = std::fs::remove_dir_all(dir);
    for sibling in [resume_origin_record_path(dir), execution_lock_path(dir)].into_iter().flatten() {
        let _ = std::fs::remove_file(sibling);
    }
    result
}

/// An orphan `darkmux doctor` counts.
pub fn is_orphaned_resume_origin(parent: &Path, name: &str) -> bool {
    [RESUME_ORIGIN_SUFFIX, EXECUTION_LOCK_SUFFIX]
        .iter()
        .filter_map(|suffix| name.strip_suffix(suffix))
        .any(|stem| !stem.is_empty() && !parent.join(stem).is_dir())
}

/// The files darkmux still reads from a repo's `.darkmux/`; everything else there is stranded.
const PER_REPO_FILES: &[&str] =
    &["lessons.db", "lessons.db-wal", "lessons.db-shm", "lessons.db-journal", "conventions.json"];

/// Only [`PER_REPO_FILES`] are read from a repo's `.darkmux/`; `./.darkmux.json` is not read at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredProjectState {
    /// Each stranded entry: a `./.darkmux/` child that is not a per-repo
    /// file, and a `./.darkmux.json`. Sorted.
    pub stranded: Vec<PathBuf>,
    /// The `./.darkmux/` directory when it holds a `config.json` or
    /// `profiles.json`, so `DARKMUX_HOME=<it>` would adopt real root state.
    pub adoptable_dir: Option<PathBuf>,
}

/// [`ignored_project_state_at`] for the process's working directory and
/// resolved root. `None` when nothing is stranded.
pub fn ignored_project_state() -> Option<IgnoredProjectState> {
    let cwd = env::current_dir().ok()?;
    ignored_project_state_at(&cwd, &resolve(ResolveScope::ForceUser).root)
}

fn ignored_project_state_at(cwd: &Path, root: &Path) -> Option<IgnoredProjectState> {
    let project = cwd.join(".darkmux");
    let same = |a: &Path, b: &Path| fs::canonicalize(a).ok() == fs::canonicalize(b).ok();
    let mut stranded: Vec<PathBuf> = Vec::new();
    let mut adoptable_dir = None;
    if project.is_dir() && !same(&project, root) {
        let entries = fs::read_dir(&project).into_iter().flatten().flatten();
        stranded.extend(
            entries
                .filter(|e| !PER_REPO_FILES.contains(&e.file_name().to_string_lossy().as_ref()))
                .map(|e| e.path()),
        );
        if project.join("config.json").is_file() || project.join("profiles.json").is_file() {
            adoptable_dir = Some(project);
        }
    }
    let registry = cwd.join(".darkmux.json");
    if registry.is_file() {
        stranded.push(registry);
    }
    stranded.sort();
    (!stranded.is_empty()).then_some(IgnoredProjectState { stranded, adoptable_dir })
}

pub fn resolve(scope: ResolveScope) -> DarkmuxPaths {
    // The bootstrap pointer, read directly: tilde-expanded, blank is unset, used trimmed. Why: #661.
    #[cfg(any(test, feature = "test-support"))]
    crate::env_audit::audit_env_read("DARKMUX_HOME");
    if let Some(root) = env::var("DARKMUX_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| expand_tilde(&s))
    {
        return paths_from_root(root, Scope::User);
    }

    let (chosen, chosen_scope) = match scope {
        ResolveScope::ForceProject => {
            let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            (cwd.join(".darkmux"), Scope::Project)
        }
        ResolveScope::ForceUser => {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
            (home.join(".darkmux"), Scope::User)
        }
    };

    paths_from_root(chosen, chosen_scope)
}

/// `templates/builtin` under the darkmux root, wherever `DARKMUX_HOME` puts it. Why: #3726.
pub fn builtin_templates_dir() -> PathBuf {
    resolve(ResolveScope::ForceUser).root.join("templates").join("builtin")
}

/// `resolve(ForceUser).root`, redirected to [`test_isolated_root`] in a test build when it is the
/// real `~/.darkmux`, because these registries prune on write. Why: #2653.
pub fn user_root_guarded() -> PathBuf {
    let root = resolve(ResolveScope::ForceUser).root;
    #[cfg(any(test, feature = "test-support"))]
    if dirs::home_dir().map(|h| h.join(".darkmux")).as_ref() == Some(&root) {
        return test_isolated_root();
    }
    root
}

fn paths_from_root(chosen: PathBuf, chosen_scope: Scope) -> DarkmuxPaths {
    DarkmuxPaths {
        lab: chosen.join("lab"),
        sandboxes: chosen.join("sandboxes"),
        profiles: chosen.join("profiles.json"),
        config: chosen.join("config.json"),
        scope: chosen_scope,
        root: chosen,
    }
}

/// Why a set `DARKMUX_HOME` cannot be used (a relative value), or `None` when it can. Why: #2664.
pub fn relative_home_problem() -> Option<String> {
    #[cfg(any(test, feature = "test-support"))]
    crate::env_audit::audit_env_read("DARKMUX_HOME");
    relative_home_problem_for(env::var("DARKMUX_HOME").ok().as_deref(), env::current_dir().ok().as_deref())
}

fn relative_home_problem_for(raw: Option<&str>, cwd: Option<&Path>) -> Option<String> {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if expand_tilde(raw).is_absolute() {
        return None;
    }
    let meant = cwd.map(|c| c.join(raw).display().to_string()).unwrap_or_else(|| format!("/path/to/{raw}"));
    Some(format!(
        "DARKMUX_HOME is a relative path ({raw}), which names a different darkmux root in every directory; \
         set it to an absolute path, e.g. export DARKMUX_HOME={meant}"
    ))
}

pub(crate) fn expand_tilde(s: &str) -> PathBuf {
    if let Some(stripped) = s.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(stripped);
        }
    } else if s == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(s)
}

pub fn ensure(paths: &DarkmuxPaths) -> Result<()> {
    // Not the lab dir: its one writer (`lab run`) creates it per run.
    for p in [&paths.root, &paths.sandboxes] {
        if !p.exists() {
            fs::create_dir_all(p)
                .with_context(|| format!("creating {}", p.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// `resolve` reads `DARKMUX_HOME` before the scope, so tests of the scopes clear it. Why: #2643.
    struct ClearDarkmuxHomeGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl ClearDarkmuxHomeGuard {
        fn new() -> Self {
            let prev = env::var_os("DARKMUX_HOME");
            unsafe { env::remove_var("DARKMUX_HOME") };
            Self { prev }
        }
    }

    impl Drop for ClearDarkmuxHomeGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => env::set_var("DARKMUX_HOME", v),
                    None => env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn resolve_force_project_uses_cwd() {
        let _clear_home = ClearDarkmuxHomeGuard::new();
        let tmp = TempDir::new().unwrap();
        let canonical_tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let prev = env::current_dir().unwrap();
        env::set_current_dir(tmp.path()).unwrap();

        let paths = resolve(ResolveScope::ForceProject);
        assert_eq!(paths.scope, Scope::Project);
        assert!(
            paths.root.starts_with(&canonical_tmp) || paths.root.starts_with(tmp.path()),
            "root {:?} doesn't start with tmp {:?} or canonical {:?}",
            paths.root,
            tmp.path(),
            canonical_tmp
        );
        assert!(paths.root.ends_with(".darkmux"));

        env::set_current_dir(prev).unwrap();
    }

    /// Why: #3081.
    #[serial_test::serial]
    #[test]
    fn tilde_prefixed_darkmux_home_resolves_without_recursing() {
        let _clear_home = ClearDarkmuxHomeGuard::new();
        let home = dirs::home_dir().expect("home dir");
        for (value, tail) in [("~/.darkmux", ".darkmux"), ("~/.darkmux/alt", ".darkmux/alt")] {
            unsafe { env::set_var("DARKMUX_HOME", value) };
            let paths = resolve(ResolveScope::ForceUser);
            assert_eq!(paths.root, home.join(tail), "DARKMUX_HOME={value}");
        }
    }

    #[serial_test::serial]
    #[test]
    fn resolve_force_user_uses_home() {
        let _clear_home = ClearDarkmuxHomeGuard::new();
        let paths = resolve(ResolveScope::ForceUser);
        assert_eq!(paths.scope, Scope::User);
        assert!(paths.root.ends_with(".darkmux"));
    }

    /// A `./.darkmux/` in the working directory never becomes the root; only `ForceProject` sees it.
    #[serial_test::serial]
    #[test]
    fn resolve_ignores_a_project_darkmux_dir() {
        let _clear_home = ClearDarkmuxHomeGuard::new();
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();
        let prev = env::current_dir().unwrap();
        env::set_current_dir(tmp.path()).unwrap();

        let user = resolve(ResolveScope::ForceUser);
        let project = resolve(ResolveScope::ForceProject);

        env::set_current_dir(prev).unwrap();
        assert_eq!(user.scope, Scope::User);
        assert_ne!(user.root, project.root, "the cwd dir is not the user root");
    }

    #[test]
    fn ignored_state_names_only_stranded_entries() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("elsewhere");
        let project = tmp.path().join(".darkmux");
        fs::create_dir_all(&project).unwrap();
        for f in ["lessons.db", "lessons.db-wal", "conventions.json"] {
            fs::write(project.join(f), "x").unwrap();
        }
        assert_eq!(ignored_project_state_at(tmp.path(), &root), None, "per-repo files only");

        fs::write(project.join("profiles.json"), "{}").unwrap();
        fs::write(tmp.path().join(".darkmux.json"), "{}").unwrap();
        let state = ignored_project_state_at(tmp.path(), &root).unwrap();
        assert_eq!(state.stranded, vec![project.join("profiles.json"), tmp.path().join(".darkmux.json")]);
        assert_eq!(state.adoptable_dir, Some(project));
    }

    /// `DARKMUX_HOME` pointing at the cwd's `.darkmux` is the documented way
    /// to use it: the directory is the root, so its contents are not stranded.
    #[test]
    fn ignored_state_is_empty_when_the_root_is_the_project_dir() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join(".darkmux");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("config.json"), "{}").unwrap();
        assert_eq!(ignored_project_state_at(tmp.path(), &project), None);
    }

    /// `DARKMUX_HOME` is used trimmed, the same way it is tested for blank.
    #[serial_test::serial]
    #[test]
    fn darkmux_home_is_used_trimmed() {
        let _clear_home = ClearDarkmuxHomeGuard::new();
        let tmp = TempDir::new().unwrap();
        unsafe { env::set_var("DARKMUX_HOME", format!("  {}  ", tmp.path().display())) };
        let root = resolve(ResolveScope::ForceUser).root;
        assert_eq!(root, tmp.path());
    }

    #[serial_test::serial]
    #[test]
    fn resolve_honors_darkmux_home_override() {
        let tmp = TempDir::new().unwrap();
        let custom_root = tmp.path().join("relocated-darkmux");
        let prev = env::var("DARKMUX_HOME").ok();
        unsafe { env::set_var("DARKMUX_HOME", &custom_root); }

        let paths = resolve(ResolveScope::ForceUser);
        assert_eq!(paths.root, custom_root, "DARKMUX_HOME overrides the root");
        assert_eq!(paths.config, custom_root.join("config.json"));
        assert_eq!(paths.profiles, custom_root.join("profiles.json"));
        assert_eq!(paths.scope, Scope::User);

        unsafe {
            match prev {
                Some(v) => env::set_var("DARKMUX_HOME", v),
                None => env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    #[test]
    fn a_relative_darkmux_home_is_refused_naming_the_absolute_form() {
        let cwd = Path::new("/work/a");
        let msg = relative_home_problem_for(Some(".dmrel"), Some(cwd)).expect("a relative home is refused");
        assert!(msg.contains("(.dmrel)") && msg.contains("DARKMUX_HOME=/work/a/.dmrel"), "{msg}");
        assert!(relative_home_problem_for(Some("sub/dir"), Some(cwd)).is_some());
        for ok in [None, Some(""), Some("  "), Some("/abs/root"), Some("~"), Some("~/root"), Some(" /abs/root ")] {
            assert_eq!(relative_home_problem_for(ok, Some(cwd)), None, "{ok:?} is usable");
        }
    }

    #[test]
    fn expand_tilde_handles_home_prefix() {
        if let Some(home) = dirs::home_dir() {
            let expanded = expand_tilde("~/foo/bar");
            assert_eq!(expanded, home.join("foo").join("bar"));
            let just_tilde = expand_tilde("~");
            assert_eq!(just_tilde, home);
        }
        assert_eq!(expand_tilde("/abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(expand_tilde("relative/path"), PathBuf::from("relative/path"));
    }

    #[test]
    fn ensure_creates_all_subdirs() {
        let tmp = TempDir::new().unwrap();
        let paths = DarkmuxPaths {
            root: tmp.path().join(".darkmux"),
            lab: tmp.path().join(".darkmux/lab"),
            sandboxes: tmp.path().join(".darkmux/sandboxes"),
            profiles: tmp.path().join(".darkmux/profiles.json"),
            config: tmp.path().join(".darkmux/config.json"),
            scope: Scope::Project,
        };
        ensure(&paths).unwrap();
        assert!(paths.root.exists());
        assert!(!paths.lab.exists(), "the lab dir is created by its writer, not by ensure");
        assert!(paths.sandboxes.exists());
    }

    #[test]
    fn ensure_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let paths = DarkmuxPaths {
            root: tmp.path().join(".darkmux"),
            lab: tmp.path().join(".darkmux/lab"),
            sandboxes: tmp.path().join(".darkmux/sandboxes"),
            profiles: tmp.path().join(".darkmux/profiles.json"),
            config: tmp.path().join(".darkmux/config.json"),
            scope: Scope::Project,
        };
        ensure(&paths).unwrap();
        ensure(&paths).unwrap(); // second call is a no-op
        assert!(paths.sandboxes.exists());
    }
    // The test-build scratch root. Why: #2777.

    /// Why: #2653.
    #[test]
    fn the_scratch_root_is_never_the_operators_real_darkmux_home() {
        let root = test_isolated_root();
        let real = dirs::home_dir().map(|h| h.join(".darkmux"));
        assert_ne!(Some(root.clone()), real);
        if let Some(home) = dirs::home_dir() {
            assert!(
                !root.starts_with(&home) || root.starts_with(std::env::temp_dir()),
                "the scratch root must live in the system temp root, not under HOME: {}",
                root.display()
            );
        }
        assert!(
            root.starts_with(std::env::temp_dir()),
            "{} is not under the system temp root",
            root.display()
        );
    }

    /// Why: #2777.
    #[test]
    fn the_scratch_root_is_scoped_to_this_process() {
        let root = test_isolated_root();
        assert_eq!(
            root.file_name().and_then(|s| s.to_str()),
            Some(format!("{TEST_ISOLATED_DIR_NAME}-{}", std::process::id()).as_str()),
            "the name must carry this process's pid, or two concurrent test \
             processes share one tree again"
        );
        assert_eq!(
            root.parent(),
            Some(std::env::temp_dir().as_path()),
            "it sits directly in the temp root darkmux doctor's residue check \
             scans, so the tree is visible to the operator's housekeeping"
        );
    }

    /// Every per-pid root reports under the one family name `darkmux doctor` knows.
    #[test]
    fn every_per_pid_root_reports_under_the_one_family_name_doctor_knows() {
        let name = test_isolated_root()
            .file_name()
            .and_then(|s| s.to_str())
            .expect("a utf-8 directory name")
            .to_string();
        // The same derivation `darkmux_doctor::temp_residue_family` applies.
        let family: Vec<&str> = name
            .split('-')
            .filter(|seg| !seg.is_empty() && !seg.bytes().all(|b| b.is_ascii_digit()))
            .collect();
        // The literal doctor's own test asserts, not the constant: a cross-file pin.
        assert_eq!(family.join("-"), "darkmux-test-isolated");
        // The residue check skips anything outside the `darkmux-` namespace.
        assert!(name.starts_with("darkmux-"), "{name} must be in the darkmux namespace");
    }

    #[test]
    fn every_named_subtree_hangs_off_the_one_root() {
        let root = test_isolated_root();
        for name in ["hooks", "flows", "findings", "mods", "lab", "runtime", "cache", "audit"] {
            let d = test_isolated_dir(name);
            assert_eq!(d.parent(), Some(root.as_path()), "{name} must hang off the shared root");
            assert_eq!(d.file_name().and_then(|s| s.to_str()), Some(name));
        }
    }

    #[test]
    fn the_scratch_root_is_stable_within_one_process() {
        assert_eq!(test_isolated_root(), test_isolated_root());
    }
}

#[cfg(test)]
mod origin_record_tests {
    use super::*;

    /// Why: #2972.
    #[test]
    fn remove_out_dir_removes_the_sibling_record_too() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("darkmux-out-coder-1");
        fs::create_dir_all(&dir).unwrap();
        let record = resume_origin_record_path(&dir).unwrap();
        fs::write(&record, "{}").unwrap();
        remove_out_dir(&dir).unwrap();
        assert!(!dir.exists() && !record.exists(), "no orphaned record may outlive its dir");
    }

    #[test]
    fn remove_out_dir_also_removes_the_execution_lock_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("darkmux-out-coder-3");
        fs::create_dir_all(&dir).unwrap();
        let lock = execution_lock_path(&dir).unwrap();
        fs::write(&lock, "").unwrap();
        remove_out_dir(&dir).unwrap();
        assert!(!lock.exists(), "no orphaned lock file may outlive its dir");
    }

    #[test]
    fn a_lock_file_is_orphaned_only_when_its_dir_is_gone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let name = format!("darkmux-out-coder-4{EXECUTION_LOCK_SUFFIX}");
        assert!(is_orphaned_resume_origin(tmp.path(), &name));
        fs::create_dir_all(tmp.path().join("darkmux-out-coder-4")).unwrap();
        assert!(!is_orphaned_resume_origin(tmp.path(), &name));
    }

    #[test]
    fn a_record_is_orphaned_only_when_its_dir_is_gone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("darkmux-out-coder-2");
        let name = format!("darkmux-out-coder-2{RESUME_ORIGIN_SUFFIX}");
        assert!(is_orphaned_resume_origin(tmp.path(), &name));
        fs::create_dir_all(&dir).unwrap();
        assert!(!is_orphaned_resume_origin(tmp.path(), &name));
        assert!(!is_orphaned_resume_origin(tmp.path(), "darkmux-out-coder-2.json"));
    }
}
