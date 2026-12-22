//! Runs real release-binary daemons and reaps them even when the test process is killed. Why: #2716.
//! Test binaries share one release build through a file lock. Why: #1291.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::e2e::fixture_port::{listener_pids, pick_fixture_port};
use crate::e2e::fixture_reaper::FixtureGroup;
use crate::e2e::mock_lmstudio::MockLmStudio;

const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(15);
const REDIS_READY_TIMEOUT: Duration = Duration::from_secs(10);

/// A startup death is almost always a lost port. Why: #2898.
const FIXTURE_START_ATTEMPTS: usize = 4;

enum StartFailure {
    /// It exited during startup: retry on a fresh port.
    Exited(String),
    /// It is running but never answered, or it could not be recorded:
    /// not a port problem, so no retry.
    Other(String),
}

/// Notices a fixture that exits while it waits, instead of polling a port something else took. Why: #2898.
fn start_fixture(
    child: &mut Child,
    port: u16,
    fixtures: &mut FixtureGroup,
    timeout: Duration,
    log: &std::path::Path,
    mut ready: impl FnMut() -> bool,
) -> Result<(), StartFailure> {
    let exited = |child: &mut Child| -> Option<String> {
        match child.try_wait() {
            Ok(Some(status)) => Some(format!("exited ({status}) during startup; {}", log_tail(log))),
            _ => None,
        }
    };
    if let Err(e) = fixtures.register(child) {
        return Err(match exited(child) {
            Some(why) => StartFailure::Exited(why),
            None => StartFailure::Other(e),
        });
    }
    // Registered from here on, so a death must also remove its registry entry.
    let mut died = |child: &mut Child, why: String| -> StartFailure {
        match fixtures.forget(child.id()) {
            Ok(()) => StartFailure::Exited(why),
            Err(e) => StartFailure::Other(format!("{why}; and then {e}")),
        }
    };
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(why) = exited(child) {
            return Err(died(child, why));
        }
        // Ready means this child answers: another fixture may hold the port. Why: #2898.
        if ready() && listener_pids(port).contains(&child.id()) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(match exited(child) {
        Some(why) => died(child, why),
        None => StartFailure::Other(format!("did not answer within {timeout:?}; {}", log_tail(log))),
    })
}

fn log_tail(path: &std::path::Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().rev().take(4).collect();
            if lines.is_empty() {
                format!("{} is empty", path.display())
            } else {
                format!("{} ends: {}", path.display(), lines.into_iter().rev().collect::<Vec<_>>().join(" | "))
            }
        }
        Err(e) => format!("no log at {} ({e})", path.display()),
    }
}

/// Once per process here, and across test binaries through the file lock below. Why: #1291.
fn build_darkmux_release() -> Result<(), String> {
    static BUILD_RESULT: OnceLock<Mutex<Option<Result<(), String>>>> = OnceLock::new();
    let cell = BUILD_RESULT.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().expect("build-result mutex");
    if let Some(r) = guard.as_ref() {
        return r.clone();
    }
    let result = build_darkmux_release_uncached();
    *guard = Some(result.clone());
    result
}

fn build_darkmux_release_uncached() -> Result<(), String> {
    if std::env::var_os("DARKMUX_E2E_BIN").is_some() {
        return Ok(()); // caller-provided binary; nothing to build.
    }
    #[cfg(unix)]
    {
        run_release_build_locked()
    }
    #[cfg(not(unix))]
    {
        run_cargo_build_release()
    }
}

/// Why: #1291.
#[cfg(unix)]
fn run_release_build_locked() -> Result<(), String> {
    let lock_path = resolved_target_dir().join(".e2e-release-build.lock");
    darkmux_types::flock::with_locked_file(&lock_path, |_file| {
        run_cargo_build_release().map_err(anyhow::Error::msg)
    })
    .map_err(|e| e.to_string())
}

