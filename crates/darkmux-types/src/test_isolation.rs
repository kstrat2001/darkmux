//! One RAII guard that pins every darkmux write destination under a single throwaway root.
//! Why: #2695, #2697, #2698; known limits (config tier, project scope, subpaths): #3906.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The variable the leak sentinel sets, beside `DARKMUX_HOME`, to its root. Why: #2717.
pub const SENTINEL_ROOT_VAR: &str = "DARKMUX_TEST_SENTINEL_ROOT";

/// Variables that only name a write destination: `(variable, subpath under the root)`,
/// one per `config_access` path accessor that reads an env tier, plus the root.
pub const PINNED_STATE_VARS: &[(&str, &str)] = &[
    ("DARKMUX_HOME", ""),
    ("DARKMUX_FLOWS_DIR", "flows"),
    ("DARKMUX_FINDINGS_DIR", "findings"),
    ("DARKMUX_MODS_DIR", "mods"),
    ("DARKMUX_LAB_DIR", "lab"),
    ("DARKMUX_FLEET_FILE", "fleet.json"),
    // `.md`: the default is `<root>/identity.md` (`config_access::identity_path_override`).
    ("DARKMUX_IDENTITY_PATH", "identity.md"),
];

/// Variables whose presence changes behavior, so the guard removes them instead of pinning.
/// Why: #2736; `DARKMUX_ENV_AUDIT_LOG` is left set on purpose: #3906.
pub const CLEARED_STATE_VARS: &[&str] = &[
    // Retired or renamed settings refuse every command but doctor/config while set.
    // `every_retired_env_var_is_cleared` keeps this in step with `config::RETIRED_SETTINGS`.
    "DARKMUX_CREW_DIR",
    "DARKMUX_NOTEBOOK_DIR",
    "DARKMUX_ACK_DIR",
    "DARKMUX_RADIO_ROUTER_PROFILE",
    "DARKMUX_LOG",
    "DARKMUX_MACHINE_ROLLUP_ENABLED",
    "DARKMUX_MACHINE_ROLLUP_PERIOD_SECONDS",
    "DARKMUX_REMOTE_MAX_TOKENS_PER_EXECUTION",
    "DARKMUX_REMOTE_MAX_TOKENS_PER_STEP",
    "DARKMUX_REMOTE_STEP_BUDGET_POLICY",
    "DARKMUX_REMOTE_CONCURRENT_CAP",
    "DARKMUX_AUDIT_DIR",
    "DARKMUX_PROFILES",
    "DARKMUX_TEMPLATES_DIR",
    "DARKMUX_SKILLS_DIR",
    "DARKMUX_REDIS_URL",
    "DARKMUX_FLEET_SNAPSHOT_FILE",
];

/// RAII pin for `DARKMUX_INACTIVITY_TIMEOUT_SECONDS`, the threshold staleness fixtures are measured against.
/// Caller must hold `#[serial_test::serial]`. Why: #2698.
pub struct InactivityBudget {
    prev: Option<OsString>,
}

impl InactivityBudget {
    const VAR: &'static str = "DARKMUX_INACTIVITY_TIMEOUT_SECONDS";

    /// Pin the budget to an explicit number of seconds.
    pub fn seconds(secs: u64) -> Self {
        let prev = std::env::var_os(Self::VAR);
        // SAFETY: caller holds #[serial_test::serial].
        unsafe { std::env::set_var(Self::VAR, secs.to_string()) };
        Self { prev }
    }

    /// Pin the budget to the built-in default by clearing the override.
    pub fn unset() -> Self {
        let prev = std::env::var_os(Self::VAR);
        // SAFETY: caller holds #[serial_test::serial].
        unsafe { std::env::remove_var(Self::VAR) };
        Self { prev }
    }
}

impl Drop for InactivityBudget {
    fn drop(&mut self) {
        // SAFETY: caller holds #[serial_test::serial].
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(Self::VAR, v),
                None => std::env::remove_var(Self::VAR),
            }
        }
    }
}

/// Pins every darkmux state destination under one throwaway root, and restores the previous
/// environment exactly on drop. Caller must hold `#[serial_test::serial]`.
pub struct IsolatedState {
    tmp: tempfile::TempDir,
    /// Every variable this guard touched, with the value it displaced.
    /// `None` means the variable was unset and must be removed again.
    prev: Vec<(&'static str, Option<OsString>)>,
}

impl IsolatedState {
    /// Pin everything. Creates the root eagerly (a `TempDir`), then sets
    /// [`PINNED_STATE_VARS`] and removes [`CLEARED_STATE_VARS`].
    pub fn new() -> Self {
        let tmp = tempfile::TempDir::new().expect("IsolatedState: could not create a temp root");
        let root = tmp.path().to_path_buf();
        let mut prev: Vec<(&'static str, Option<OsString>)> = Vec::new();

        for (var, subpath) in PINNED_STATE_VARS {
            prev.push((var, std::env::var_os(var)));
            let target = if subpath.is_empty() { root.clone() } else { root.join(subpath) };
            // SAFETY: caller holds #[serial_test::serial].
            unsafe { std::env::set_var(var, &target) };
        }
        for var in CLEARED_STATE_VARS {
            prev.push((var, std::env::var_os(var)));
            // SAFETY: caller holds #[serial_test::serial].
            unsafe { std::env::remove_var(var) };
        }

        Self { tmp, prev }
    }

    /// The throwaway root. Every pinned destination is at or under it.
    pub fn path(&self) -> &Path {
        self.tmp.path()
    }

    /// A path under the isolated root, for a test that wants to plant a
    /// fixture where a resolver will find it.
    pub fn join(&self, sub: impl AsRef<Path>) -> PathBuf {
        self.tmp.path().join(sub)
    }
}

impl Default for IsolatedState {
    fn default() -> Self {
        Self::new()
    }
}

/// Strip every darkmux state variable from a child's environment. Call it first, then pin:
/// a `.env` before this call is erased. Why: #2697, #2710.
pub fn neutralize_state_vars(cmd: &mut std::process::Command) {
    for (var, _) in PINNED_STATE_VARS {
        cmd.env_remove(var);
    }
    for var in CLEARED_STATE_VARS {
        cmd.env_remove(var);
    }
}


/// A throwaway state tree a whole test target runs under, plus a census of what landed in it.
/// Pins only the root and clears the rest; file destinations only. Why: #2717, #2736.
pub struct StateLeakSentinel {
    tmp: tempfile::TempDir,
}

/// What [`StateLeakSentinel::census`] found. Why: #2710.
#[derive(Debug, Default)]
pub struct LeakCensus {
    /// Every regular file under the sentinel root, relative to it.
    pub under_root: Vec<PathBuf>,
    /// Every regular file under `<home>/.darkmux`, relative to that.
    pub under_home: Vec<PathBuf>,
    /// `(path, record count)` for each audit-chain file, so a chained
    /// append is reported by SIZE and not merely by existence.
    pub audit_records: Vec<(PathBuf, usize)>,
    /// Orphaned temp directories left in the sentinel's `TMPDIR`. Why: #2707.
    pub orphan_tempdirs: usize,
}

impl LeakCensus {
    /// The number the assertion is made on: files that reached a darkmux
    /// state destination.
    pub fn leaked_files(&self) -> usize {
        self.under_root.len() + self.under_home.len()
    }

