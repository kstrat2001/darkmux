//! The engine servers darkmux starts: loading a model starts a server, unloading stops one: #3448.
//! A name proves nothing; a server is darkmux's only when its own process listens: #3453.

use super::model_folder;
use darkmux_types::engine_record::{self, EngineRecord, ModelFile, ServerState, ENGINE_RECORD_SCHEMA};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Why 15 minutes, not yet measured: #3448.
pub const START_BOUND: Duration = Duration::from_secs(15 * 60);

pub const STOP_GRACE: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSpec {
    pub endpoint: String,
    pub engine: String,
    pub model: String,
    pub n_ctx: u32,
    pub port: u16,
    /// The model name the server answers to (`darkmux:<id>`, contract 4).
    pub served_name: String,
    pub argv: Vec<String>,
    pub engine_version: String,
    /// Resolved for the process that starts the server, whose environment the server inherits. Why: #1257.
    pub model_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    pub records: PathBuf,
    pub logs: PathBuf,
}

impl Dirs {
    pub fn under_home() -> Self {
        let home = darkmux_types::paths::user_root_guarded();
        Dirs { records: engine_record::dir(), logs: home.join("logs").join("engines") }
    }

    pub fn log_for(&self, endpoint: &str) -> PathBuf {
        engine_record::path_in(&self.logs, endpoint).with_extension("log")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub start: Duration,
    pub stop_grace: Duration,
    pub poll: Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        Bounds { start: START_BOUND, stop_grace: STOP_GRACE, poll: Duration::from_millis(500) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Replacing { model: String },
    Starting,
    /// A caller holding the residency lock across the spawn releases it here: #3509.
    Spawned,
    Waiting { elapsed: Duration },
    Ready { elapsed: Duration },
}

/// Which check found the port held, so a refusal says why: #3453.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortHolder {
    BeforeStart,
    Foreign(Vec<u32>),
    NoListener,
    Unreadable,
}

impl std::fmt::Display for PortHolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PortHolder::BeforeStart => write!(f, "it accepted a connection before darkmux started its server"),
            PortHolder::Foreign(pids) => {
                let list: Vec<String> = pids.iter().map(u32::to_string).collect();
                let noun = if pids.len() == 1 { "pid" } else { "pids" };
                write!(f, "{noun} {} listen there, and none is darkmux's server", list.join(", "))
            }
            PortHolder::NoListener => write!(f, "it answered, and no process listened on it when darkmux asked"),
            PortHolder::Unreadable => write!(f, "it answered, and this machine could not say which process listens on it"),
        }
    }
}

/// Each has the stable `code` an app branches on (DESIGN.md, "What an app reads").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerError {
    PortInUse { endpoint: String, port: u16, holder: PortHolder },
    Busy { endpoint: String, model: String },
    StartFailed { endpoint: String, log: PathBuf, detail: String },
    StopFailed { endpoint: String, pid: u32, detail: String },
    /// `left_running` says why when the server could not be stopped: #3541.
    MemoryPressure { endpoint: String, model: String, reading: String, left_running: Option<String> },
}

impl ServerError {
    /// One vocabulary with a listing's `availability`: #3574.
    pub fn client_code(&self) -> darkmux_types::client_code::ClientCode {
        use darkmux_types::client_code::ClientCode;
        match self {
            ServerError::PortInUse { .. } => ClientCode::PortInUse,
            ServerError::Busy { .. } => ClientCode::Busy,
            ServerError::StartFailed { .. } => ClientCode::ModelStartFailed,
            ServerError::StopFailed { .. } => ClientCode::ModelStopFailed,
            ServerError::MemoryPressure { .. } => ClientCode::MemoryInUse,
        }
    }

    pub fn code(&self) -> &'static str {
        self.client_code().as_str()
    }
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerError::PortInUse { endpoint, port, holder } => write!(
                f,
                "endpoint `{endpoint}`: something darkmux did not start already answers on 127.0.0.1:{port} ({holder}), \
                 and darkmux never takes over a server it did not start. Stop it, or give the endpoint another `port`"
            ),
            ServerError::Busy { endpoint, model } => write!(
                f,
                "endpoint `{endpoint}` is serving `{model}` for a running dispatch; retry when it finishes"
            ),
            ServerError::StartFailed { endpoint, log, detail } => {
                write!(f, "endpoint `{endpoint}`: the server did not start: {detail}. Its output is in {}", log.display())
            }
            ServerError::StopFailed { endpoint, pid, detail } => {
                write!(f, "endpoint `{endpoint}`: darkmux's server (pid {pid}) did not stop: {detail}")
            }
            ServerError::MemoryPressure { endpoint, model, reading, left_running } => {
                write!(
                    f,
                    "endpoint `{endpoint}`: this machine's memory pressure turned critical while `{model}` was starting \
                     ({reading})"
                )?;
                match left_running {
                    None => write!(f, ", so darkmux stopped the server it was starting; retry once memory is free"),
                    Some(why) => write!(f, ", and darkmux could not stop the server it was starting ({why}); stop it with `darkmux machine eject`"),
                }
            }
        }
    }
}

impl std::error::Error for ServerError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ensured {
    Reused(EngineRecord),
    Started(EngineRecord),
}

impl Ensured {
    pub fn record(&self) -> &EngineRecord {
        match self {
            Ensured::Reused(r) | Ensured::Started(r) => r,
        }
    }
}

/// Reaped here: a server that exits while the daemon lives stays a zombie with its pid and stamp: #3458.
static SPAWNED: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// A zombie still holds its pid and start stamp, so the record alone reads it as running: #3458.
fn is_zombie(pid: u32) -> bool {
    let mut cmd = Command::new("ps");
    cmd.args(["-o", "stat=", "-p", &pid.to_string()]);
    crate::process::pin_cwd(&mut cmd);
    cmd.output().is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim_start().starts_with('Z'))
}

pub fn alive(rec: &EngineRecord) -> bool {
    reap_exited();
    rec.state_now() == ServerState::Running && !is_zombie(rec.pid)
}

pub fn process_alive(pid: u32, start_stamp: u64) -> bool {
    reap_exited();
    darkmux_platform::current().process_start_stamp(pid) == Some(start_stamp) && !is_zombie(pid)
}

fn reap_exited() {
    if let Ok(mut spawned) = SPAWNED.lock() {
        spawned.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    }
}

/// A stale record is removed, unless workers its exited leader left hold the port: #3497.
pub fn running(dirs: &Dirs, endpoint: &str) -> Option<EngineRecord> {
    let rec = engine_record::read_in(&dirs.records, endpoint).ok().flatten()?;
    if alive(&rec) {
        return Some(rec);
    }
    if !left_workers(&rec) {
        let _ = engine_record::remove_if_in(&dirs.records, &rec);
    }
    None
}

/// Read only: a dispatch clears it, or reuses it when one holds it: #3497.
pub fn left_behind(dirs: &Dirs, endpoint: &str) -> Option<EngineRecord> {
    engine_record::read_in(&dirs.records, endpoint).ok().flatten().filter(|r| !alive(r) && left_workers(r))
}

/// Never when its pid names another process: that pid's group could be the new process's: #3497.
fn left_workers(rec: &EngineRecord) -> bool {
    // A closed port answers at once; only a taken one is worth the slow socket listing.
    rec.state_now() != ServerState::PidReused && port_taken(rec.port) && listener(rec) == Listener::Darkmuxs
}

/// Read only: a listing changes nothing: #3497.
pub fn running_now(dirs: &Dirs, endpoint: &str) -> Option<EngineRecord> {
    engine_record::read_in(&dirs.records, endpoint).ok().flatten().filter(alive)
}

/// (#3450) One server darkmux started that is running now, as every machine
/// surface lists it beside darkmux's LM Studio loads: `machine status`,
/// `/machine/status`, `/machine/specs` (and so the machine card), and a row
/// of the residency ledger.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct EngineServer {
    /// The `endpoints` id it serves.
    pub endpoint: String,
    /// The `managed` token (`tensorfold`, `flint`).
    pub engine: String,
    /// The model it was started with (a profile model's `id`).
    pub model: String,
    /// The model name it answers to on the wire: `darkmux:<id>` on
    /// Tensorfold, `flint` on rec's Flint (which takes no name).
    pub served_name: String,
    pub n_ctx: u32,
    pub port: u16,
    pub pid: u32,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub started_at_ms: u64,
    /// Whether it answered `GET /v1/models` under `served_name` when it was
    /// listed. `false` while its model is still starting, or when it was too
    /// busy to answer within a second.
    pub answering: bool,
}

impl EngineServer {
    /// The viewer words it the same (`ui/src/lib/engineServers.ts`): #3450.
    pub fn silent_word(&self, now_ms: u64) -> &'static str {
        if u128::from(now_ms.saturating_sub(self.started_at_ms)) < START_BOUND.as_millis() {
            "starting the model"
        } else {
            "not answering"
        }
    }
}

/// Every server is asked at once, well inside the 2 s a peer gives a machine card: #3450.
const LISTING_ANSWER_BOUND: Duration = Duration::from_millis(400);

/// rec's Flint has no `--name`: #3453.
pub fn served_name(rec: &EngineRecord) -> String {
    if rec.engine == super::flint::ENGINE {
        return super::flint::SERVED_NAME.to_string();
    }
    rec.argv.iter().skip_while(|a| *a != "--name").nth(1).cloned().unwrap_or_default()
}