fn run_cargo_build_release() -> Result<(), String> {
    let out = Command::new("cargo")
        .args(["build", "--release", "--bin", "darkmux"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!(
            "cargo build --release failed: exit={:?}",
            o.status.code()
        )),
        Err(e) => Err(format!("cargo build --release spawn failed: {e}")),
    }
}

pub struct FleetNode {
    pub machine_id: String,
    pub daemon_port: u16,
    /// Never unset: the release binary would resolve the operator's real root. Why: #2184.
    pub home_dir: PathBuf,
    /// Some paths resolve from the home and ignore the darkmux root, so a node needs both. Any set override
    /// still wins over the home, so those are cleared separately. Why: #2710.
    pub process_home: PathBuf,
    pub flows_dir: PathBuf,
    pub fleet_file: PathBuf,
    pub crew_root: PathBuf,
    pub redis_url: String,
    /// `Some` when Redis is shared: each harness then writes its own stream. Why: #2727.
    pub redis_stream: Option<String>,
    #[allow(dead_code)] // consumed by Wave-E.2+ scenarios
    pub lmstudio_base_url: String,
    daemon: Child,
}

impl FleetNode {
    /// Every pin lives here, the one place all callers go through; without it the child resolves the operator's
    /// real root. Why: #2184, #2710.
    pub fn cmd(&self) -> Command {
        let mut cmd = darkmux_release_cmd();
        cmd.env("HOME", &self.process_home)
            .env("DARKMUX_HOME", &self.home_dir)
            .env("DARKMUX_MACHINE_ID", &self.machine_id)
            .env("DARKMUX_REDIS_URL", &self.redis_url)
            .env("DARKMUX_FLOWS_DIR", &self.flows_dir)
            .env("DARKMUX_FLEET_FILE", &self.fleet_file);
        // Must match the daemon's stream, or one node's records split in two. Why: #2727.
        if let Some(stream) = &self.redis_stream {
            cmd.env("DARKMUX_REDIS_STREAM", stream);
        }
        cmd
    }

    #[allow(dead_code)]
    pub fn is_alive(&mut self) -> bool {
        matches!(self.daemon.try_wait(), Ok(None))
    }

    pub fn daemon_pid(&self) -> u32 {
        self.daemon.id()
    }