    /// A human-readable census, listing at most `cap` paths per
    /// destination so one badly-behaved target cannot bury the rest.
    pub fn report(&self, cap: usize) -> String {
        let mut out = String::new();
        let mut section = |label: &str, files: &[PathBuf]| {
            out.push_str(&format!("    {label}: {} file(s)\n", files.len()));
            for f in files.iter().take(cap) {
                out.push_str(&format!("      {}\n", f.display()));
            }
            if files.len() > cap {
                out.push_str(&format!("      … and {} more\n", files.len() - cap));
            }
        };
        section("under the pinned state root", &self.under_root);
        section("under <sentinel home>/.darkmux", &self.under_home);
        if !self.audit_records.is_empty() {
            out.push_str("    hash-chained audit records (cannot be removed without \
                          breaking the chain):\n");
            for (p, n) in &self.audit_records {
                out.push_str(&format!("      {n} record(s) in {}\n", p.display()));
            }
        }
        if self.orphan_tempdirs > 0 {
            out.push_str(&format!(
                "    (reported, not asserted) {} orphaned temp director(ies)\n",
                self.orphan_tempdirs
            ));
        }
        out
    }
}

impl StateLeakSentinel {
    /// Create the tree. Nothing is written into it by this call, so a
    /// census taken immediately after is empty by construction.
    pub fn new() -> Self {
        let tmp =
            tempfile::TempDir::new().expect("StateLeakSentinel: could not create a temp root");
        for sub in ["home", "root", "tmp"] {
            std::fs::create_dir_all(tmp.path().join(sub))
                .expect("StateLeakSentinel: could not create the sentinel tree");
        }
        Self { tmp }
    }

    /// The stand-in `$HOME`, which `dirs::home_dir()` resolves to while applied.
    pub fn home(&self) -> PathBuf {
        self.tmp.path().join("home")
    }

    /// The pinned darkmux root. Every `DARKMUX_*` destination points at or
    /// under it.
    pub fn root(&self) -> PathBuf {
        self.tmp.path().join("root")
    }

    /// Point a child at the sentinel: redirect `$HOME`, pin `DARKMUX_HOME` to the root, clear the rest,
    /// and keep the parent's `CARGO_HOME` / `RUSTUP_HOME`. Why: #2717.
    pub fn apply(&self, cmd: &mut std::process::Command) {
        cmd.env("HOME", self.home());
        cmd.env("TMPDIR", self.tmp.path().join("tmp"));
        cmd.env("DARKMUX_HOME", self.root());
        cmd.env(SENTINEL_ROOT_VAR, self.root());
        for (var, _) in PINNED_STATE_VARS.iter().filter(|(v, _)| *v != "DARKMUX_HOME") {
            cmd.env_remove(var);
        }
        for var in CLEARED_STATE_VARS {
            cmd.env_remove(var);
        }
        for var in ["CARGO_HOME", "RUSTUP_HOME"] {
            if let Some(v) = std::env::var_os(var) {
                cmd.env(var, v);
            } else if let Some(home) = dirs::home_dir() {
                let fallback = match var {
                    "CARGO_HOME" => home.join(".cargo"),
                    _ => home.join(".rustup"),
                };
                cmd.env(var, fallback);
            }
        }
    }

    /// Count everything that landed. See [`LeakCensus`].
    pub fn census(&self) -> LeakCensus {
        fn walk(dir: &Path, base: &Path, out: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(t) if t.is_dir() => walk(&path, base, out),
                    Ok(_) => out.push(path.strip_prefix(base).unwrap_or(&path).to_path_buf()),
                    Err(_) => {}
                }
            }
        }

        let mut census = LeakCensus::default();
        let root = self.root();
        walk(&root, &root, &mut census.under_root);
        census.under_root.sort();

        let home_state = self.home().join(".darkmux");
        walk(&home_state, &home_state, &mut census.under_home);
        census.under_home.sort();

        for audit_dir in [root.join("audit"), home_state.join("audit")] {
            let Ok(entries) = std::fs::read_dir(&audit_dir) else { continue };
            let mut found: Vec<(PathBuf, usize)> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .map(|p| {
                    let n = std::fs::read_to_string(&p)
                        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
                        .unwrap_or(0);
                    (p, n)
                })
                .collect();
            found.sort();
            census.audit_records.extend(found);
        }

        census.orphan_tempdirs = std::fs::read_dir(self.tmp.path().join("tmp"))
            .map(|e| e.flatten().count())
            .unwrap_or(0);
        census
    }
}

impl Default for StateLeakSentinel {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for IsolatedState {
    fn drop(&mut self) {
        for (var, prev) in &self.prev {
            // SAFETY: caller holds #[serial_test::serial].
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(var, v),
                    None => std::env::remove_var(var),
                }
            }
        }
    }
}

// Per-process scratch directories that do not accumulate. Why: #2707.