/// Read only, every server asked at once: #3450.
pub fn listed(dirs: &Dirs) -> Vec<EngineServer> {
    let live: Vec<EngineRecord> = engine_record::list_in(&dirs.records).0.into_iter().filter(alive).collect();
    let mut out: Vec<EngineServer> = std::thread::scope(|scope| {
        let asked: Vec<_> = live
            .into_iter()
            .map(|rec| {
                let served_name = served_name(&rec);
                let probe = {
                    let name = served_name.clone();
                    scope.spawn(move || answers_within(rec.port, &name, LISTING_ANSWER_BOUND))
                };
                (rec, served_name, probe)
            })
            .collect();
        asked
            .into_iter()
            .map(|(rec, served_name, probe)| EngineServer {
                answering: probe.join().unwrap_or(false),
                endpoint: rec.endpoint,
                engine: rec.engine,
                model: rec.model,
                served_name,
                n_ctx: rec.n_ctx,
                port: rec.port,
                pid: rec.pid,
                started_at_ms: rec.started_at_ms,
            })
            .collect()
    });
    out.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
    out
}

/// The group's physical footprint, never RSS: MLX weights sit in Metal memory (Flint: 0.1 GiB RSS,
/// a 24 GB footprint). The one figure every surface uses: #3450.
pub fn memory(pid: u32) -> Option<u64> {
    let host = darkmux_platform::current();
    memory_in(pid, group_listing().as_deref(), &|p| host.process_footprint(p))
}

pub fn memory_in(pid: u32, ps_rows: Option<&str>, footprint: &dyn Fn(u32) -> Option<u64>) -> Option<u64> {
    let leader = footprint(pid)?;
    let workers: u64 = ps_rows
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace().map(str::parse::<u32>);
            match (it.next(), it.next()) {
                (Some(Ok(p)), Some(Ok(group))) if group == pid && p != pid => Some(p),
                _ => None,
            }
        })
        .filter_map(footprint)
        .sum();
    Some(leader + workers)
}

pub fn group_listing() -> Option<String> {
    let mut cmd = Command::new("ps");
    cmd.args(["-axo", "pid=,pgid="]);
    crate::process::pin_cwd(&mut cmd);
    cmd.output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The one on its endpoint, started with its id; the context is the caller's to compare: #3450.
pub fn serving(dirs: &Dirs, model: &darkmux_types::ProfileModel) -> Option<EngineRecord> {
    let endpoint = model.endpoint.as_ref().and_then(|e| e.named_id())?;
    running_now(dirs, endpoint).filter(|r| r.model == model.id)
}

/// Never a server darkmux did not start: #3453.
pub fn serves(rec: &EngineRecord, argv: &[String], port: u16, served_name: &str) -> bool {
    rec.argv == argv && answers(port, served_name) && listens(rec)
}

/// Asked under the endpoint's lock, right before a stop it would forbid: #3497.
pub type Held<'a> = &'a dyn Fn(&EngineRecord) -> bool;

/// `held` is asked under the endpoint's lock before darkmux's server there is stopped: #3497.
pub fn ensure(
    spec: &ServerSpec,
    dirs: &Dirs,
    bounds: Bounds,
    held: Held<'_>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Ensured, ServerError> {
    let files = files_to_load(spec);
    let lock = endpoint_lock(dirs, &spec.endpoint)?;
    Ok(match ensure_locked(spec, dirs, bounds, held, progress, &lock)? {
        Ensured::Started(rec) => Ensured::Started(with_loaded_files(dirs, rec, files)),
        reused => reused,
    })
}

/// Asked before any lock is taken: a slow folder would hold up every other model's start. Why: #1257.
pub fn files_to_load(spec: &ServerSpec) -> Option<Vec<ModelFile>> {
    spec.model_dir.as_deref().and_then(model_folder::list)
}

/// Why `<stem>.server.lock` (flock locks per open file): #3458. Why a dispatch never waits on it: #3509.
pub fn endpoint_lock(dirs: &Dirs, endpoint: &str) -> Result<darkmux_types::flock::FlockGuard, ServerError> {
    darkmux_types::flock::lock_exclusive(&endpoint_lock_path(dirs, endpoint)).map_err(|e| lock_failed(dirs, endpoint, e))
}

/// A caller holding the residency lock takes the endpoint's this way, then lets go to wait: #3509.
pub fn try_endpoint_lock(dirs: &Dirs, endpoint: &str) -> Result<Option<darkmux_types::flock::FlockGuard>, ServerError> {
    darkmux_types::flock::try_lock_exclusive(&endpoint_lock_path(dirs, endpoint)).map_err(|e| lock_failed(dirs, endpoint, e))
}

fn endpoint_lock_path(dirs: &Dirs, endpoint: &str) -> PathBuf {
    engine_record::path_in(&dirs.records, endpoint).with_extension("server.lock")
}

fn lock_failed(dirs: &Dirs, endpoint: &str, e: anyhow::Error) -> ServerError {
    ServerError::StartFailed { endpoint: endpoint.to_string(), log: dirs.log_for(endpoint), detail: format!("{e:#}") }
}

pub fn ensure_locked(
    spec: &ServerSpec,
    dirs: &Dirs,
    bounds: Bounds,
    held: Held<'_>,
    progress: &mut dyn FnMut(Progress),
    lock: &darkmux_types::flock::FlockGuard,
) -> Result<Ensured, ServerError> {
    ensure_watched(spec, dirs, bounds, held, progress, lock, &|| None)
}

pub type Watch<'a> = &'a dyn Fn() -> Option<String>;

/// Why 2 s, against the 15 s a server that may be mid-request gets: #3541.
pub const PRESSURE_STOP_GRACE: Duration = Duration::from_secs(2);

/// A start commits its memory in seconds; one that turns pressure critical is stopped: #3541.
pub fn ensure_watched(
    spec: &ServerSpec,
    dirs: &Dirs,
    bounds: Bounds,
    held: Held<'_>,
    progress: &mut dyn FnMut(Progress),
    _lock: &darkmux_types::flock::FlockGuard,
    watch: Watch<'_>,
) -> Result<Ensured, ServerError> {
    let start_failed = |detail: String| ServerError::StartFailed {
        endpoint: spec.endpoint.clone(),
        log: dirs.log_for(&spec.endpoint),
        detail,
    };
    if let Some(rec) = reuse_or_stop(spec, dirs, bounds, held, progress)? {
        return Ok(Ensured::Reused(rec));
    }
    if port_taken(spec.port) {
        return Err(before_start(spec));
    }
    progress(Progress::Starting);
    let rec = spawn_and_record(spec, dirs).map_err(start_failed)?;
    progress(Progress::Spawned);
    wait_ready(spec, dirs, &rec, bounds, progress, watch).map_err(|fail| match fail {
        NotReady::Pressure(reading) => stopped_for_pressure(spec, dirs, &rec, bounds, reading),
        NotReady::Foreign(holder) => {
            let _ = stop_locked(dirs, &rec, bounds);
            ServerError::PortInUse { endpoint: spec.endpoint.clone(), port: spec.port, holder }
        }
        NotReady::Failed(detail) => {
            let _ = stop_locked(dirs, &rec, bounds);
            start_failed(detail)
        }
    })?;
    Ok(Ensured::Started(rec))
}

/// Asked under the endpoint's lock, once the server answers. Recorded only when the folder is what it was `before` the
/// start: what changed in between may or may not have been read. Why: #1257.
pub fn with_loaded_files(dirs: &Dirs, rec: EngineRecord, before: Option<Vec<ModelFile>>) -> EngineRecord {
    let now = || rec.model_dir.as_deref().and_then(model_folder::list);
    let Some(files) = before.filter(|b| now().as_ref() == Some(b)) else { return rec };
    let listed = EngineRecord { model_files: Some(files), ..rec.clone() };
    match engine_record::write_in(&dirs.records, &listed) {
        Ok(()) => listed,
        Err(_) => rec,
    }
}

fn before_start(spec: &ServerSpec) -> ServerError {
    ServerError::PortInUse { endpoint: spec.endpoint.clone(), port: spec.port, holder: PortHolder::BeforeStart }
}

/// Whether a start would find `port` held by something else. `current` on the same port is replaced there, and
/// workers darkmux's exited server left are cleared: #3497, #3731.
pub fn start_finds_port_taken(dirs: &Dirs, endpoint: &str, port: u16, current: Option<&EngineRecord>) -> bool {
    current.is_none_or(|rec| rec.port != port) && port_taken(port) && left_behind(dirs, endpoint).is_none()
}

/// Asked before anything is stopped for the start: #3731.
pub fn refuse_taken_port(spec: &ServerSpec, dirs: &Dirs, current: Option<&EngineRecord>) -> Result<(), ServerError> {
    if start_finds_port_taken(dirs, &spec.endpoint, spec.port, current) { Err(before_start(spec)) } else { Ok(()) }
}

fn stopped_for_pressure(spec: &ServerSpec, dirs: &Dirs, rec: &EngineRecord, bounds: Bounds, reading: String) -> ServerError {
    let left_running = stop_locked(dirs, rec, Bounds { stop_grace: PRESSURE_STOP_GRACE, ..bounds }).err().map(|e| e.to_string());
    ServerError::MemoryPressure { endpoint: spec.endpoint.clone(), model: spec.model.clone(), reading, left_running }
}

/// Reuse only; a caller that lost the server since judging it starts through its memory decision: #3511.
pub fn reuse_locked(
    spec: &ServerSpec,
    dirs: &Dirs,
    bounds: Bounds,
    held: Held<'_>,
    progress: &mut dyn FnMut(Progress),
    _lock: &darkmux_types::flock::FlockGuard,
) -> Result<Option<EngineRecord>, ServerError> {
    reuse_or_stop(spec, dirs, bounds, held, progress)
}

/// A held server is never stopped: the same command is reused, another refused `busy`: #3497.
fn reuse_or_stop(
    spec: &ServerSpec,
    dirs: &Dirs,
    bounds: Bounds,
    held: Held<'_>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Option<EngineRecord>, ServerError> {
    let Some(rec) = engine_record::read_in(&dirs.records, &spec.endpoint).ok().flatten() else { return Ok(None) };
    if !alive(&rec) {
        return keep_or_clear_left(spec, dirs, bounds, held, rec);
    }
    let same = rec.argv == spec.argv;
    if same && answers(spec.port, &spec.served_name) && listens(&rec) {
        return Ok(Some(rec));
    }
    if held(&rec) {
        if same && listens(&rec) {
            return Ok(Some(rec));
        }
        return Err(ServerError::Busy { endpoint: spec.endpoint.clone(), model: rec.model.clone() });
    }
    replace(spec, dirs, bounds, &rec, progress).map(|()| None)
}

/// Refused before the stop when the server could not start on its new port: #3731.
fn replace(spec: &ServerSpec, dirs: &Dirs, bounds: Bounds, rec: &EngineRecord, progress: &mut dyn FnMut(Progress)) -> Result<(), ServerError> {
    refuse_taken_port(spec, dirs, Some(rec))?;
    progress(Progress::Replacing { model: rec.model.clone() });
    stop_locked(dirs, rec, bounds)?;
    Ok(())
}

fn keep_or_clear_left(
    spec: &ServerSpec,
    dirs: &Dirs,
    bounds: Bounds,
    held: Held<'_>,
    rec: EngineRecord,
) -> Result<Option<EngineRecord>, ServerError> {
    if left_workers(&rec) && held(&rec) {
        return if rec.argv == spec.argv {
            Ok(Some(rec))
        } else {
            Err(ServerError::Busy { endpoint: spec.endpoint.clone(), model: rec.model.clone() })
        };
    }
    stop_locked(dirs, &rec, bounds)?;
    Ok(None)
}

fn spawn_and_record(spec: &ServerSpec, dirs: &Dirs) -> Result<EngineRecord, String> {
    let (bin, args) = spec.argv.split_first().ok_or("the command is empty")?;
    let log_path = dirs.log_for(&spec.endpoint);
    std::fs::create_dir_all(&dirs.logs).map_err(|e| format!("creating {}: {e}", dirs.logs.display()))?;
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("opening {}: {e}", log_path.display()))?;
    let started_at_ms = now_ms();
    use std::io::Write;
    let _ = writeln!(log, "--- darkmux started at {started_at_ms} ms: {}", spec.argv.join(" "));
    let err = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(bin);
    cmd.args(args).stdin(Stdio::null()).stdout(log).stderr(err);
    crate::process::pin_cwd(&mut cmd);
    // Its own group, so a terminal's Ctrl-C to the dispatch does not take the server down: #3458.
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| format!("could not run `{bin}`: {e}"))?;
    let pid = child.id();
    let kill_spawned = |child: &mut Child| {
        let _ = darkmux_types::child_registry::kill_group(child.id(), darkmux_types::child_registry::SIGKILL);
        let _ = child.wait();
    };
    let Some(start_stamp) = start_stamp_of(pid) else {
        kill_spawned(&mut child);
        return Err("darkmux could not read the server's start time, so it could not record it as its own".into());
    };
    let rec = EngineRecord {
        schema: ENGINE_RECORD_SCHEMA,
        endpoint: spec.endpoint.clone(),
        engine: spec.engine.clone(),
        model: spec.model.clone(),
        n_ctx: spec.n_ctx,
        port: spec.port,
        pid,
        start_stamp,
        owner_pid: std::process::id(),
        argv: spec.argv.clone(),
        log: log_path,
        started_at_ms,
        engine_version: spec.engine_version.clone(),
        model_dir: spec.model_dir.clone(),
        model_files: None,
    };
    if let Err(e) = engine_record::write_in(&dirs.records, &rec) {
        kill_spawned(&mut child);
        return Err(format!("could not write its record: {e}"));
    }
    if let Ok(mut spawned) = SPAWNED.lock() {
        spawned.push(child);
    }
    Ok(rec)
}