    /// Called before the watchdog stands down, so no daemon is left unguarded. Why: #2716.
    pub fn kill_daemon(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

impl Drop for FleetNode {
    fn drop(&mut self) {
        self.kill_daemon();
    }
}

#[cfg(test)]
mod darkmux_home_isolation_tests {
    use super::*;

    /// Why: #2184.
    #[test]
    fn cmd_always_sets_darkmux_home_scoped_under_the_node_dir() {
        let daemon = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawning throwaway child for the test node");

        let node_dir = std::env::temp_dir().join("darkmux-2184-cmd-home-test");
        let home_dir = node_dir.join("home");
        let process_home = node_dir.join("process-home");
        let node = FleetNode {
            machine_id: "node-a".to_string(),
            daemon_port: 0,
            home_dir: home_dir.clone(),
            process_home: process_home.clone(),
            flows_dir: node_dir.join("flows"),
            fleet_file: node_dir.join("fleet.json"),
            crew_root: home_dir.clone(),
            redis_url: "redis://127.0.0.1:0".to_string(),
            redis_stream: None,
            lmstudio_base_url: "http://127.0.0.1:0".to_string(),
            daemon,
        };

        let cmd = node.cmd();
        let env_var = |name: &str| {
            cmd.get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new(name))
                .and_then(|(_, v)| v)
                .map(|v| v.to_owned())
        };
        let darkmux_home = env_var("DARKMUX_HOME");

        // The darkmux root alone is not enough: some paths resolve from the home. Why: #2710.
        assert_eq!(
            env_var("HOME"),
            Some(process_home.into_os_string()),
            "FleetNode::cmd() must also scope HOME to this node (#2184) — the paths that \
             resolve through `dirs::home_dir()` rather than `DARKMUX_HOME` otherwise land in \
             the operator's real ~/.darkmux, and the binary this harness spawns is a plain \
             release build with none of the workspace's cfg(test) isolation guards"
        );

        assert_eq!(
            darkmux_home,
            Some(home_dir.into_os_string()),
            "FleetNode::cmd() must set DARKMUX_HOME to THIS node's own scoped dir \
             (#2184) — without it, the real release binary this harness spawns falls \
             through to the operator's actual ~/.darkmux/config.json, and a real \
             `hooks` rule there gets a real POST from every flow record the command \
             writes"
        );

        // Read off the shared lists, so a state variable added later is covered here too. Why: #2710.
        use darkmux_types::test_isolation::{CLEARED_STATE_VARS, PINNED_STATE_VARS};
        for (var, _) in PINNED_STATE_VARS {
            let observed = cmd
                .get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new(*var))
                .map(|(_, v)| v);
            match observed {
                None => panic!(
                    "{var} is a darkmux write destination and this harness spawns a plain \
                     release binary with no test-support cfg, so leaving it to be inherited \
                     points the child at whatever the ambient shell names — the operator's \
                     own tree in an ordinary terminal. It must be removed or pinned under \
                     the node dir (#2710)."
                ),
                Some(None) => {}
                Some(Some(value)) => assert!(
                    std::path::Path::new(value).starts_with(&node_dir),
                    "{var} is pinned to {value:?}, which is outside this node's own dir {}",
                    node_dir.display()
                ),
            }
        }
        // Cleared, then re-pinned on purpose: each node talks to its own ephemeral Redis. Why: #2736.
        assert_eq!(
            env_var("DARKMUX_REDIS_URL"),
            Some(std::ffi::OsString::from(&node.redis_url)),
            "FleetNode::cmd() must re-pin DARKMUX_REDIS_URL to THIS node's own ephemeral \
             test Redis instance after darkmux_release_cmd() clears it — without the \
             re-pin every node would either inherit the ambient shell's value or, worse, \
             silently share one node's Redis with every other node in the fleet (#2736 \
             item 2)"
        );
        for var in CLEARED_STATE_VARS {
            if *var == "DARKMUX_REDIS_URL" {
                continue; // asserted separately above — this harness deliberately re-pins it
            }
            assert_eq!(
                cmd.get_envs()
                    .find(|(k, _)| *k == std::ffi::OsStr::new(*var))
                    .map(|(_, v)| v),
                Some(None),
                "{var}'s PRESENCE changes behavior, so an inherited value is not merely a \
                 misplaced write. DARKMUX_AUDIT_DIR is the sharp one: it turns the \
                 hash-chained audit sink on for a real release binary, and chained records \
                 cannot be removed without breaking the chain (#2710)."
            );
        }
    }
}

/// `Shared` outlives this harness: a sibling test may still use it, so `Drop` must not kill it. Why: #2727.
enum RedisOwnership {
    Owned(Child),
    Shared,
}

pub struct FleetHarness {
    pub nodes: Vec<FleetNode>,
    pub mock_lmstudio: MockLmStudio,
    redis: RedisOwnership,
    redis_url: String,
    /// Armed before the first fixture starts, so nothing spawns outside the guard. Why: #2716.
    fixtures: FixtureGroup,
    /// Held so the nodes' state directory is not removed early.
    _tempdir: tempfile::TempDir,
}

#[derive(Debug, Clone)]
pub struct NodeSpec {
    pub machine_id: String,
}

impl NodeSpec {
    pub fn new(id: &str) -> Self {
        Self {
            machine_id: id.to_string(),
        }
    }
}

impl FleetHarness {
    /// A dedicated Redis: presence beats are keyed on the hardware uid, so harnesses sharing one would collide.
    /// Why: #2727.
    pub fn boot(specs: Vec<NodeSpec>) -> Result<Self, String> {
        Self::boot_inner(specs, RedisSource::Dedicated)
    }

    /// `stream` must be unique per test; use the test function's name. Safe only when no assertion touches
    /// presence. Why: #2727.
    pub fn boot_sharing_redis(specs: Vec<NodeSpec>, stream: &str) -> Result<Self, String> {
        Self::boot_inner(specs, RedisSource::Shared(stream.to_string()))
    }