static SCRATCH_DIRS: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeMap<String, PathBuf>>> =
    std::sync::OnceLock::new();

fn scratch_dirs() -> &'static std::sync::Mutex<std::collections::BTreeMap<String, PathBuf>> {
    SCRATCH_DIRS.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()))
}

/// Remove every scratch directory this process registered (`atexit`; statics never drop).
/// `try_lock` so teardown cannot deadlock. Why: #2707.
extern "C" fn remove_registered_scratch_dirs() {
    let Some(registry) = SCRATCH_DIRS.get() else {
        return;
    };
    let Ok(dirs) = registry.try_lock() else {
        return;
    };
    for dir in dirs.values() {
        let _ = crate::paths::remove_out_dir(dir);
    }
}

/// `kill(pid, 0)`: `EPERM` is alive (another user's), only `ESRCH` is gone, anything else
/// counts as alive. Why: #2707.
#[cfg(unix)]
fn pid_is_alive(pid: i32) -> bool {
    // SAFETY: signal 0 delivers nothing, and the caller checks `pid > 0`, so this
    // never addresses a process group (`kill(0, …)`) or every process (`kill(-1, …)`).
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// No portable existence probe off unix, so nothing is swept there.
#[cfg(not(unix))]
fn pid_is_alive(_pid: i32) -> bool {
    true
}

/// Remove `<prefix>-<digits>` directories in the temp root whose owning process is provably gone;
/// never a symlink, our own pid or a non-positive pid. Why: #2707.
fn sweep_dead_siblings(prefix: &str) {
    let me = std::process::id();
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name.strip_prefix(prefix).and_then(|r| r.strip_prefix('-')) else {
            continue;
        };
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = rest.parse::<i32>() else { continue };
        if pid <= 0 || pid as u32 == me || pid_is_alive(pid) {
            continue;
        }
        // A real directory, never a symlink to one. Why: #2158.
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let _ = crate::paths::remove_out_dir(&entry.path());
    }
}

/// `$TMPDIR/<prefix>-<pid>`, created empty, memoized per prefix and removed at exit.
/// Panics on a prefix with anything but ASCII alphanumerics, `-` and `_`. Why: #2707.
pub fn process_scratch_dir(prefix: &str) -> PathBuf {
    assert!(
        !prefix.is_empty()
            && prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "a scratch-dir prefix must be a non-empty run of ASCII alphanumerics, `-` and `_`; \
         got {prefix:?}"
    );

    let mut registry = scratch_dirs().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = registry.get(prefix) {
        return dir.clone();
    }

    static ATEXIT: std::sync::Once = std::sync::Once::new();
    ATEXIT.call_once(|| {
        // SAFETY: the handler only removes paths this process registered, and is registered
        // after `scratch_dirs()` initialized the `OnceLock`, so `SCRATCH_DIRS.get()` is `Some`.
        unsafe {
            libc::atexit(remove_registered_scratch_dirs);
        }
    });

    sweep_dead_siblings(prefix);

    let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
    let _ = crate::paths::remove_out_dir(&dir);
    let _ = std::fs::create_dir_all(&dir);
    registry.insert(prefix.to_string(), dir.clone());
    dir
}

/// Publish the executable `dir/name`, written only when absent or different (#3953). Its staging name never
/// relies on the pid, which test threads and PID namespaces share. Why: #3710.
pub fn publish_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    if std::fs::read_to_string(&path).is_ok_and(|b| b == body) {
        return path;
    }
    let staging = tempfile::tempdir_in(dir).expect("a staging directory beside the stand-in");
    let tmp = staging.path().join(name);
    std::fs::write(&tmp, body).expect("writing an executable stand-in");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("marking it executable");
    }
    std::fs::rename(&tmp, &path).expect("publishing it");
    path
}

/// Set on a test binary that [`rerun_in_own_process`] started. Why: #3100.
pub const OWN_PROCESS_VAR: &str = "DARKMUX_TEST_OWN_PROCESS";

/// Whether this process runs exactly one test (nextest process-per-test or a re-run child). Why: #3100.
pub fn is_own_process() -> bool {
    own_process_from(
        std::env::var_os(OWN_PROCESS_VAR).is_some(),
        std::env::var("NEXTEST_EXECUTION_MODE").ok().as_deref(),
    )
}

fn own_process_from(rerun_child: bool, nextest_mode: Option<&str>) -> bool {
    rerun_child || nextest_mode == Some("process-per-test")
}