/// A freshly spawned process may not show a start time for a moment: #3458.
fn start_stamp_of(pid: u32) -> Option<u64> {
    (0..20).find_map(|_| {
        let s = darkmux_platform::current().process_start_stamp(pid);
        if s.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        s
    })
}

enum NotReady {
    /// Why: #3453.
    Foreign(PortHolder),
    Failed(String),
    Pressure(String),
}

fn wait_ready(
    spec: &ServerSpec,
    dirs: &Dirs,
    rec: &EngineRecord,
    bounds: Bounds,
    progress: &mut dyn FnMut(Progress),
    watch: Watch<'_>,
) -> Result<(), NotReady> {
    let began = Instant::now();
    let mut last_beat = began;
    loop {
        if !alive(rec) {
            return Err(NotReady::Failed(format!("it exited during its start{}", log_tail(&dirs.log_for(&spec.endpoint)))));
        }
        // A server that answers on a machine out of memory is stopped like one still loading: #3541.
        if let Some(reading) = watch() {
            return Err(NotReady::Pressure(reading));
        }
        if answers(spec.port, &spec.served_name) {
            // Why: #3453.
            if let Some(holder) = listener(rec).holder() {
                return Err(NotReady::Foreign(holder));
            }
            // The watch ends at the first answer: Tensorfold commits its KV cache before it answers (25 GB
            // at 8k, 62 GB at 262k); watching Flint's growth after ready is #3539.
            progress(Progress::Ready { elapsed: began.elapsed() });
            return Ok(());
        }
        if began.elapsed() >= bounds.start {
            return Err(NotReady::Failed(format!(
                "it did not answer within {} s{}",
                bounds.start.as_secs(),
                log_tail(&dirs.log_for(&spec.endpoint))
            )));
        }
        if last_beat.elapsed() >= Duration::from_secs(10) {
            last_beat = Instant::now();
            progress(Progress::Waiting { elapsed: began.elapsed() });
        }
        std::thread::sleep(bounds.poll);
    }
}

fn log_tail(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with("--- darkmux started")).collect();
    let tail = &lines[lines.len().saturating_sub(5)..];
    if tail.is_empty() {
        String::new()
    } else {
        format!("; its last output: {}", tail.join(" / "))
    }
}

pub fn stop(dirs: &Dirs, rec: &EngineRecord, bounds: Bounds) -> Result<(), ServerError> {
    let _lock = lock_for_stop(dirs, rec)?;
    stop_locked(dirs, rec, bounds).map(|_| ())
}

/// Asked under the endpoint's lock, so a dispatch that took it up since is seen: #3497.
pub fn stop_unless_held(dirs: &Dirs, rec: &EngineRecord, bounds: Bounds, held: Held<'_>) -> Result<bool, ServerError> {
    stop_if_idle(dirs, rec, bounds, held).map(|o| o != StopOutcome::Held)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped,
    Held,
    /// Why: #3450.
    StoppedWithoutLock,
    NotRunning,
}

/// Asks no lease, so a held server stops too; never for `machine eject`: #3450.
/// Tries the lock for [`THERMAL_LOCK_WAIT`], then stops without it: a start holds it up to [`START_BOUND`].
pub fn stop_for_thermal(dirs: &Dirs, rec: &EngineRecord, bounds: Bounds) -> Result<StopOutcome, ServerError> {
    let lock_path = engine_record::path_in(&dirs.records, &rec.endpoint).with_extension("server.lock");
    let lock = lock_within(&lock_path, THERMAL_LOCK_WAIT)
        .map_err(|e| ServerError::StopFailed { endpoint: rec.endpoint.clone(), pid: rec.pid, detail: format!("{e:#}") })?;
    let signaled = stop_locked(dirs, rec, bounds)?;
    Ok(match (signaled, lock.is_some()) {
        (false, _) => StopOutcome::NotRunning,
        (true, true) => StopOutcome::Stopped,
        (true, false) => StopOutcome::StoppedWithoutLock,
    })
}

fn lock_within(path: &Path, wait: Duration) -> anyhow::Result<Option<darkmux_types::flock::FlockGuard>> {
    let until = Instant::now() + wait;
    loop {
        let lock = darkmux_types::flock::try_lock_exclusive(path)?;
        if lock.is_some() || Instant::now() >= until {
            return Ok(lock);
        }
        std::thread::sleep(THERMAL_LOCK_POLL);
    }
}

pub const THERMAL_LOCK_WAIT: Duration = Duration::from_secs(2);
const THERMAL_LOCK_POLL: Duration = Duration::from_millis(100);