    fn boot_inner(specs: Vec<NodeSpec>, redis_source: RedisSource) -> Result<Self, String> {
        build_darkmux_release()?;
        // Before any fixture, so a binary that ignores Redis fails here, naming why. Why: #3155.
        refuse_unless_the_harness_binary_honors_redis()?;
        let tempdir =
            tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;

        // First: a fixture spawned before the group is armed is outside the guard. Why: #2716.
        let mut fixtures = FixtureGroup::arm();

        // An early `?` below is safe: `fixtures` drops without a stand-down, so the watchdog reaps the fixtures.
        // Why: #2726.
        let (redis, redis_url, stream) = match redis_source {
            RedisSource::Dedicated => {
                let (redis, redis_url) =
                    spawn_redis(&tempdir.path().join("redis"), &mut fixtures)?;
                (RedisOwnership::Owned(redis), redis_url, None)
            }
            RedisSource::Shared(stream) => {
                let redis_url = shared_redis_url()?;
                (RedisOwnership::Shared, redis_url, Some(stream))
            }
        };

        let mock_lmstudio = MockLmStudio::spawn()
            .map_err(|e| format!("spawn mock_lmstudio: {e}"))?;
        let lmstudio_base_url = mock_lmstudio.base_url();

        let mut nodes = Vec::with_capacity(specs.len());
        for spec in specs {
            let node = spawn_daemon(
                &spec,
                tempdir.path(),
                &redis_url,
                stream.as_deref(),
                &lmstudio_base_url,
                &mut fixtures,
            )?;
            nodes.push(node);
        }

        Ok(Self {
            nodes,
            mock_lmstudio,
            redis,
            redis_url,
            fixtures,
            _tempdir: tempdir,
        })
    }

    pub fn registry_path(&self) -> &std::path::Path {
        self.fixtures.registry_path()
    }

    /// Leaves out a shared Redis, which is not this harness's to claim. Why: #2727.
    pub fn fixture_pids(&self) -> Vec<u32> {
        let mut pids = Vec::new();
        if let RedisOwnership::Owned(redis) = &self.redis {
            pids.push(redis.id());
        }
        pids.extend(self.nodes.iter().map(FleetNode::daemon_pid));
        pids
    }

    pub fn redis_url(&self) -> &str {
        &self.redis_url
    }

    pub fn node(&self, machine_id: &str) -> Option<&FleetNode> {
        self.nodes.iter().find(|n| n.machine_id == machine_id)
    }
}

impl Drop for FleetHarness {
    fn drop(&mut self) {
        // Kill every child first, then stand the watchdog down: the other order leaves them unguarded. Why: #2716.
        for node in &mut self.nodes {
            node.kill_daemon();
        }
        // A sibling test may still use a shared Redis; its own watchdog reaps it at process exit. Why: #2727.
        if let RedisOwnership::Owned(redis) = &mut self.redis {
            let _ = redis.kill();
            let _ = redis.wait();
        }
        self.fixtures.stand_down();
    }
}

enum RedisSource {
    Dedicated,
    Shared(String),
}

/// One per process, never killed explicitly: its watchdog is never stood down, so it dies with the process.
/// No last-user refcount: a later test could still ask for it. Why: #2727.
fn shared_redis_url() -> Result<String, String> {
    struct SharedRedis {
        url: String,
        // Held only to keep the child and its tempdir alive; never read.
        #[allow(dead_code)]
        child: Child,
        #[allow(dead_code)]
        workdir: tempfile::TempDir,
    }
    static SHARED: OnceLock<Result<SharedRedis, String>> = OnceLock::new();
    SHARED
        .get_or_init(|| {
            let workdir = tempfile::tempdir().map_err(|e| format!("shared redis tempdir: {e}"))?;
            let mut fixtures = FixtureGroup::arm();
            let (child, url) = spawn_redis(&workdir.path().join("redis"), &mut fixtures)?;
            // Dropping it would close the watchdog's pipe and reap the shared Redis.
            std::mem::forget(fixtures);
            Ok(SharedRedis { url, child, workdir })
        })
        .as_ref()
        .map(|s| s.url.clone())
        .map_err(|e| e.clone())
}

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#2710) ==========================