/// Run `test` in a process of its own; `true` when the caller should run the body itself.
/// Panics when the child fails or ran anything but one passing test. Why: #3100.
pub fn rerun_in_own_process(test: &str) -> bool {
    if is_own_process() {
        return true;
    }
    // Read directly, not through `is_own_process`: a re-run child would re-run itself forever.
    assert!(
        std::env::var_os(OWN_PROCESS_VAR).is_none(),
        "`{test}` is already a re-run child and must never start another"
    );
    let exe = std::env::current_exe().expect("the running test binary has a path");
    let out = std::process::Command::new(exe)
        .args([test, "--exact", "--test-threads=1"])
        .env(OWN_PROCESS_VAR, "1")
        .output()
        .expect("re-running the test binary for one test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && ran_exactly_one_passing_test(&stdout),
        "`{test}` failed in its own process ({}):\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// Whether a libtest run's summary line says one test ran and passed.
fn ran_exactly_one_passing_test(stdout: &str) -> bool {
    stdout.lines().any(|l| l.starts_with("test result: ok. 1 passed; 0 failed;"))
}

/// The libtest name of the test function a macro expanded in. Why: #3100.
#[doc(hidden)]
pub fn test_name_from_marker(marker: &str) -> String {
    let path = marker.rsplit_once("::").map_or(marker, |(p, _)| p);
    let path = path.split_once("::").map_or(path, |(_, rest)| rest);
    path.split("::").filter(|s| *s != "{{closure}}").collect::<Vec<_>>().join("::")
}

/// Make the rest of this test run in a process of its own. Why: #3100.
#[macro_export]
macro_rules! run_in_own_process {
    () => {{
        fn own_process_marker() {}
        let test = $crate::test_isolation::test_name_from_marker(::std::any::type_name_of_val(&own_process_marker));
        if !$crate::test_isolation::rerun_in_own_process(&test) {
            return;
        }
    }};
}

#[cfg(test)]
mod tests {
    /// Threads share a pid, as two tests in PID namespaces of their own do.
    #[test]
    fn concurrent_first_publishes_of_one_executable_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let body = "#!/bin/sh\nexit 7\n";
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    super::publish_executable(dir.path(), "fake", body);
                });
            }
        });
        let fake = dir.path().join("fake");
        assert_eq!(std::process::Command::new(&fake).status().unwrap().code(), Some(7));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "nothing is left beside it");
    }

    #[test]
    fn a_marker_path_names_the_enclosing_test() {
        assert_eq!(
            super::test_name_from_marker("darkmux_crew::scheduler::tests::the_test::own_process_marker"),
            "scheduler::tests::the_test"
        );
        assert_eq!(
            super::test_name_from_marker("cli::the_test::{{closure}}::own_process_marker"),
            "the_test"
        );
        fn own_process_marker() {}
        assert_eq!(
            super::test_name_from_marker(std::any::type_name_of_val(&own_process_marker)),
            "test_isolation::tests::a_marker_path_names_the_enclosing_test"
        );
    }

    #[test]
    fn only_a_rerun_child_or_process_per_test_is_its_own_process() {
        assert!(super::own_process_from(true, None));
        assert!(super::own_process_from(false, Some("process-per-test")));
        assert!(!super::own_process_from(false, None));
        assert!(!super::own_process_from(false, Some("something-else")));
    }

    #[test]
    fn a_run_that_matched_no_test_is_not_a_pass() {
        assert!(super::ran_exactly_one_passing_test(
            "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.01s\n"
        ));
        assert!(!super::ran_exactly_one_passing_test(
            "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 0.00s\n"
        ));
    }

    #[test]
    fn the_macro_runs_the_body_only_in_a_process_of_its_own() {
        crate::run_in_own_process!();
        assert!(super::is_own_process(), "the body ran in a shared process");
    }

    #[test]
    #[cfg(unix)]
    fn a_rerun_runs_the_body_in_a_child_and_the_parent_skips_it() {
        let probe = |pid: u32| std::env::temp_dir().join(format!("darkmux-own-process-probe-{pid}"));
        if std::env::var_os(super::OWN_PROCESS_VAR).is_some() {
            std::fs::write(probe(std::os::unix::process::parent_id()), "ran").unwrap();
            return;
        }
        let name = "test_isolation::tests::a_rerun_runs_the_body_in_a_child_and_the_parent_skips_it";
        if std::env::var("NEXTEST_EXECUTION_MODE").as_deref() == Ok("process-per-test") {
            assert!(super::rerun_in_own_process(name), "nextest already isolates the test: run the body here");
            return;
        }
        assert!(!super::is_own_process(), "plain cargo test shares the process");
        let sentinel = probe(std::process::id());
        let _ = std::fs::remove_file(&sentinel);
        assert!(!super::rerun_in_own_process(name), "the parent must not run the body itself");
        let ran = std::fs::read_to_string(&sentinel);
        let _ = std::fs::remove_file(&sentinel);
        assert_eq!(ran.ok().as_deref(), Some("ran"), "the re-run never ran the body");
    }

    #[test]
    #[cfg(unix)]
    fn with_both_signals_cleared_the_process_is_shared_and_a_child_runs_the_body() {
        crate::run_in_own_process!();
        std::env::remove_var("NEXTEST_EXECUTION_MODE");
        std::env::remove_var(super::OWN_PROCESS_VAR);
        assert!(!super::is_own_process(), "with neither signal the process is shared");
        let sentinel = std::env::temp_dir().join(format!("darkmux-own-process-probe-{}", std::process::id()));
        let _ = std::fs::remove_file(&sentinel);
        let child = "test_isolation::tests::a_rerun_runs_the_body_in_a_child_and_the_parent_skips_it";
        assert!(!super::rerun_in_own_process(child), "a shared process must hand the body to a child");
        let ran = std::fs::read_to_string(&sentinel);
        let _ = std::fs::remove_file(&sentinel);
        assert_eq!(ran.ok().as_deref(), Some("ran"), "the child never ran the body");
    }

    /// The macros that re-run a test in a process of its own (`dispatch_boundary.rs`'s `own_process!`
    /// adds `--nocapture`).
    const OWN_PROCESS_MACROS: &[&str] = &["run_in_own_process!()", "own_process!()"];

    const RAISERS: &[&str] = &[
        "mark_interrupted(",
        "raise_for_test(",
        "simulate_sigint_for_test(",
        "simulate_sigterm_for_test(",
        "simulate_sighup_for_test(",
        "on_sigint(",
        "on_sigterm(",
        "on_sighup(",
        "reap_dispatch_children_on_shutdown(",
        "reap_on_host_shutdown(",
        "mark_bound_fired(",
        "mark_bound_exceeded(",
        " arm();",
        "launch_guard::arm();",
        "= arm();",
    ];

    /// A body ends at the fn line's own indentation followed by `}`, or at the next test attribute.
    fn test_fns(src: &str) -> Vec<(String, String)> {
        let lines: Vec<&str> = src.lines().collect();
        let mut out = Vec::new();
        let mut pending = false;
        for (i, line) in lines.iter().enumerate() {
            let t = line.trim_start();
            if is_test_attr(t) {
                pending = true;
                continue;
            }
            let Some(sig) = t.strip_prefix("async fn ").or_else(|| t.strip_prefix("fn ")).filter(|_| pending) else {
                continue;
            };
            pending = false;
            let close = format!("{}}}", &line[..line.len() - t.len()]);
            let body: Vec<&str> = lines[i..]
                .iter()
                .take_while(|l| **l != close && !is_test_attr(l.trim_start()))
                .copied()
                .collect();
            out.push((sig.split('(').next().unwrap_or_default().to_string(), body.join("\n")));
        }
        out
    }

    fn is_test_attr(trimmed: &str) -> bool {
        trimmed.starts_with("#[test]") || trimmed.starts_with("#[tokio::test")
    }

    #[test]
    fn a_misindented_body_does_not_swallow_the_next_test() {
        let src = "    #[test]\n    fn raises() {\n        mark_interrupted();\n}\n    #[test]\n    fn isolated() {\n        run_in_own_process!();\n    }\n";
        let fns = test_fns(src);
        assert_eq!(fns.len(), 2, "{fns:?}");
        assert!(fns[0].1.contains("mark_interrupted(") && !fns[0].1.contains("run_in_own_process!()"), "{fns:?}");
    }

    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && p.file_name().is_some_and(|n| n != "target") {
                rust_files(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// Why: #3100.
    #[test]
    fn every_test_that_raises_the_interrupt_flag_runs_in_its_own_process() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        for dir in ["src", "tests"] {
            rust_files(&root.join(dir), &mut files);
        }
        for krate in std::fs::read_dir(root.join("crates")).unwrap().flatten() {
            rust_files(&krate.path().join("src"), &mut files);
            rust_files(&krate.path().join("tests"), &mut files);
        }
        assert!(files.len() > 100, "the scan found only {} files under {}", files.len(), root.display());
        let this_file = std::path::Path::new(file!()).file_name().unwrap();
        let mut raising = 0;
        let mut offenders = Vec::new();
        for f in files.iter().filter(|f| f.file_name() != Some(this_file)) {
            let src = std::fs::read_to_string(f).unwrap_or_default();
            for (name, body) in test_fns(&src) {
                if RAISERS.iter().any(|r| body.contains(r)) {
                    raising += 1;
                    if !OWN_PROCESS_MACROS.iter().any(|m| body.contains(m)) {
                        offenders.push(format!("{}: {name}", f.display()));
                    }
                }
            }
        }
        assert!(raising >= 10, "the scan saw only {raising} raising tests; it has stopped finding them");
        assert!(
            offenders.is_empty(),
            "these tests raise the process-wide interrupt flag without `run_in_own_process!()`:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn every_retired_env_var_is_cleared() {
        for var in crate::config::RETIRED_SETTINGS.iter().filter_map(|r| r.env) {
            assert!(CLEARED_STATE_VARS.contains(&var), "{var} is retired but not cleared by the isolation guard");
        }
    }

    use super::*;

    /// Why: #2698.
    #[test]
    #[serial_test::serial]
    fn the_budget_guard_restores_what_it_displaced() {
        const VAR: &str = "DARKMUX_INACTIVITY_TIMEOUT_SECONDS";
        let ambient = std::env::var_os(VAR);

        // Shape 1: it displaced a value.
        // SAFETY: #[serial].
        unsafe { std::env::set_var(VAR, "4242") };
        {
            let _b = InactivityBudget::seconds(600);
            assert_eq!(std::env::var(VAR).as_deref(), Ok("600"), "the pin must take effect");
        }
        assert_eq!(
            std::env::var(VAR).as_deref(),
            Ok("4242"),
            "the displaced value must come back"
        );

        {
            let _b = InactivityBudget::unset();
            assert!(
                std::env::var_os(VAR).is_none(),
                "unset() must reach the built-in default tier by REMOVING the override"
            );
        }
        assert_eq!(
            std::env::var(VAR).as_deref(),
            Ok("4242"),
            "unset() must restore the value it removed"
        );

        // Shape 3: it displaced nothing, so the variable must be removed again.
        // SAFETY: #[serial].
        unsafe { std::env::remove_var(VAR) };
        {
            let _b = InactivityBudget::seconds(7);
            assert_eq!(std::env::var(VAR).as_deref(), Ok("7"));
        }
        assert!(
            std::env::var_os(VAR).is_none(),
            "a variable that was UNSET must be unset again — a leaked budget pin becomes the \
             threshold every later test in this process is measured against"
        );

        // SAFETY: #[serial].
        unsafe {
            match ambient {
                Some(v) => std::env::set_var(VAR, v),
                None => std::env::remove_var(VAR),
            }
        }
    }

    /// Why: #2710.
    #[test]
    fn neutralize_state_vars_removes_every_variable_in_both_lists() {
        use std::ffi::OsStr;

        let mut cmd = std::process::Command::new("/nonexistent-never-spawned");
        cmd.env("DARKMUX_HOME", "/darkmux-sentinel-home");
        cmd.env("DARKMUX_AUDIT_DIR", "/darkmux-sentinel-audit");
        neutralize_state_vars(&mut cmd);

        let envs: std::collections::BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        for (var, _) in PINNED_STATE_VARS {
            assert_eq!(
                envs.get(OsStr::new(*var)),
                Some(&None),
                "{var} is a darkmux write destination; a spawn that leaves it to be inherited \
                 points the child at whatever the ambient shell names — the operator's own \
                 tree in an ordinary terminal"
            );
        }
        for var in CLEARED_STATE_VARS {
            assert_eq!(
                envs.get(OsStr::new(*var)),
                Some(&None),
                "{var}'s PRESENCE changes behavior, so an inherited value is not merely a \
                 misplaced write. DARKMUX_AUDIT_DIR is the sharp one: it turns the \
                 hash-chained audit sink on, and chained records cannot be removed without \
                 breaking the chain."
            );
        }
    }

    /// A `.env` after the call survives it.
    #[test]
    fn a_pin_applied_after_the_call_survives_it() {
        use std::ffi::OsStr;

        let mut cmd = std::process::Command::new("/nonexistent-never-spawned");
        neutralize_state_vars(&mut cmd);
        cmd.env("DARKMUX_HOME", "/pinned-after");

        let envs: std::collections::BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(OsStr::new("DARKMUX_HOME")),
            Some(&Some(OsStr::new("/pinned-after"))),
            "a pin applied after neutralize_state_vars must win — the documented idiom is \
             `neutralize, then pin`, and it only works if Command applies calls in order"
        );
    }

    #[test]
    fn the_pinned_and_cleared_sets_do_not_overlap() {
        for (var, _) in PINNED_STATE_VARS {
            assert!(
                !CLEARED_STATE_VARS.contains(var),
                "{var} is both pinned and cleared; pick one"
            );
        }
    }

    /// Every pinned variable resolves under the guard's root, at its subpath.
    #[test]
    #[serial_test::serial]
    fn every_pinned_variable_points_under_the_isolated_root() {
        let real = dirs::home_dir().map(|h| h.join(".darkmux"));
        let state = IsolatedState::new();
        for (var, subpath) in PINNED_STATE_VARS {
            let value = std::env::var_os(var)
                .unwrap_or_else(|| panic!("{var} is listed in PINNED_STATE_VARS but was not set"));
            let path = PathBuf::from(value);
            assert!(
                path.starts_with(state.path()),
                "{var} must resolve under the isolated root, got {}",
                path.display()
            );
            let expected =
                if subpath.is_empty() { state.path().to_path_buf() } else { state.join(subpath) };
            assert_eq!(path, expected, "{var} must pin to its documented subpath");
            if let Some(real) = real.as_ref() {
                assert!(
                    !path.starts_with(real),
                    "{var} pinned into the operator's real tree: {}",
                    path.display()
                );
            }
        }
    }

    /// A cleared variable is absent (`DARKMUX_AUDIT_DIR` set at all turns the audit sink on).
    #[test]
    #[serial_test::serial]
    fn every_cleared_variable_is_absent_while_the_guard_lives() {
        let saved: Vec<(&str, Option<OsString>)> =
            CLEARED_STATE_VARS.iter().map(|v| (*v, std::env::var_os(v))).collect();
        // SAFETY: #[serial]. Give each one a value first, so "absent" is a
        // real observation rather than a coincidence of the ambient shell.
        unsafe {
            for var in CLEARED_STATE_VARS {
                std::env::set_var(var, "/darkmux-sentinel-cleared");
            }
        }
        {
            let _state = IsolatedState::new();
            for var in CLEARED_STATE_VARS {
                assert!(
                    std::env::var_os(var).is_none(),
                    "{var} is listed in CLEARED_STATE_VARS but survived the guard"
                );
            }
        }
        // SAFETY: #[serial].
        unsafe {
            for (var, prev) in saved {
                match prev {
                    Some(v) => std::env::set_var(var, v),
                    None => std::env::remove_var(var),
                }
            }
        }
    }

    /// Why: #2736.
    #[test]
    #[serial_test::serial]
    fn the_isolation_guard_clears_redis_url_and_fleet_snapshot_file() {
        let saved_redis = std::env::var_os("DARKMUX_REDIS_URL");
        let saved_snapshot = std::env::var_os("DARKMUX_FLEET_SNAPSHOT_FILE");
        // SAFETY: #[serial].
        unsafe {
            std::env::set_var("DARKMUX_REDIS_URL", "redis://127.0.0.1:6379/0");
            std::env::set_var("DARKMUX_FLEET_SNAPSHOT_FILE", "/tmp/darkmux-sentinel-snapshot.json");
        }
        {
            let _state = IsolatedState::new();
            assert!(
                std::env::var_os("DARKMUX_REDIS_URL").is_none(),
                "DARKMUX_REDIS_URL survived the guard — a guarded test/process can still \
                 address a real, live Redis instance (#2736 item 2)"
            );
            assert!(
                std::env::var_os("DARKMUX_FLEET_SNAPSHOT_FILE").is_none(),
                "DARKMUX_FLEET_SNAPSHOT_FILE survived the guard — a guarded process can still \
                 read a stale or foreign fleet-snapshot handoff instead of the live path it \
                 thinks it is exercising (#2736 item 2)"
            );
        }
        // SAFETY: #[serial].
        unsafe {
            match saved_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
            match saved_snapshot {
                Some(v) => std::env::set_var("DARKMUX_FLEET_SNAPSHOT_FILE", v),
                None => std::env::remove_var("DARKMUX_FLEET_SNAPSHOT_FILE"),
            }
        }
    }

    /// Why: #2698.
    #[test]
    #[serial_test::serial]
    fn every_touched_variable_is_restored_exactly() {
        const HAD_VALUE: &str = "DARKMUX_FLOWS_DIR";
        const WAS_UNSET: &str = "DARKMUX_MODS_DIR";
        const CLEARED_WITH_VALUE: &str = "DARKMUX_AUDIT_DIR";

        let saved: Vec<(&str, Option<OsString>)> = [HAD_VALUE, WAS_UNSET, CLEARED_WITH_VALUE]
            .iter()
            .map(|v| (*v, std::env::var_os(v)))
            .collect();

        // SAFETY: #[serial].
        unsafe {
            std::env::set_var(HAD_VALUE, "/darkmux-sentinel-flows");
            std::env::remove_var(WAS_UNSET);
            std::env::set_var(CLEARED_WITH_VALUE, "/darkmux-sentinel-audit");
        }

        {
            let state = IsolatedState::new();
            assert!(
                PathBuf::from(std::env::var(HAD_VALUE).unwrap()).starts_with(state.path()),
                "a pinned variable must resolve under the isolated root while the guard lives"
            );
            assert!(
                PathBuf::from(std::env::var(WAS_UNSET).unwrap()).starts_with(state.path()),
                "a pinned variable is pinned whether or not it had a previous value"
            );
            assert!(
                std::env::var_os(CLEARED_WITH_VALUE).is_none(),
                "a cleared variable must be REMOVED while the guard lives — \
                 DARKMUX_AUDIT_DIR's presence is what enables the audit sink"
            );
        }

        assert_eq!(
            std::env::var_os(HAD_VALUE).as_deref(),
            Some(std::ffi::OsStr::new("/darkmux-sentinel-flows")),
            "the displaced value must come back byte-for-byte"
        );
        assert!(
            std::env::var_os(WAS_UNSET).is_none(),
            "a variable that was UNSET must be removed again, not left as an empty string"
        );
        assert_eq!(
            std::env::var_os(CLEARED_WITH_VALUE).as_deref(),
            Some(std::ffi::OsStr::new("/darkmux-sentinel-audit")),
            "a cleared variable's displaced value must come back too"
        );

        // SAFETY: #[serial]. Put the ambient environment back.
        unsafe {
            for (var, prev) in saved {
                match prev {
                    Some(v) => std::env::set_var(var, v),
                    None => std::env::remove_var(var),
                }
            }
        }
    }

    /// Why: #2717.
    #[test]
    #[serial_test::serial]
    fn the_sentinel_home_is_what_dirs_home_dir_resolves_to() {
        let sentinel = StateLeakSentinel::new();
        let prev = std::env::var_os("HOME");
        // SAFETY: #[serial].
        unsafe { std::env::set_var("HOME", sentinel.home()) };
        let observed = dirs::home_dir();
        // SAFETY: #[serial]. Restore before asserting, so a failure does
        // not leave every later test in this process under the sentinel.
        unsafe {
            match prev {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
        assert_eq!(
            observed.as_deref(),
            Some(sentinel.home().as_path()),
            "dirs::home_dir() must follow $HOME; the execution-side leak check counts \
             <home>/.darkmux, and if home_dir() resolved elsewhere that count would be \
             structurally zero while the operator's real tree took the writes"
        );
    }

    #[test]
    fn an_untouched_sentinel_censuses_as_empty() {
        let sentinel = StateLeakSentinel::new();
        let census = sentinel.census();
        assert_eq!(census.leaked_files(), 0, "a fresh sentinel must start empty");
        assert!(census.audit_records.is_empty());
    }

    /// The census sees both destinations and sizes the audit chain by record.
    #[test]
    fn the_census_counts_both_destinations_and_sizes_the_audit_chain() {
        let sentinel = StateLeakSentinel::new();
        let root = sentinel.root();
        std::fs::create_dir_all(root.join("flows")).unwrap();
        std::fs::write(root.join("flows/2026-01-01.jsonl"), "a\nb\n").unwrap();
        std::fs::create_dir_all(root.join("findings/sess/1")).unwrap();
        std::fs::write(root.join("findings/sess/1/finding.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("audit")).unwrap();
        std::fs::write(root.join("audit/2026-01-01.jsonl"), "r1\nr2\nr3\n").unwrap();
        let home_state = sentinel.home().join(".darkmux");
        std::fs::create_dir_all(&home_state).unwrap();
        std::fs::write(home_state.join("fleet.json"), "{}").unwrap();

        let census = sentinel.census();
        assert_eq!(
            census.under_root.len(),
            3,
            "the root half of the census missed a file: {:?}",
            census.under_root
        );
        assert_eq!(
            census.under_home,
            vec![PathBuf::from("fleet.json")],
            "the $HOME half of the census is the one that catches a write which ignores \
             the pinned variables entirely"
        );
        assert_eq!(census.leaked_files(), 4);
        assert_eq!(
            census.audit_records.iter().map(|(_, n)| *n).sum::<usize>(),
            3,
            "the audit chain is reported by RECORD count — it is append-only and chained, \
             so a fabricated record cannot be removed without breaking the chain"
        );
        assert!(census.report(10).contains("fleet.json"));
    }

    /// `apply` pins only the root and clears every variable that outranks it. Why: #2717.
    #[test]
    fn apply_pins_only_the_root_and_clears_every_variable_that_outranks_it() {
        use std::ffi::OsStr;

        let sentinel = StateLeakSentinel::new();
        let mut cmd = std::process::Command::new("/nonexistent-never-spawned");
        cmd.env("DARKMUX_CREW_DIR", "/darkmux-sentinel-crew");
        cmd.env("DARKMUX_AUDIT_DIR", "/darkmux-sentinel-audit");
        sentinel.apply(&mut cmd);
        let envs: std::collections::BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();

        assert_eq!(
            envs.get(OsStr::new("HOME")).copied().flatten(),
            Some(sentinel.home().as_os_str()),
            "the census counts <home>/.darkmux, so $HOME has to move"
        );
        assert_eq!(
            envs.get(OsStr::new("DARKMUX_HOME")).copied().flatten(),
            Some(sentinel.root().as_os_str()),
            "the root is the ONE pin — every default derives from it, and a test's own \
             pin still overrides it"
        );
        for (var, _) in PINNED_STATE_VARS.iter().filter(|(v, _)| *v != "DARKMUX_HOME") {
            assert_eq!(
                envs.get(OsStr::new(*var)),
                Some(&None),
                "{var} outranks the root or derives from it; pinning it would override \
                 every per-test guard in the target with one shared value and make \
                 correctly-isolated tests collide"
            );
        }
        for var in CLEARED_STATE_VARS {
            assert_eq!(
                envs.get(OsStr::new(*var)),
                Some(&None),
                "{var} must be removed. DARKMUX_AUDIT_DIR is the one worth stating: its \
                 presence enables the hash-chained sink, and pinning it would bind the \
                 whole binary's memoized default sink before any test runs (#2730)"
            );
        }
        assert!(
            envs.get(OsStr::new("CARGO_HOME")).copied().flatten().is_some(),
            "CARGO_HOME must be re-pinned outside the sentinel, or cargo's own registry \
             lands in the census and buries the signal"
        );
    }


    /// Remove a set of temp-root fixtures however the test ends.
    struct TempFixtures(Vec<PathBuf>);

    impl TempFixtures {
        fn dir(&mut self, path: PathBuf) -> PathBuf {
            std::fs::create_dir_all(&path).unwrap();
            self.0.push(path.clone());
            path
        }

        fn track(&mut self, path: PathBuf) -> PathBuf {
            self.0.push(path.clone());
            path
        }
    }

    impl Drop for TempFixtures {
        fn drop(&mut self) {
            for path in &self.0 {
                // `remove_dir_all` does not follow a symlink, and a planted one has to go too.
                if std::fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false)
                {
                    let _ = std::fs::remove_file(path);
                } else {
                    let _ = std::fs::remove_dir_all(path);
                }
            }
        }
    }

    fn unique_prefix(label: &str) -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        format!("darkmux-scratch-selftest-{label}-{}", N.fetch_add(1, Ordering::Relaxed))
    }

    #[test]
    #[serial_test::serial]
    fn the_scratch_dir_exists_and_is_actually_writable() {
        let prefix = unique_prefix("writable");
        let dir = process_scratch_dir(&prefix);

        assert!(
            dir.starts_with(std::env::temp_dir()),
            "the scratch dir must live under the temp root, got {}",
            dir.display()
        );
        assert_eq!(
            dir.file_name().and_then(|n| n.to_str()),
            Some(format!("{prefix}-{}", std::process::id()).as_str()),
            "the name is `<prefix>-<pid>` — the five call sites this replaces all built that \
             name by hand, and downstream fixtures were written against it"
        );
        assert!(dir.is_dir(), "the scratch dir must exist on disk, not merely be named");

        let probe = dir.join("probe.jsonl");
        std::fs::write(&probe, b"{}\n").expect("the scratch dir must accept a write");
        assert_eq!(std::fs::read(&probe).unwrap(), b"{}\n");
    }

    #[test]
    #[serial_test::serial]
    fn the_scratch_dir_is_memoized_per_prefix() {
        let a = unique_prefix("memo");
        let b = unique_prefix("memo");

        assert_eq!(
            process_scratch_dir(&a),
            process_scratch_dir(&a),
            "repeated calls with one prefix must return the same directory — the flow sink \
             resolves this per record write"
        );
        assert_ne!(
            process_scratch_dir(&a),
            process_scratch_dir(&b),
            "two prefixes must not share a directory"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_recycled_pids_leftovers_are_cleared_rather_than_reused() {
        let prefix = unique_prefix("recycled");
        let planted =
            std::env::temp_dir().join(format!("{prefix}-{}", std::process::id())).join("stale");
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(planted.join("old.jsonl"), b"records from a dead process\n").unwrap();

        let dir = process_scratch_dir(&prefix);

        assert!(dir.is_dir());
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "a directory handed out with a previous process's records still in it would make \
             a test read another run's data as its own"
        );
    }

    /// `pid 1` is the live case: it answers `EPERM`, the branch a naive `== 0` check gets wrong.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn the_sweep_removes_a_dead_pids_dir_and_spares_a_live_ones() {
        let prefix = unique_prefix("sweep");
        let tmp = std::env::temp_dir();

        let reaped = || {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .spawn()
                .expect("spawning a throwaway child");
            let pid = child.id();
            child.wait().expect("reaping the throwaway child");
            pid
        };
        let dead_pid = reaped();
        let planted_pid = reaped();

        let mut fixtures = TempFixtures(Vec::new());
        let dead_dir = fixtures.dir(tmp.join(format!("{prefix}-{dead_pid}")));
        let live_dir = fixtures.dir(tmp.join(format!("{prefix}-1")));
        // `<prefix>-+<dead pid>`: `"+123".parse::<i32>()` is 123, so only the all-digits check spares it.
        let signed_dead_dir = fixtures.dir(tmp.join(format!("{prefix}-+{dead_pid}")));

        // A symlink wearing a dead pid's name. Why: #2158.
        let victim = fixtures.dir(tmp.join(format!("{prefix}-victim-{planted_pid}")));
        std::fs::write(victim.join("precious.txt"), b"do not delete\n").unwrap();
        let planted = fixtures.track(tmp.join(format!("{prefix}-{planted_pid}")));
        std::os::unix::fs::symlink(&victim, &planted).unwrap();

        assert!(!pid_is_alive(dead_pid as i32), "sanity: the reaped child must read as gone");
        assert!(
            pid_is_alive(1),
            "sanity: pid 1 must read as alive — it answers EPERM, not 0, and treating EPERM \
             as 'gone' would delete a live process's scratch dir"
        );

        process_scratch_dir(&prefix);

        assert!(
            !dead_dir.exists(),
            "the dead process's directory must be swept: {}",
            dead_dir.display()
        );
        assert!(
            live_dir.is_dir(),
            "a live process's directory must be left alone: {}",
            live_dir.display()
        );
        assert!(
            signed_dead_dir.is_dir(),
            "the name must be EXACTLY `<prefix>-<digits>`; a `+`-signed tail parses as a pid \
             but is not a name this helper writes: {}",
            signed_dead_dir.display()
        );

        assert!(
            std::fs::symlink_metadata(&planted).unwrap().file_type().is_symlink(),
            "a symlink at a dead pid's name must be left exactly as it was, never followed"
        );
        assert!(
            victim.join("precious.txt").exists(),
            "the symlink's target must be untouched — nothing was ever deleted through it"
        );
    }

    #[test]
    #[serial_test::serial]
    fn the_sweep_spares_names_that_merely_begin_with_the_prefix() {
        let prefix = unique_prefix("exactness");
        let tmp = std::env::temp_dir();
        let mut fixtures = TempFixtures(Vec::new());

        let suffixed = fixtures.dir(tmp.join(format!("{prefix}-1-keepme")));
        let extended = fixtures.dir(tmp.join(format!("{prefix}extra-1")));
        let worded = fixtures.dir(tmp.join(format!("{prefix}-notapid")));

        process_scratch_dir(&prefix);

        for d in [&suffixed, &extended, &worded] {
            assert!(d.is_dir(), "the sweep must not touch {}", d.display());
        }
    }

    /// `atexit` firing is not observable from inside the process, so this calls the handler directly.
    #[test]
    #[serial_test::serial]
    fn the_exit_handler_removes_every_registered_directory() {
        let prefix = unique_prefix("atexit");
        let dir = process_scratch_dir(&prefix);
        std::fs::write(dir.join("some.jsonl"), b"{}\n").unwrap();
        assert!(dir.is_dir(), "sanity: the directory exists before the handler runs");

        remove_registered_scratch_dirs();

        assert!(
            !dir.exists(),
            "the exit handler must remove a registered directory and everything under it: {}",
            dir.display()
        );
    }

    #[test]
    fn a_path_bearing_prefix_is_refused() {
        for bad in ["", "../escape", "with/slash", "with space"] {
            let err = std::panic::catch_unwind(|| process_scratch_dir(bad)).unwrap_err();
            let msg = err
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            assert!(
                msg.contains("scratch-dir prefix"),
                "a refused prefix must say why; got {msg:?} for {bad:?}"
            );
        }
    }
}