pub fn stop_if_idle(dirs: &Dirs, rec: &EngineRecord, bounds: Bounds, held: Held<'_>) -> Result<StopOutcome, ServerError> {
    let _lock = lock_for_stop(dirs, rec)?;
    if held(rec) {
        return Ok(StopOutcome::Held);
    }
    Ok(if stop_locked(dirs, rec, bounds)? { StopOutcome::Stopped } else { StopOutcome::NotRunning })
}

/// An evictor holding the residency lock stops servers this way, never waiting on an endpoint's: #3509.
pub fn try_stop_unless_held(dirs: &Dirs, rec: &EngineRecord, bounds: Bounds, held: Held<'_>) -> Result<bool, ServerError> {
    let taken = darkmux_types::flock::try_lock_exclusive(&endpoint_lock_path(dirs, &rec.endpoint))
        .map_err(|e| ServerError::StopFailed { endpoint: rec.endpoint.clone(), pid: rec.pid, detail: format!("{e:#}") })?;
    let Some(_lock) = taken else { return Ok(false) };
    if held(rec) {
        return Ok(false);
    }
    stop_locked(dirs, rec, bounds)?;
    Ok(true)
}

fn lock_for_stop(dirs: &Dirs, rec: &EngineRecord) -> Result<darkmux_types::flock::FlockGuard, ServerError> {
    let lock_path = engine_record::path_in(&dirs.records, &rec.endpoint).with_extension("server.lock");
    darkmux_types::flock::lock_exclusive(&lock_path)
        .map_err(|e| ServerError::StopFailed { endpoint: rec.endpoint.clone(), pid: rec.pid, detail: format!("{e:#}") })
}

/// Signals only a process the record matches, or the workers its exited leader left: #3497.
fn stop_locked(dirs: &Dirs, rec: &EngineRecord, bounds: Bounds) -> Result<bool, ServerError> {
    use darkmux_types::child_registry::{SIGKILL, SIGTERM};
    let failed = |detail: String| ServerError::StopFailed { endpoint: rec.endpoint.clone(), pid: rec.pid, detail };
    let mut signaled = false;
    // A stale record names a pid, and so a group, that may be someone else's now.
    if alive(rec) {
        signaled = true;
        signal_server(rec.pid, SIGTERM).map_err(|e| failed(format!("SIGTERM: {e}")))?;
        let exited = gone_within(rec, bounds);
        // A worker may have ignored SIGTERM; the group's id cannot be reused while a member is left: #3458.
        let _ = darkmux_types::child_registry::kill_group(rec.pid, SIGKILL);
        if !exited && alive(rec) {
            signal_server(rec.pid, SIGKILL).map_err(|e| failed(format!("SIGKILL: {e}")))?;
            gone_within(rec, bounds);
        }
    } else if left_workers(rec) {
        // Its server exited first; the group it led still holds the port, and is darkmux's: #3497.
        signaled = true;
        let _ = darkmux_types::child_registry::kill_group(rec.pid, SIGTERM);
        port_closed_within(rec.port, bounds);
        let _ = darkmux_types::child_registry::kill_group(rec.pid, SIGKILL);
    }
    if alive(rec) {
        return Err(failed("it is still running after SIGKILL".into()));
    }
    if signaled {
        port_closed_within(rec.port, bounds);
    }
    let _ = engine_record::remove_if_in(&dirs.records, rec);
    Ok(signaled)
}

fn port_closed_within(port: u16, bounds: Bounds) {
    let until = Instant::now() + bounds.stop_grace;
    while port_taken(port) && Instant::now() < until {
        std::thread::sleep(bounds.poll);
    }
}

/// The group and the server itself, which may have left it; only right after `alive(rec)`: #3458.
fn signal_server(pid: u32, sig: i32) -> std::io::Result<()> {
    use darkmux_types::child_registry::{kill_group, kill_pid};
    ok_if_gone(kill_group(pid, sig), || is_zombie(pid)).and_then(|()| ok_if_gone(kill_pid(pid, sig), || is_zombie(pid)))
}

/// macOS answers EPERM, not ESRCH, for a group whose only member is a zombie: #3458.
fn ok_if_gone(result: std::io::Result<()>, zombie: impl FnOnce() -> bool) -> std::io::Result<()> {
    use darkmux_types::child_registry::{EPERM, ESRCH};
    match result {
        Err(e) if e.raw_os_error() == Some(ESRCH) => Ok(()),
        Err(e) if e.raw_os_error() == Some(EPERM) && zombie() => Ok(()),
        other => other,
    }
}

fn gone_within(rec: &EngineRecord, bounds: Bounds) -> bool {
    let until = Instant::now() + bounds.stop_grace;
    while Instant::now() < until {
        if !alive(rec) {
            return true;
        }
        std::thread::sleep(bounds.poll.min(Duration::from_millis(100)));
    }
    false
}