/// Follows cargo's own target dir, so the binary path and the build lock agree with the build. Why: #2735.
fn resolved_target_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        return PathBuf::from(dir);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target")
}

fn darkmux_release_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("DARKMUX_E2E_BIN") {
        return PathBuf::from(path);
    }
    resolved_target_dir().join("release/darkmux")
}

/// Pin a node's roots after this returns: `Command` applies env calls in order.
fn darkmux_release_cmd() -> Command {
    darkmux_cmd_at(&darkmux_release_binary())
}

fn darkmux_cmd_at(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    darkmux_types::test_isolation::neutralize_state_vars(&mut cmd);
    cmd
}

/// Compiled with the package's dev-dependency features, so `test-support` is on.
fn test_build_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_darkmux"))
}

fn refuse_unless_the_harness_binary_honors_redis() -> Result<(), String> {
    static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
    CHECKED.get_or_init(|| refuse_a_binary_that_ignores_redis(&darkmux_release_binary())).clone()
}

/// A `test-support` build scrubs the Redis URL, so hub assertions would fail blaming the daemon. Why: #3155.
/// The probe's URL names a refused port, so it fails at once.
fn refuse_a_binary_that_ignores_redis(bin: &Path) -> Result<(), String> {
    let scratch = tempfile::tempdir().map_err(|e| format!("redis-honoring probe tempdir: {e}"))?;
    let out = darkmux_cmd_at(bin)
        .args(["flow", "status", "--json"])
        .env("HOME", scratch.path())
        .env("DARKMUX_HOME", scratch.path().join("home"))
        .env("DARKMUX_FLOWS_DIR", scratch.path().join("flows"))
        .env("DARKMUX_REDIS_URL", format!("redis://127.0.0.1:{}", darkmux_flow::refused_redis_port()))
        .output()
        .map_err(|e| format!("running {} flow status: {e}", bin.display()))?;
    let honored = redis_sink_active(&String::from_utf8_lossy(&out.stdout)).map_err(|e| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        format!("asking {} for its flow sinks: {e} (stderr: {})", bin.display(), stderr.trim())
    })?;
    if honored {
        return Ok(());
    }
    Err(format!(
        "{} ignores DARKMUX_REDIS_URL: it was built with darkmux-flow's `test-support` feature, \
         which removes that variable by design, so its daemons would never write the hub. \
         `cargo test` rebuilds the binary in its profile's folder (target/debug, or target/release \
         under --release) with that feature; point DARKMUX_E2E_BIN at a binary built outside \
         the test build, in a profile the test run does not rebuild (#3155)",
        bin.display()
    ))
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

fn redis_sink_active(status_json: &str) -> Result<bool, String> {
    let status: serde_json::Value =
        serde_json::from_str(status_json).map_err(|e| format!("flow status output is not JSON: {e}"))?;
    let kinds = status
        .pointer("/sinks/active_kinds")
        .and_then(|k| k.as_array())
        .ok_or("flow status output has no sinks.active_kinds list")?;
    Ok(kinds.iter().any(|k| k == "Redis"))
}

#[cfg(test)]
mod redis_honoring_binary_tests {
    use super::*;

    /// Why: #3155.
    #[test]
    fn a_test_support_build_is_refused_before_any_daemon_starts() {
        let bin = test_build_binary();
        assert!(bin.is_file(), "cargo's test-build binary is missing at {}", bin.display());
        let err = refuse_a_binary_that_ignores_redis(&bin)
            .expect_err("a test-support binary ignores DARKMUX_REDIS_URL, so the harness must refuse it");
        for named in ["test-support", "DARKMUX_E2E_BIN", "DARKMUX_REDIS_URL"] {
            assert!(err.contains(named), "the refusal must name {named}: {err}");
        }
    }