pub fn port_taken(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listener {
    Darkmuxs,
    Nobody,
    Foreign(Vec<u32>),
    Unknown,
}

impl Listener {
    fn holder(self) -> Option<PortHolder> {
        match self {
            Listener::Darkmuxs => None,
            Listener::Nobody => Some(PortHolder::NoListener),
            Listener::Foreign(pids) => Some(PortHolder::Foreign(pids)),
            Listener::Unknown => Some(PortHolder::Unreadable),
        }
    }
}

/// A listing of sockets can fail for a moment: #3497.
const LISTENERS_RETRY: Duration = Duration::from_millis(100);

pub fn listener(rec: &EngineRecord) -> Listener {
    listener_by(rec, darkmux_platform::current())
}

pub fn listener_by(rec: &EngineRecord, host: &dyn darkmux_platform::Platform) -> Listener {
    let read = || host.tcp_listeners(rec.port);
    let pids = read().or_else(|| {
        std::thread::sleep(LISTENERS_RETRY);
        read()
    });
    let Some(pids) = pids else { return Listener::Unknown };
    if pids.is_empty() {
        return Listener::Nobody;
    }
    let foreign: Vec<u32> = pids.into_iter().filter(|&pid| pid != rec.pid && host.process_group(pid) != Some(rec.pid)).collect();
    if foreign.is_empty() {
        Listener::Darkmuxs
    } else {
        Listener::Foreign(foreign)
    }
}

/// Why: #3453 (a name proves nothing; every Flint server answers `flint`).
pub fn listens(rec: &EngineRecord) -> bool {
    listens_by(rec, darkmux_platform::current())
}

pub fn listens_by(rec: &EngineRecord, host: &dyn darkmux_platform::Platform) -> bool {
    listener_by(rec, host) == Listener::Darkmuxs
}

fn answers(port: u16, served_name: &str) -> bool {
    answers_within(port, served_name, Duration::from_secs(2))
}

fn answers_within(port: u16, served_name: &str, bound: Duration) -> bool {
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(bound).build();
    let Ok(resp) = agent.get(&format!("http://127.0.0.1:{port}/v1/models")).call() else { return false };
    let Ok(text) = resp.into_string() else { return false };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else { return false };
    doc.get("data")
        .and_then(|d| d.as_array())
        .is_some_and(|rows| rows.iter().any(|r| r.get("id").and_then(|i| i.as_str()) == Some(served_name)))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in engine answering `GET /v1/models` with `N`, the shape Tensorfold answers.
    const FAKE: &str = r#"
import json, signal, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
a = sys.argv[1:]
port = int(a[a.index("--port") + 1]); name = a[a.index("--name") + 1]
if "--fail" in a:
    print("fake engine: refusing to start", flush=True); sys.exit(3)
if "--slow" in a:
    time.sleep(float(a[a.index("--slow") + 1]))
if "--ignore-term" in a:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
if "--fork-child" in a:
    import subprocess
    child = subprocess.Popen(["sleep", "300"])
    open(a[a.index("--fork-child") + 1], "w").write(str(child.pid))
if "--stubborn-worker" in a:
    import os
    pid = os.fork()
    if pid == 0:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        time.sleep(300); os._exit(0)
    open(a[a.index("--stubborn-worker") + 1], "w").write(str(pid))
if "--leave-group-keep-worker" in a:
    import os
    if os.fork() == 0:
        time.sleep(300); os._exit(0)
    os.setpgid(0, os.getpgid(os.getppid()))
if "--leave-group" in a:
    import os
    os.setpgid(0, os.getpgid(os.getppid()))
if "--daemonize" in a:
    import os
    if os.fork() > 0:
        os._exit(0)
if "--touch" in a:
    open(a[a.index("--touch") + 1], "w").write("changed")
if "--silent-name" in a:
    name = "someone-else"
if "--no-bind" in a:
    time.sleep(300); sys.exit(0)
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        body = json.dumps({"object": "list", "data": [{"id": name}]}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(body)
    def log_message(self, *args): pass
# HTTPServer's server_bind looks up the host's FQDN, which can stall for
# tens of seconds on a CI runner; bind without it.
class S(HTTPServer):
    def server_bind(self):
        import socketserver
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "localhost", self.server_address[1]
S(("127.0.0.1", port), H).serve_forever()
"#;

    struct Fixture {
        _dir: tempfile::TempDir,
        dirs: Dirs,
        script: PathBuf,
    }

    /// A failed assertion must not leave a stand-in server running.
    impl Drop for Fixture {
        fn drop(&mut self) {
            for rec in engine_record::list_in(&self.dirs.records).0 {
                if rec.state_now() == ServerState::Running {
                    use darkmux_types::child_registry::{kill_group, kill_pid, SIGKILL};
                    let _ = kill_group(rec.pid, SIGKILL).or_else(|_| kill_pid(rec.pid, SIGKILL));
                }
            }
            reap_exited();
        }
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_engine.py");
        std::fs::write(&script, FAKE).unwrap();
        let dirs = Dirs { records: dir.path().join("run"), logs: dir.path().join("logs") };
        Fixture { _dir: dir, dirs, script }
    }

    // Why: #3488.
    use darkmux_types::test_ports::fixture_port as free_port;

    fn spec(f: &Fixture, endpoint: &str, model: &str, port: u16, extra: &[&str]) -> ServerSpec {
        let served_name = format!("darkmux:{model}");
        let mut argv: Vec<String> = ["python3", "-u", f.script.to_str().unwrap(), "serve", model, "--port"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        argv.extend([port.to_string(), "--name".into(), served_name.clone()]);
        argv.extend(extra.iter().map(|s| s.to_string()));
        ServerSpec {
            endpoint: endpoint.into(),
            engine: "tensorfold".into(),
            model: model.into(),
            n_ctx: 8192,
            port,
            served_name,
            argv,
            engine_version: "fake 1.2.4".into(),
            model_dir: None,
        }
    }

    fn quick() -> Bounds {
        Bounds { start: Duration::from_secs(20), stop_grace: Duration::from_secs(2), poll: Duration::from_millis(50) }
    }

    fn no_progress() -> impl FnMut(Progress) {
        |_| {}
    }

    fn not_held(_: &EngineRecord) -> bool {
        false
    }

    #[test]
    fn a_server_starts_is_reused_and_stops() {
        let f = fixture();
        let s = ServerSpec { model_dir: Some("/models/a".into()), ..spec(&f, "tf", "m/a", free_port(), &[]) };
        let mut seen = Vec::new();
        let first = ensure(&s, &f.dirs, quick(), &not_held, &mut |p| seen.push(p)).unwrap();
        let Ensured::Started(rec) = first else { panic!("started: {first:?}") };
        assert!(matches!(seen.first(), Some(Progress::Starting)) && matches!(seen.last(), Some(Progress::Ready { .. })), "{seen:?}");
        assert!(answers(s.port, &s.served_name));
        assert_eq!(running(&f.dirs, "tf"), Some(rec.clone()));
        assert_eq!(rec.model_dir, s.model_dir, "the record says which folder the server was started with");
        let again = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        assert_eq!(again, Ensured::Reused(rec.clone()), "the same command is reused, not restarted");
        stop(&f.dirs, &rec, quick()).unwrap();
        assert_eq!(rec.state_now(), ServerState::Exited);
        assert!(!port_taken(s.port), "the port is free after a stop");
        assert_eq!(running(&f.dirs, "tf"), None);
        assert_eq!(engine_record::read_in(&f.dirs.records, "tf").unwrap(), None, "the record is gone");
    }

    /// Why: #1257.
    #[test]
    fn a_servers_record_lists_the_files_it_loaded_unless_they_changed_while_it_did() {
        let f = fixture();
        let model = f._dir.path().join("model");
        std::fs::create_dir(&model).unwrap();
        std::fs::write(model.join("config.json"), "{}").unwrap();
        let start = |extra: &[&str]| {
            let s = ServerSpec { model_dir: Some(model.clone()), ..spec(&f, "tf", "m/a", free_port(), extra) };
            let got = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
            let rec = got.record().clone();
            assert_eq!(running(&f.dirs, "tf"), Some(rec.clone()), "what a later dispatch reads");
            stop(&f.dirs, &rec, quick()).unwrap();
            rec.model_files
        };
        assert_eq!(start(&[]), model_folder::list(&model));
        assert!(start(&[]).is_some());
        assert_eq!(start(&["--touch", model.join("config.json").to_str().unwrap()]), None);

        let dirs = Dirs { records: f._dir.path().join("config.txt").join("no"), logs: f.dirs.logs.clone() };
        std::fs::write(f._dir.path().join("config.txt"), "").unwrap();
        let s = ServerSpec { model_dir: Some(model.clone()), ..spec(&f, "tf", "m/a", free_port(), &[]) };
        let rec = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap().record().clone();
        let bare = EngineRecord { model_files: None, ..rec };
        assert_eq!(with_loaded_files(&dirs, bare.clone(), model_folder::list(&model)), bare, "a list nobody can read later");
    }

    #[test]
    fn another_model_on_the_endpoint_replaces_darkmuxs_server() {
        let f = fixture();
        let port = free_port();
        let a = ensure(&spec(&f, "tf", "m/a", port, &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        let mut seen = Vec::new();
        let b = ensure(&spec(&f, "tf", "m/b", port, &[]), &f.dirs, quick(), &not_held, &mut |p| seen.push(p)).unwrap();
        assert!(matches!(&b, Ensured::Started(r) if r.model == "m/b" && r.pid != a.record().pid), "{b:?}");
        assert_eq!(seen.first(), Some(&Progress::Replacing { model: "m/a".into() }));
        assert_eq!(a.record().state_now(), ServerState::Exited, "the old server is stopped");
        stop(&f.dirs, b.record(), quick()).unwrap();
    }

    /// The command must be what the profile says.
    #[test]
    fn a_changed_command_for_the_same_model_restarts_the_server() {
        let f = fixture();
        let port = free_port();
        let a = ensure(&spec(&f, "tf", "m/a", port, &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        let b = ensure(&spec(&f, "tf", "m/a", port, &["--keep-warm"]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        assert!(matches!(&b, Ensured::Started(r) if r.pid != a.record().pid), "{b:?}");
        assert_eq!(a.record().state_now(), ServerState::Exited);
        stop(&f.dirs, b.record(), quick()).unwrap();
    }

    #[test]
    fn a_port_something_else_holds_is_refused() {
        let f = fixture();
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = other.local_addr().unwrap().port();
        let err = ensure(&spec(&f, "tf", "m/a", port, &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap_err();
        assert_eq!(err.code(), "port_in_use");
        assert!(err.to_string().contains(&port.to_string()), "{err}");
        assert!(err.to_string().contains("before darkmux started its server"), "it says which check refused: {err}");
        assert_eq!(engine_record::read_in(&f.dirs.records, "tf").unwrap(), None);
    }

    /// Why: #3731. The server that works is not stopped for a start that cannot happen.
    #[test]
    fn an_endpoint_moved_to_a_taken_port_is_refused_with_its_server_still_up() {
        let f = fixture();
        let a = ensure(&spec(&f, "tf", "m/a", free_port(), &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = other.local_addr().unwrap().port();
        let err = ensure(&spec(&f, "tf", "m/a", taken, &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap_err();
        assert_eq!(err.code(), "port_in_use", "{err}");
        assert!(alive(a.record()), "the server on the old port still runs");
        let moved = ensure(&spec(&f, "tf", "m/a", free_port(), &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        assert!(!alive(a.record()), "a free port replaces it");
        stop(&f.dirs, moved.record(), quick()).unwrap();
    }

    #[test]
    fn a_server_that_exits_during_its_start_fails_naming_its_log() {
        let f = fixture();
        let err = ensure(&spec(&f, "tf", "m/a", free_port(), &["--fail"]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap_err();
        assert_eq!(err.code(), "model_start_failed");
        let msg = err.to_string();
        assert!(msg.contains("refusing to start") && msg.contains("tf.log"), "{msg}");
        assert_eq!(engine_record::read_in(&f.dirs.records, "tf").unwrap(), None);
    }

    #[test]
    fn a_server_that_does_not_answer_in_time_is_stopped() {
        let f = fixture();
        let s = spec(&f, "tf", "m/a", free_port(), &["--slow", "30"]);
        let bounds = Bounds { start: Duration::from_millis(600), ..quick() };
        let err = ensure(&s, &f.dirs, bounds, &not_held, &mut no_progress()).unwrap_err();
        assert!(err.to_string().contains("did not answer within"), "{err}");
        assert_eq!(engine_record::read_in(&f.dirs.records, "tf").unwrap(), None, "no record survives a failed start");
    }

    #[test]
    fn a_server_that_ignores_sigterm_is_killed_after_the_grace() {
        let f = fixture();
        let s = spec(&f, "tf", "m/a", free_port(), &["--ignore-term"]);
        let rec = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap().record().clone();
        let bounds = Bounds { stop_grace: Duration::from_millis(500), ..quick() };
        stop(&f.dirs, &rec, bounds).unwrap();
        assert_eq!(rec.state_now(), ServerState::Exited);
    }

    /// The "other process" is this test itself, so a wrong signal would end the test run.
    #[test]
    fn a_record_whose_pid_was_reused_is_never_signaled() {
        let f = fixture();
        let me = std::process::id();
        let stamp = darkmux_platform::current().process_start_stamp(me).expect("own start stamp");
        let mut stale = EngineRecord {
            schema: ENGINE_RECORD_SCHEMA,
            endpoint: "tf".into(),
            engine: "tensorfold".into(),
            model: "m/a".into(),
            n_ctx: 8192,
            port: free_port(),
            pid: me,
            start_stamp: stamp.wrapping_add(1),
            owner_pid: me,
            argv: vec![],
            log: f.dirs.log_for("tf"),
            started_at_ms: 0,
            engine_version: String::new(),
            model_dir: None,
            model_files: None,
        };
        engine_record::write_in(&f.dirs.records, &stale).unwrap();
        assert_eq!(stale.state_now(), ServerState::PidReused);
        assert_eq!(running(&f.dirs, "tf"), None, "a reused pid is not darkmux's server");
        assert_eq!(engine_record::read_in(&f.dirs.records, "tf").unwrap(), None, "and its record is removed");
        engine_record::write_in(&f.dirs.records, &stale).unwrap();
        stop(&f.dirs, &stale, quick()).unwrap();
        stale.start_stamp = stamp;
        assert_eq!(stale.state_now(), ServerState::Running, "still alive: never signaled");
    }

    fn pid_alive(pid: u32) -> bool {
        darkmux_types::residency_lease::process_alive(pid) && !is_zombie(pid)
    }

    /// Why: #3458.
    #[test]
    fn a_stop_takes_down_the_servers_forked_workers() {
        let f = fixture();
        let child_file = f.dirs.logs.with_extension("child");
        let s = spec(&f, "tf", "m/a", free_port(), &["--fork-child", child_file.to_str().unwrap()]);
        let rec = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap().record().clone();
        let child: u32 = std::fs::read_to_string(&child_file).unwrap().trim().parse().unwrap();
        assert!(pid_alive(child));
        stop(&f.dirs, &rec, quick()).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while pid_alive(child) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!pid_alive(child), "the forked worker died with its server");
    }

    /// Why: #3458.
    #[test]
    fn a_server_that_does_not_answer_under_its_name_is_not_reused() {
        let f = fixture();
        let silent = spec(&f, "tf", "m/a", free_port(), &["--silent-name"]);
        let up = spawn_and_record(&silent, &f.dirs).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while !port_taken(silent.port) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(alive(&up), "the silent server is up under the same command");
        let result = ensure(&silent, &f.dirs, Bounds { start: Duration::from_millis(800), ..quick() }, &not_held, &mut no_progress());
        assert!(!matches!(result, Ok(Ensured::Reused(_))), "never reused: {result:?}");
    }

    /// Why: #3458.
    #[test]
    fn a_record_that_cannot_be_written_leaves_no_server() {
        let f = fixture();
        std::fs::create_dir_all(&f.dirs.records).unwrap();
        std::fs::create_dir_all(&f.dirs.logs).unwrap();
        // The record file's own name is a directory, so the rename fails.
        std::fs::create_dir_all(engine_record::path_in(&f.dirs.records, "tf")).unwrap();
        let port = free_port();
        let err = ensure(&spec(&f, "tf", "m/a", port, &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap_err();
        assert_eq!(err.code(), "model_start_failed");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!port_taken(port), "no server survives a failed record write");
    }

    /// Why: #3458.
    #[test]
    fn a_dead_server_another_process_has_not_reaped_is_not_running() {
        let f = fixture();
        // A parent that never reaps its child: the child stays its zombie.
        let mut parent = Command::new("python3")
            .args(["-c", "import os,time,sys\npid=os.fork()\nif pid==0: os._exit(0)\nprint(pid,flush=True)\ntime.sleep(30)"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(parent.stdout.take().unwrap()), &mut line).unwrap();
        let zombie: u32 = line.trim().parse().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let stamp = darkmux_platform::current().process_start_stamp(zombie);
        let rec = EngineRecord {
            schema: ENGINE_RECORD_SCHEMA,
            endpoint: "tf".into(),
            engine: "tensorfold".into(),
            model: "m/a".into(),
            n_ctx: 8192,
            port: free_port(),
            pid: zombie,
            start_stamp: stamp.unwrap_or(1),
            owner_pid: parent.id(),
            argv: vec![],
            log: f.dirs.log_for("tf"),
            started_at_ms: 0,
            engine_version: String::new(),
            model_dir: None,
            model_files: None,
        };
        engine_record::write_in(&f.dirs.records, &rec).unwrap();
        assert_eq!(running(&f.dirs, "tf"), None, "a zombie is not a running server");
        let began = Instant::now();
        stop(&f.dirs, &rec, quick()).unwrap();
        assert!(began.elapsed() < Duration::from_secs(1), "a stop of a dead server does not wait out the grace");
        let _ = parent.kill();
        let _ = parent.wait();
    }

    /// Why: #3458.
    #[test]
    fn a_worker_that_ignores_sigterm_dies_with_the_stop() {
        let f = fixture();
        let file = f.dirs.logs.with_extension("worker");
        let s = spec(&f, "tf", "m/a", free_port(), &["--stubborn-worker", file.to_str().unwrap()]);
        let rec = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap().record().clone();
        let worker: u32 = std::fs::read_to_string(&file).unwrap().trim().parse().unwrap();
        stop(&f.dirs, &rec, Bounds { stop_grace: Duration::from_millis(500), ..quick() }).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while pid_alive(worker) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        let survived = pid_alive(worker);
        if survived {
            let _ = darkmux_types::child_registry::kill_pid(worker, darkmux_types::child_registry::SIGKILL);
        }
        assert!(!survived, "the SIGTERM-ignoring worker died with the stop");
    }

    /// Why: #3458.
    #[test]
    fn a_server_that_left_its_group_is_still_stopped() {
        let f = fixture();
        let s = spec(&f, "tf", "m/a", free_port(), &["--leave-group"]);
        let rec = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap().record().clone();
        stop(&f.dirs, &rec, quick()).unwrap();
        assert_eq!(rec.state_now(), ServerState::Exited);
    }

    struct Foreign(Child);

    impl Drop for Foreign {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn foreign(f: &Fixture, port: u16, name: &str, delay: &str) -> Foreign {
        let child = Command::new("python3")
            .args(["-u", f.script.to_str().unwrap(), "serve", "x", "--port", &port.to_string(), "--name", name, "--slow", delay])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Foreign(child)
    }

    /// Why: #3453.
    #[test]
    fn a_foreign_server_that_binds_during_the_start_is_never_taken_as_ready() {
        let f = fixture();
        let port = free_port();
        let s = spec(&f, "fl", "m/a", port, &["--no-bind"]);
        let mut other = foreign(&f, port, &s.served_name, "0.3");
        let err = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap_err();
        assert_eq!(err.code(), "port_in_use", "{err}");
        assert!(err.to_string().contains(&format!("pid {}", other.0.id())), "it names the listener: {err}");
        assert_eq!(engine_record::read_in(&f.dirs.records, "fl").unwrap(), None, "darkmux's server is unrecorded");
        assert!(matches!(other.0.try_wait(), Ok(None)), "the foreign server is untouched");
        assert!(answers(port, &s.served_name), "and still serving");
    }

    /// Why: #3453.
    #[test]
    fn a_live_record_behind_a_foreign_listener_is_never_reused() {
        let f = fixture();
        let port = free_port();
        let s = spec(&f, "fl", "m/a", port, &["--no-bind"]);
        let ours = spawn_and_record(&s, &f.dirs).unwrap();
        let _other = foreign(&f, port, &s.served_name, "0");
        let until = Instant::now() + Duration::from_secs(10);
        while !answers(port, &s.served_name) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(alive(&ours) && answers(port, &s.served_name), "the fixture holds: our record live, a foreign answer");
        let result = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress());
        assert!(!matches!(result, Ok(Ensured::Reused(_))), "never reused: {result:?}");
        assert_eq!(result.unwrap_err().code(), "port_in_use");
        assert!(!alive(&ours), "darkmux's own non-listening server was stopped");
    }

    /// Why: #3453.
    #[test]
    fn listens_is_the_recorded_servers_group_and_nothing_else() {
        let f = fixture();
        let s = spec(&f, "fl", "m/a", free_port(), &[]);
        let rec = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap().record().clone();
        assert!(listens(&rec));
        let other_port = free_port();
        let _other = foreign(&f, other_port, "x", "0");
        let until = Instant::now() + Duration::from_secs(10);
        while !port_taken(other_port) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!listens(&EngineRecord { port: other_port, ..rec.clone() }), "a foreign listener is not darkmux's");
        assert!(!listens(&EngineRecord { port: free_port(), ..rec.clone() }), "nothing listening is not darkmux's");
        stop(&f.dirs, &rec, quick()).unwrap();
    }

    /// Why: #3453.
    #[test]
    fn listens_is_false_when_the_host_cannot_say() {
        use darkmux_platform::FakePlatform;
        let f = fixture();
        let rec = EngineRecord {
            schema: ENGINE_RECORD_SCHEMA,
            endpoint: "fl".into(),
            engine: "flint".into(),
            model: "m".into(),
            n_ctx: 8,
            port: 9100,
            pid: 40,
            start_stamp: 1,
            owner_pid: 1,
            argv: vec![],
            log: f.dirs.log_for("fl"),
            started_at_ms: 0,
            engine_version: String::new(),
            model_dir: None,
            model_files: None,
        };
        let host = |listeners: Vec<u32>| FakePlatform {
            tcp_listeners: vec![(9100, listeners)],
            process_groups: vec![(41, 40), (99, 99)],
            ..Default::default()
        };
        assert!(listens_by(&rec, &host(vec![40])), "the server itself");
        assert!(listens_by(&rec, &host(vec![41])), "a worker in its group");
        assert!(!listens_by(&rec, &host(vec![41, 99])), "a foreign listener beside it");
        assert!(!listens_by(&rec, &host(vec![])), "nothing listening");
        let cannot_say = FakePlatform { tcp_listeners_unreadable: true, ..host(vec![40]) };
        assert!(!listens_by(&rec, &cannot_say), "a host that cannot say is not darkmux's");
    }

    /// Why: #3458.
    #[test]
    fn a_server_that_left_its_group_behind_a_worker_is_still_stopped() {
        let f = fixture();
        let s = spec(&f, "tf", "m/a", free_port(), &["--leave-group-keep-worker"]);
        let rec = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap().record().clone();
        stop(&f.dirs, &rec, Bounds { stop_grace: Duration::from_millis(500), ..quick() }).unwrap();
        assert_eq!(rec.state_now(), ServerState::Exited);
    }

    /// Kills the group when dropped, so a worker a failed assertion left does not outlive the test.
    struct KillGroup(u32);

    impl Drop for KillGroup {
        fn drop(&mut self) {
            let _ = darkmux_types::child_registry::kill_group(self.0, darkmux_types::child_registry::SIGKILL);
        }
    }

    fn leader_gone_worker_serving(f: &Fixture, endpoint: &str, port: u16) -> (EngineRecord, KillGroup) {
        let rec = spawn_and_record(&spec(f, endpoint, "m/a", port, &["--daemonize"]), &f.dirs).unwrap();
        let guard = KillGroup(rec.pid);
        let until = Instant::now() + Duration::from_secs(10);
        while (alive(&rec) || !port_taken(port)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(&rec) && port_taken(port), "the fixture holds: the leader is gone and its worker serves");
        (rec, guard)
    }

    /// Why: #3497.
    #[test]
    fn a_stop_takes_down_the_workers_a_gone_leader_left() {
        let f = fixture();
        let port = free_port();
        let (rec, _guard) = leader_gone_worker_serving(&f, "tf", port);
        stop(&f.dirs, &rec, quick()).unwrap();
        assert!(!port_taken(port), "the worker its leader left is gone with the stop");
    }

    /// Why: #3497.
    #[test]
    fn a_gone_leaders_worker_is_cleared_not_read_as_someone_elses() {
        let f = fixture();
        let port = free_port();
        let (rec, _guard) = leader_gone_worker_serving(&f, "tf", port);
        assert_eq!(running(&f.dirs, "tf"), None, "the gone leader is not a running server");
        assert_eq!(engine_record::read_in(&f.dirs.records, "tf").unwrap(), Some(rec), "its record stays for the start to clear");
        let started = ensure(&spec(&f, "tf", "m/b", port, &[]), &f.dirs, quick(), &not_held, &mut no_progress());
        let started = started.unwrap_or_else(|e| panic!("started: {e}"));
        assert!(matches!(&started, Ensured::Started(r) if r.model == "m/b"), "{started:?}");
        stop(&f.dirs, started.record(), quick()).unwrap();
    }

    /// Why: #3497.
    #[test]
    fn listens_asks_the_host_again_once_when_it_cannot_say() {
        use darkmux_platform::FakePlatform;
        let f = fixture();
        let rec = EngineRecord {
            schema: ENGINE_RECORD_SCHEMA,
            endpoint: "fl".into(),
            engine: "flint".into(),
            model: "m".into(),
            n_ctx: 8,
            port: 9100,
            pid: 40,
            start_stamp: 1,
            owner_pid: 1,
            argv: vec![],
            log: f.dirs.log_for("fl"),
            started_at_ms: 0,
            engine_version: String::new(),
            model_dir: None,
            model_files: None,
        };
        let host = |unreadable: u32| FakePlatform {
            tcp_listeners: vec![(9100, vec![40])],
            tcp_listeners_unreadable_reads: std::sync::atomic::AtomicU32::new(unreadable),
            ..Default::default()
        };
        assert!(listens_by(&rec, &host(1)), "the second read answers");
        assert!(!listens_by(&rec, &host(2)), "two reads that cannot say are not darkmux's");
    }

    /// Why: #3497.
    #[test]
    fn a_held_server_is_never_replaced_by_another_command() {
        let f = fixture();
        let port = free_port();
        let a = ensure(&spec(&f, "tf", "m/a", port, &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        let mut seen = Vec::new();
        let err = ensure(&spec(&f, "tf", "m/b", port, &[]), &f.dirs, quick(), &|_| true, &mut |p| seen.push(p)).unwrap_err();
        assert_eq!(err.code(), "busy", "{err}");
        assert!(err.to_string().contains("`m/a`"), "{err}");
        assert!(alive(a.record()), "the held server is untouched");
        assert!(seen.is_empty(), "nothing is replaced or started: {seen:?}");
        stop(&f.dirs, a.record(), quick()).unwrap();
    }

    /// Why: #3497.
    #[test]
    fn a_held_server_that_does_not_answer_in_time_is_reused() {
        let f = fixture();
        let silent = spec(&f, "tf", "m/a", free_port(), &["--silent-name"]);
        let up = spawn_and_record(&silent, &f.dirs).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while !port_taken(silent.port) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        let again = ensure(&silent, &f.dirs, quick(), &|_| true, &mut no_progress()).unwrap();
        assert_eq!(again, Ensured::Reused(up.clone()));
        assert!(alive(&up));
        stop(&f.dirs, &up, quick()).unwrap();
    }

    /// Why: #3497.
    #[test]
    fn a_stop_to_make_room_leaves_a_held_server_running() {
        let f = fixture();
        let a = ensure(&spec(&f, "tf", "m/a", free_port(), &[]), &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        assert_eq!(stop_unless_held(&f.dirs, a.record(), quick(), &|_| true), Ok(false));
        assert!(alive(a.record()), "held: left running");
        assert_eq!(stop_unless_held(&f.dirs, a.record(), quick(), &not_held), Ok(true));
        assert_eq!(a.record().state_now(), ServerState::Exited);
    }

    /// Why: #3497.
    #[test]
    fn a_reused_pids_group_on_the_port_is_never_signaled() {
        let f = fixture();
        let port = free_port();
        let mut other = Command::new("python3");
        other
            .args(["-u", f.script.to_str().unwrap(), "serve", "x", "--port", &port.to_string(), "--name", "x"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        std::os::unix::process::CommandExt::process_group(&mut other, 0);
        let other = Foreign(other.spawn().unwrap());
        let _guard = KillGroup(other.0.id());
        let until = Instant::now() + Duration::from_secs(10);
        while !port_taken(port) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        let pid = other.0.id();
        let stamp = darkmux_platform::current().process_start_stamp(pid).expect("its start stamp");
        let rec = EngineRecord {
            schema: ENGINE_RECORD_SCHEMA,
            endpoint: "tf".into(),
            engine: "tensorfold".into(),
            model: "m/a".into(),
            n_ctx: 8192,
            port,
            pid,
            start_stamp: stamp.wrapping_add(1),
            owner_pid: pid,
            argv: vec![],
            log: f.dirs.log_for("tf"),
            started_at_ms: 0,
            engine_version: String::new(),
            model_dir: None,
            model_files: None,
        };
        assert_eq!(rec.state_now(), ServerState::PidReused);
        engine_record::write_in(&f.dirs.records, &rec).unwrap();
        stop(&f.dirs, &rec, quick()).unwrap();
        assert!(port_taken(port), "the other process's server still answers: never signaled");
    }

    /// Why: #3497.
    #[test]
    fn a_held_server_whose_leader_is_gone_is_never_replaced() {
        let f = fixture();
        let port = free_port();
        let (rec, _guard) = leader_gone_worker_serving(&f, "tf", port);
        let before = darkmux_platform::current().tcp_listeners(port);
        let asked = std::cell::Cell::new(0);
        let held = |_: &EngineRecord| {
            asked.set(asked.get() + 1);
            true
        };
        let other = ensure(&spec(&f, "tf", "m/b", port, &[]), &f.dirs, quick(), &held, &mut no_progress());
        assert!(asked.get() > 0, "the lease was asked");
        assert_eq!(darkmux_platform::current().tcp_listeners(port), before, "the worker still serves the port");
        assert_eq!(other.map_err(|e| e.code()), Err("busy"));
        let same = ensure(&spec(&f, "tf", "m/a", port, &["--daemonize"]), &f.dirs, quick(), &held, &mut no_progress());
        assert_eq!(same, Ok(Ensured::Reused(rec)));
    }

    /// Why: #3458.
    #[test]
    fn a_signal_to_a_gone_process_is_success_and_nothing_else_is() {
        use darkmux_types::child_registry::{EPERM, ESRCH};
        let err = |code| Err(std::io::Error::from_raw_os_error(code));
        let never = || -> bool { panic!("zombie is asked only for EPERM") };
        assert!(ok_if_gone(Ok(()), never).is_ok());
        assert!(ok_if_gone(err(ESRCH), never).is_ok(), "no such process: already gone");
        assert!(ok_if_gone(err(EPERM), || true).is_ok(), "EPERM for a zombie: gone");
        assert_eq!(ok_if_gone(err(EPERM), || false).unwrap_err().raw_os_error(), Some(EPERM), "EPERM for a live process");
        // EINVAL: 22 on macOS and Linux alike.
        assert_eq!(ok_if_gone(err(22), never).unwrap_err().raw_os_error(), Some(22));
    }

    struct Reaped(Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = darkmux_types::child_registry::kill_group(self.0.id(), darkmux_types::child_registry::SIGKILL);
            let _ = self.0.wait();
        }
    }

    fn record_of(f: &Fixture, endpoint: &str, engine: &str, pid: u32, port: u16, argv: &[&str]) -> EngineRecord {
        let stamp = (0..50).find_map(|_| {
            std::thread::sleep(Duration::from_millis(10));
            darkmux_platform::current().process_start_stamp(pid)
        });
        EngineRecord {
            schema: ENGINE_RECORD_SCHEMA,
            endpoint: endpoint.into(),
            engine: engine.into(),
            model: "m/a".into(),
            n_ctx: 8192,
            port,
            pid,
            start_stamp: stamp.unwrap_or(1),
            owner_pid: std::process::id(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            log: f.dirs.log_for(endpoint),
            started_at_ms: 1_000,
            engine_version: "fake 1.2.4".into(),
            model_dir: None,
            model_files: None,
        }
    }

    /// Why: #3450.
    #[test]
    fn a_listing_names_darkmuxs_live_servers_and_changes_nothing() {
        let f = fixture();
        let s = spec(&f, "tf", "m/a", free_port(), &[]);
        let up = ensure(&s, &f.dirs, quick(), &not_held, &mut no_progress()).unwrap();
        let mut starting = Command::new("sleep");
        starting.arg("30");
        std::os::unix::process::CommandExt::process_group(&mut starting, 0);
        let starting = Reaped(starting.spawn().unwrap());
        let starting_rec = record_of(&f, "zz", "tensorfold", starting.0.id(), free_port(), &["tf", "--name", "darkmux:m/a"]);
        engine_record::write_in(&f.dirs.records, &starting_rec).unwrap();
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_pid = gone.id();
        gone.wait().unwrap();
        let stale = EngineRecord { start_stamp: 7, ..record_of(&f, "old", "tensorfold", gone_pid, free_port(), &[]) };
        engine_record::write_in(&f.dirs.records, &stale).unwrap();

        let listed = listed(&f.dirs);
        let rows: Vec<(&str, bool)> = listed.iter().map(|l| (l.endpoint.as_str(), l.answering)).collect();
        assert_eq!(rows, vec![("tf", true), ("zz", false)], "{listed:?}");
        let tf = &listed[0];
        assert_eq!((tf.model.as_str(), tf.served_name.as_str(), tf.port, tf.pid), ("m/a", "darkmux:m/a", s.port, up.record().pid));
        assert_eq!(tf.n_ctx, 8192);
        assert_eq!(listed[1].served_name, "darkmux:m/a");
        assert!(engine_record::read_in(&f.dirs.records, "old").unwrap().is_some(), "a listing removes nothing");
        stop(&f.dirs, up.record(), quick()).unwrap();
    }

    /// Why: #3453.
    #[test]
    fn a_servers_wire_name_is_flint_for_rec_and_its_name_flag_otherwise() {
        let f = fixture();
        let tf = record_of(&f, "tf", "tensorfold", 2, 1, &["tf", "serve", "m", "--name", "darkmux:m"]);
        assert_eq!(served_name(&tf), "darkmux:m");
        let fl = record_of(&f, "fl", "flint", 2, 1, &["rec-mlx", "serve", "flint", "--name", "x"]);
        assert_eq!(served_name(&fl), "flint");
        assert_eq!(served_name(&record_of(&f, "tf", "tensorfold", 2, 1, &["tf"])), "", "no name flag, no name");
    }

    /// Why: #3450.
    #[test]
    fn the_server_serving_a_model_is_its_endpoints_with_its_id() {
        let f = fixture();
        let mut live = Command::new("sleep");
        live.arg("30");
        std::os::unix::process::CommandExt::process_group(&mut live, 0);
        let live = Reaped(live.spawn().unwrap());
        engine_record::write_in(&f.dirs.records, &record_of(&f, "tf", "tensorfold", live.0.id(), 1, &[])).unwrap();
        let model = |id: &str, endpoint: &str| darkmux_types::ProfileModel {
            id: id.into(),
            endpoint: Some(darkmux_types::ModelEndpoint::reference(endpoint)),
            ..Default::default()
        };
        assert_eq!(serving(&f.dirs, &model("m/a", "tf")).map(|r| r.pid), Some(live.0.id()));
        assert_eq!(serving(&f.dirs, &model("m/b", "tf")), None, "another model on the endpoint");
        assert_eq!(serving(&f.dirs, &model("m/a", "other")), None, "another endpoint");
    }

    /// Why: #3450.
    #[test]
    fn a_stop_says_whether_it_stopped_held_or_found_nothing() {
        let f = fixture();
        let live = Reaped({
            let mut c = Command::new("sleep");
            c.arg("30");
            std::os::unix::process::CommandExt::process_group(&mut c, 0);
            c.spawn().unwrap()
        });
        let rec = record_of(&f, "tf", "tensorfold", live.0.id(), free_port(), &[]);
        engine_record::write_in(&f.dirs.records, &rec).unwrap();
        assert_eq!(stop_if_idle(&f.dirs, &rec, quick(), &|_| true), Ok(StopOutcome::Held));
        assert_eq!(stop_if_idle(&f.dirs, &rec, quick(), &not_held), Ok(StopOutcome::Stopped));
        assert_eq!(stop_if_idle(&f.dirs, &rec, quick(), &not_held), Ok(StopOutcome::NotRunning), "nothing left to signal");
    }

    /// Why: #3450.
    #[test]
    fn a_thermal_stop_ignores_leases_never_a_process_its_record_does_not_match() {
        let f = fixture();
        let spawn = || {
            let mut c = Command::new("sleep");
            c.arg("30");
            std::os::unix::process::CommandExt::process_group(&mut c, 0);
            Reaped(c.spawn().unwrap())
        };
        let held = spawn();
        let rec = record_of(&f, "tf", "tensorfold", held.0.id(), free_port(), &[]);
        engine_record::write_in(&f.dirs.records, &rec).unwrap();
        assert_eq!(stop_for_thermal(&f.dirs, &rec, quick()), Ok(StopOutcome::Stopped));
        assert!(!alive(&rec), "stopped whatever leases it");
        let stranger = spawn();
        let reused = EngineRecord { start_stamp: 7, ..record_of(&f, "zz", "tensorfold", stranger.0.id(), free_port(), &[]) };
        engine_record::write_in(&f.dirs.records, &reused).unwrap();
        assert_eq!(stop_for_thermal(&f.dirs, &reused, quick()), Ok(StopOutcome::NotRunning));
        assert!(darkmux_platform::current().process_start_stamp(stranger.0.id()).is_some(), "a reused pid is never signaled");
    }

    /// Why: #3450.
    #[test]
    fn a_servers_memory_is_its_groups_footprint_never_rss() {
        let flint = |pid: u32| (pid == 43963).then_some(24_000_000_000u64);
        assert_eq!(memory_in(43963, Some("  43963  43963\n"), &flint), Some(24_000_000_000));
        let rows = "  100  100\n  101  100\n  300  300\n";
        let fp = |pid: u32| match pid {
            100 => Some(10 << 20),
            101 => Some(20_000_000_000),
            300 => Some(5_000_000_000),
            _ => None,
        };
        assert_eq!(memory_in(100, Some(rows), &fp), Some((10 << 20) + 20_000_000_000));
        assert_eq!(memory_in(100, None, &fp), Some(10 << 20), "no process listing: the leader alone");
        assert_eq!(memory_in(100, Some(rows), &|p| (p != 100).then_some(1)), None, "no footprint for the leader: not measured");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & sleep 30"]);
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let group = Reaped(cmd.spawn().unwrap());
        std::thread::sleep(Duration::from_millis(300));
        let host = darkmux_platform::current();
        if let Some(leader) = host.process_footprint(group.0.id()) {
            let total = memory(group.0.id()).expect("measured");
            assert!(total > leader, "the forked child counts too: {total} vs the leader's {leader}");
        }
    }

    /// Why: #3450.
    #[test]
    fn a_thermal_stop_does_not_wait_out_a_held_endpoint_lock() {
        let f = fixture();
        let server = Reaped({
            let mut c = Command::new("sleep");
            c.arg("30");
            std::os::unix::process::CommandExt::process_group(&mut c, 0);
            c.spawn().unwrap()
        });
        let rec = record_of(&f, "tf", "tensorfold", server.0.id(), free_port(), &[]);
        engine_record::write_in(&f.dirs.records, &rec).unwrap();
        let lock_path = engine_record::path_in(&f.dirs.records, "tf").with_extension("server.lock");
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _held = darkmux_types::flock::lock_exclusive(&lock_path).unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(10));
        });
        held_rx.recv().unwrap();
        let started = Instant::now();
        let outcome = stop_for_thermal(&f.dirs, &rec, quick());
        let took = started.elapsed();
        assert_eq!(outcome, Ok(StopOutcome::StoppedWithoutLock));
        assert!(took < Duration::from_millis(3500), "the stop waited {took:?} on a held lock");
        assert!(!alive(&rec), "the server is stopped");
        let stranger = EngineRecord { start_stamp: 7, ..rec.clone() };
        engine_record::write_in(&f.dirs.records, &stranger).unwrap();
        assert_eq!(stop_for_thermal(&f.dirs, &stranger, quick()), Ok(StopOutcome::NotRunning), "identity still decides");
        drop(holder);
    }
}