    #[test]
    fn the_sink_list_decides_whether_redis_is_honored() {
        let tee = r#"{"sinks":{"active_kinds":["LocalFile","Redis"]}}"#;
        let local = r#"{"sinks":{"active_kinds":["LocalFile"]}}"#;
        assert_eq!(redis_sink_active(tee), Ok(true));
        assert_eq!(redis_sink_active(local), Ok(false));
        assert!(redis_sink_active("").is_err(), "empty output is not a sink list");
        assert!(redis_sink_active(r#"{"sinks":{}}"#).is_err(), "a status with no sink list proves nothing");
    }
}

fn spawn_redis(
    workdir: &std::path::Path,
    fixtures: &mut FixtureGroup,
) -> Result<(Child, String), String> {
    spawn_redis_on(workdir, fixtures, &mut pick_fixture_port)
}

/// The port source is injected so a test can hand it a taken port. Why: #2898.
fn spawn_redis_on(
    workdir: &std::path::Path,
    fixtures: &mut FixtureGroup,
    next_port: &mut dyn FnMut() -> Result<u16, String>,
) -> Result<(Child, String), String> {
    std::fs::create_dir_all(workdir)
        .map_err(|e| format!("creating redis workdir: {e}"))?;
    let log = workdir.join("redis.log");
    let mut deaths = Vec::new();
    for _ in 0..FIXTURE_START_ATTEMPTS {
        let port = next_port()?;
        // Not chained: the fixture group has to place it before the spawn. Why: #2716.
        let mut cmd = Command::new("redis-server");
        cmd.arg("--port")
            .arg(port.to_string())
            .arg("--save")
            .arg("") // disable RDB persistence (test ephemeral)
            .arg("--appendonly")
            .arg("no")
            .arg("--dir")
            .arg(workdir)
            .arg("--bind")
            .arg("127.0.0.1")
            .arg("--protected-mode")
            .arg("no")
            // (#2898) Its own log, so a startup death can say why.
            .arg("--logfile")
            .arg(&log)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        fixtures.place(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| {
            format!("spawning redis-server (is `redis-server` on PATH? `brew install redis`): {e}")
        })?;
        let url = format!("redis://127.0.0.1:{port}");
        match start_fixture(&mut child, port, fixtures, REDIS_READY_TIMEOUT, &log, || redis_answers(&url)) {
            Ok(()) => return Ok((child, url)),
            Err(StartFailure::Exited(why)) => deaths.push(format!("port {port}: {why}")),
            Err(StartFailure::Other(why)) => return Err(format!("redis-server on port {port}: {why}")),
        }
    }
    Err(format!(
        "redis-server exited during startup {FIXTURE_START_ATTEMPTS} times:\n  {}",
        deaths.join("\n  ")
    ))
}

/// Raw TCP: the redis client's setup exchange has no read timeout and can block forever. Why: #2898.
fn redis_answers(url: &str) -> bool {
    use std::io::{Read, Write};
    let Some(port) = url.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) else {
        return false;
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    if stream.write_all(b"PING\r\n").is_err() {
        return false;
    }
    let mut reply = [0u8; 7];
    matches!(stream.read(&mut reply), Ok(n) if reply[..n].starts_with(b"+PONG"))
}

fn spawn_daemon(
    spec: &NodeSpec,
    tempdir_root: &std::path::Path,
    redis_url: &str,
    redis_stream: Option<&str>,
    lmstudio_base_url: &str,
    fixtures: &mut FixtureGroup,
) -> Result<FleetNode, String> {
    let node_dir = tempdir_root.join(&spec.machine_id);
    std::fs::create_dir_all(&node_dir)
        .map_err(|e| format!("creating node dir for {}: {e}", spec.machine_id))?;
    let flows_dir = node_dir.join("flows");
    std::fs::create_dir_all(&flows_dir)
        .map_err(|e| format!("flows dir: {e}"))?;
    let crew_root = node_dir.join("home");
    std::fs::create_dir_all(crew_root.join("missions"))
        .map_err(|e| format!("crew/missions dir: {e}"))?;
    std::fs::create_dir_all(crew_root.join("roles"))
        .map_err(|e| format!("crew/roles dir: {e}"))?;
    let fleet_file = node_dir.join("fleet.json");

    // Keeps the release binary away from the operator's real root. Why: #2184.
    let home_dir = node_dir.join("home");
    std::fs::create_dir_all(&home_dir).map_err(|e| format!("home dir: {e}"))?;
    // A sibling of the darkmux root, so a test can tell which of the two a path resolved from. Why: #2710.
    let process_home = node_dir.join("process-home");
    std::fs::create_dir_all(&process_home).map_err(|e| format!("process home dir: {e}"))?;

    // A real `GET /health`: a bare connect succeeds against whatever holds the port. Why: #2898.
    let log = node_dir.join("daemon.log");
    let mut deaths = Vec::new();
    let mut started = None;
    for _ in 0..FIXTURE_START_ATTEMPTS {
        let port = pick_fixture_port()?;
        let stderr = std::fs::File::create(&log).map_err(|e| format!("daemon log: {e}"))?;
        let mut daemon_cmd = darkmux_release_cmd();
        daemon_cmd
            .args(["serve", "--bind", "127.0.0.1", "--port", &port.to_string()])
            .env("HOME", &process_home)
            .env("DARKMUX_HOME", &home_dir)
            .env("DARKMUX_MACHINE_ID", &spec.machine_id)
            .env("DARKMUX_REDIS_URL", redis_url)
            .env("DARKMUX_FLOWS_DIR", &flows_dir)
            .env("DARKMUX_FLEET_FILE", &fleet_file)
            .env("OPENAI_BASE_URL", lmstudio_base_url)
            .env("DARKMUX_LMSTUDIO_BASE_URL", lmstudio_base_url)
            .stdout(Stdio::null())
            // (#2898) Kept, so a startup death can say why.
            .stderr(stderr);
        // Must match the stream `FleetNode::cmd()` sets. Why: #2727.
        if let Some(stream) = redis_stream {
            daemon_cmd.env("DARKMUX_REDIS_STREAM", stream);
        }
        // A daemon can be orphaned just as Redis can. Why: #2716.
        fixtures.place(&mut daemon_cmd);
        let mut daemon = daemon_cmd
            .spawn()
            .map_err(|e| format!("spawning darkmux serve for {}: {e}", spec.machine_id))?;
        match start_fixture(&mut daemon, port, fixtures, DAEMON_READY_TIMEOUT, &log, || daemon_healthy(port)) {
            Ok(()) => {
                started = Some((daemon, port));
                break;
            }
            Err(StartFailure::Exited(why)) => deaths.push(format!("port {port}: {why}")),
            Err(StartFailure::Other(why)) => {
                return Err(format!("darkmux serve for {} on port {port}: {why}", spec.machine_id));
            }
        }
    }
    let Some((daemon, port)) = started else {
        return Err(format!(
            "darkmux serve for {} exited during startup {FIXTURE_START_ATTEMPTS} times:\n  {}",
            spec.machine_id,
            deaths.join("\n  ")
        ));
    };

    Ok(FleetNode {
        machine_id: spec.machine_id.clone(),
        daemon_port: port,
        home_dir,
        process_home,
        flows_dir,
        fleet_file,
        crew_root,
        redis_url: redis_url.to_string(),
        redis_stream: redis_stream.map(str::to_string),
        lmstudio_base_url: lmstudio_base_url.to_string(),
        daemon,
    })
}

fn daemon_healthy(port: u16) -> bool {
    use std::io::{Read, Write};
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    if stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut head = [0u8; 16];
    let Ok(n) = stream.read(&mut head) else { return false };
    let head = String::from_utf8_lossy(&head[..n]);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

#[cfg(test)]
mod fixture_port_tests {
    use super::*;

    /// Why: #1662.
    fn redis_available() -> bool {
        let ok = Command::new("redis-server")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok && std::env::var("DARKMUX_E2E_REQUIRED").is_ok() {
            panic!("redis-server is not on PATH, but DARKMUX_E2E_REQUIRED is set");
        }
        ok
    }

    /// Why: #2898.
    #[test]
    fn a_fixture_is_ready_only_when_its_own_process_answers() {
        if !redis_available() {
            eprintln!("skipping: redis-server not on PATH");
            return;
        }
        let dir_a = tempfile::tempdir().expect("tempdir");
        let dir_b = tempfile::tempdir().expect("tempdir");
        let mut fixtures = FixtureGroup::arm();
        let (mut a, url_a) = spawn_redis(dir_a.path(), &mut fixtures).expect("redis A");
        let port_a: u16 = url_a.rsplit(':').next().and_then(|p| p.parse().ok()).expect("A's port");
        let mut handed_out = 0usize;
        let mut ports = || -> Result<u16, String> {
            handed_out += 1;
            if handed_out == 1 { Ok(port_a) } else { pick_fixture_port() }
        };
        let result = spawn_redis_on(dir_b.path(), &mut fixtures, &mut ports);
        let (mut b, url_b) = match result {
            Ok(ok) => ok,
            Err(e) => {
                let _ = a.kill();
                let _ = a.wait();
                fixtures.stand_down();
                panic!("B must start on a fresh port: {e}");
            }
        };
        let b_alive = matches!(b.try_wait(), Ok(None));
        let port_b: u16 = url_b.rsplit(':').next().and_then(|p| p.parse().ok()).expect("B's port");
        let owner = listener_pids(port_b);
        for child in [&mut a, &mut b] {
            let _ = child.kill();
            let _ = child.wait();
        }
        fixtures.stand_down();
        assert_ne!(url_b, url_a, "B was reported ready on A's port: it answered for A, not itself");
        assert!(b_alive, "B was reported ready while it had already exited");
        assert!(owner.contains(&b.id()), "port {port_b} is not B's listener: owners {owner:?}");
    }

    /// Why: #2898.
    #[test]
    fn a_redis_fixture_whose_first_port_is_taken_still_starts() {
        if !redis_available() {
            eprintln!("skipping: redis-server not on PATH");
            return;
        }
        let holder = std::net::TcpListener::bind("127.0.0.1:0").expect("holding a port");
        let taken = holder.local_addr().expect("held port").port();
        let workdir = tempfile::tempdir().expect("tempdir");
        let mut fixtures = FixtureGroup::arm();
        let mut handed_out = 0usize;
        let mut ports = || -> Result<u16, String> {
            handed_out += 1;
            if handed_out == 1 {
                return Ok(taken);
            }
            pick_fixture_port()
        };
        let result = spawn_redis_on(workdir.path(), &mut fixtures, &mut ports)
            .and_then(|(child, url)| {
                if redis_answers(&url) {
                    Ok((child, url))
                } else {
                    Err(format!("{url} does not answer PING"))
                }
            });
        let (mut child, url) = match result {
            Ok(ok) => ok,
            Err(e) => {
                fixtures.stand_down();
                panic!("boot must survive a fixture port that is already taken: {e}");
            }
        };
        assert!(
            !url.ends_with(&format!(":{taken}")),
            "the redis that answered must be on a fresh port, not the taken {taken}: {url}"
        );
        // The dead first attempt's registry entry is gone. Why: #2898.
        let recorded: Vec<u32> = crate::e2e::fixture_reaper::registry_entries(fixtures.registry_path())
            .into_iter()
            .filter(|(role, _)| role == "child")
            .map(|(_, p)| p.pid)
            .collect();
        assert_eq!(recorded, vec![child.id()], "the registry must hold only the fixture that started");
        let _ = child.kill();
        let _ = child.wait();
        drop(holder);
        fixtures.stand_down();
    }
}
