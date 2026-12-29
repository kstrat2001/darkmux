//! (#95) Phase and mission lifecycle transitions: load, check the state machine, save atomically, then emit a flow
//! record (non-fatal, since the JSON is the authority). No verb moves a phase by hand (#2954).

use crate::loader::load_phases;
use crate::state_file::{parse_state, StateKind};
use crate::types::{Mission, MissionStatus, NodeStatus, Phase, PhaseStatus};
use darkmux_flow as flow;
use darkmux_flow::{Category, FlowRecord, Level, OpenPayload, Stage, Tier};
use darkmux_types::session_id::{RunId, SessionId};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};


pub(crate) fn mission_dir(mission_id: &str) -> PathBuf {
    crate::loader::missions_dir().join(mission_id)
}

pub fn mission_path(mission_id: &str) -> PathBuf {
    mission_dir(mission_id).join("mission.json")
}

/// (#1284) Not versioned per run: a re-run overwrites the prior envelope, as it does `mission.json`.
pub fn envelope_path(mission_id: &str) -> PathBuf {
    mission_dir(mission_id).join("envelope.json")
}

/// Held by the `mission launch` process for its whole life; the OS frees it however that ends. Why: #3743.
fn launch_lock_path(mission_id: &str) -> PathBuf {
    mission_dir(mission_id).join("launch.lock")
}

pub fn hold_launch_lock(mission_id: &str) -> Result<Option<darkmux_types::flock::FlockGuard>> {
    darkmux_types::flock::try_lock_exclusive(&launch_lock_path(mission_id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchState {
    Running,
    Ended,
    /// A launch by a darkmux from before the lock, or a lock that cannot be read.
    Unknown,
}

pub fn launch_state(mission_id: &str) -> LaunchState {
    if !launch_lock_path(mission_id).exists() {
        return LaunchState::Unknown;
    }
    match hold_launch_lock(mission_id) {
        Ok(Some(_)) => LaunchState::Ended,
        Ok(None) => LaunchState::Running,
        Err(_) => LaunchState::Unknown,
    }
}

/// (#1284) Persisted so a viewer reads a mission's last-run outcome without re-deriving it from flow records.
pub fn save_envelope(mission_id: &str, envelope: &crate::envelope::MissionEnvelope) -> Result<()> {
    save_json(&envelope_path(mission_id), envelope)
}

pub fn load_envelope(mission_id: &str) -> Result<Option<crate::envelope::MissionEnvelope>> {
    let path = envelope_path(mission_id);
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    let envelope = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(envelope))
}

/// (#1284) A launched instance's frozen copy of its fully resolved config, so editing or deleting the source config
/// never changes the record of the graph it ran.
pub fn config_snapshot_path(mission_id: &str) -> PathBuf {
    mission_dir(mission_id).join("config-snapshot.json")
}

pub fn save_config_snapshot(mission_id: &str, config: &crate::mission_config::MissionConfig) -> Result<()> {
    save_json(&config_snapshot_path(mission_id), config)
}

/// (#2299) The mint's prune report: what was declared, what was minted, and every item left out with its reason.
pub fn graph_report_path(mission_id: &str) -> PathBuf {
    mission_dir(mission_id).join("graph-report.json")
}

pub fn save_graph_report(mission_id: &str, report: &crate::mission_config::prune::PruneReport) -> Result<()> {
    let path = graph_report_path(mission_id);
    // (#3035) Stamped with its data-shape version on every save.
    let mut doc = serde_json::to_value(report).with_context(|| format!("serializing to {}", path.display()))?;
    darkmux_types::data_version::stamp(&mut doc, darkmux_types::data_version::GRAPH_REPORT_SCHEMA_VERSION);
    save_value(&path, &doc)
}

/// `Ok(None)` when the run predates the report or its minting path never prunes.
pub fn load_graph_report(mission_id: &str) -> Result<Option<crate::mission_config::prune::PruneReport>> {
    let path = graph_report_path(mission_id);
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let doc: serde_json::Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let known = darkmux_types::data_version::GRAPH_REPORT_SCHEMA_VERSION;
    if let Some(v) = darkmux_types::data_version::newer(&doc, known) {
        bail!("{}: {}", path.display(), darkmux_types::data_version::newer_refusal("graph report", &v, known));
    }
    let report = serde_json::from_value(doc).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(report))
}

pub fn load_config_snapshot(mission_id: &str) -> Result<Option<crate::mission_config::MissionConfig>> {
    let path = config_snapshot_path(mission_id);
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    let config = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(config))
}

/// Refuses any identifier that could traverse outside its mission directory: #3741.
fn check_path_segment(label: &str, value: &str) -> Result<()> {
    if value.is_empty() || value == "." || value.contains(['/', '\\', '\0']) || value.contains("..") {
        bail!("{label} is not a safe path segment: {value:?}");
    }
    Ok(())
}

pub fn save_mission(mission: &Mission) -> Result<()> {
    check_path_segment("mission id", &mission.id)?;
    save_state(StateKind::Mission, &mission_path(&mission.id), mission)
}

pub fn save_phase(phase: &Phase) -> Result<()> {
    check_path_segment("mission id", &phase.mission_id)?;
    check_path_segment("phase id", &phase.id)?;
    save_state(StateKind::Phase, &phase_path(&phase.mission_id, &phase.id), phase)
}

pub fn phases_dir(mission_id: &str) -> PathBuf {
    mission_dir(mission_id).join("phases")
}

pub fn phase_path(mission_id: &str, phase_id: &str) -> PathBuf {
    phases_dir(mission_id).join(format!("{phase_id}.json"))
}

// (#1230) One file per Task and per Step, nested under the phase, so a status flip is a small atomic write, never a
// read-modify-write of the whole graph.

pub fn tasks_dir(mission_id: &str, phase_id: &str) -> PathBuf {
    mission_dir(mission_id).join("tasks").join(phase_id)
}

pub fn task_path(mission_id: &str, phase_id: &str, task_id: &str) -> PathBuf {
    tasks_dir(mission_id, phase_id).join(format!("{task_id}.json"))
}

pub fn steps_dir(mission_id: &str, phase_id: &str) -> PathBuf {
    mission_dir(mission_id).join("steps").join(phase_id)
}

pub fn step_path(mission_id: &str, phase_id: &str, step_id: &str) -> PathBuf {
    steps_dir(mission_id, phase_id).join(format!("{step_id}.json"))
}

pub fn save_task(mission_id: &str, task: &crate::types::Task) -> Result<()> {
    check_path_segment("mission id", mission_id)?;
    check_path_segment("phase id", &task.phase_id)?;
    check_path_segment("task id", &task.id)?;
    save_state(StateKind::Task, &task_path(mission_id, &task.phase_id, &task.id), task)
}

pub fn load_task(mission_id: &str, phase_id: &str, task_id: &str) -> Result<crate::types::Task> {
    check_path_segment("mission id", mission_id)?;
    check_path_segment("phase id", phase_id)?;
    check_path_segment("task id", task_id)?;
    let path = task_path(mission_id, phase_id, task_id);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    parse_state(StateKind::Task, &path, &text)
}

pub fn load_tasks_for_phase(mission_id: &str, phase_id: &str) -> Result<Vec<crate::types::Task>> {
    check_path_segment("mission id", mission_id)?;
    check_path_segment("phase id", phase_id)?;
    load_json_dir(StateKind::Task, &tasks_dir(mission_id, phase_id))
}

/// The caller supplies `phase_id`: a `Step` carries only its `task_id`.
pub fn save_step(mission_id: &str, phase_id: &str, step: &crate::types::Step) -> Result<()> {
    check_path_segment("mission id", mission_id)?;
    check_path_segment("phase id", phase_id)?;
    check_path_segment("step id", &step.id)?;
    save_state(StateKind::Step, &step_path(mission_id, phase_id, &step.id), step)
}

pub fn load_step(mission_id: &str, phase_id: &str, step_id: &str) -> Result<crate::types::Step> {
    check_path_segment("mission id", mission_id)?;
    check_path_segment("phase id", phase_id)?;
    check_path_segment("step id", step_id)?;
    let path = step_path(mission_id, phase_id, step_id);
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    parse_state(StateKind::Step, &path, &text)
}

pub fn load_steps_for_phase(mission_id: &str, phase_id: &str) -> Result<Vec<crate::types::Step>> {
    check_path_segment("mission id", mission_id)?;
    check_path_segment("phase id", phase_id)?;
    load_json_dir(StateKind::Step, &steps_dir(mission_id, phase_id))
}

/// (#1230) A missing directory is an empty `Vec`: the normal state for a phase with no graph.
fn load_json_dir<T: serde::de::DeserializeOwned>(kind: StateKind, dir: &std::path::Path) -> Result<Vec<T>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading dir {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    entries.sort();
    for path in entries {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        out.push(parse_state(kind, &path, &text)?);
    }
    Ok(out)
}


fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}


/// Why: #255. The fsyncs of the temp file and the parent directory make the rename survive power failure.
fn save_json<T: serde::Serialize>(path: &std::path::Path, value: &T) -> Result<()> {
    let doc = serde_json::to_value(value).with_context(|| format!("serializing to {}", path.display()))?;
    save_value(path, &doc)
}

/// Stamps the data-shape marker on every save, so the file names the binary that wrote it (#3035).
fn save_state<T: serde::Serialize>(kind: StateKind, path: &std::path::Path, value: &T) -> Result<()> {
    let mut doc = serde_json::to_value(value).with_context(|| format!("serializing to {}", path.display()))?;
    darkmux_types::data_version::stamp(&mut doc, kind.schema_version());
    save_value(path, &doc)
}

fn save_value(path: &std::path::Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(value)
        .with_context(|| format!("serializing to {}", path.display()))?;
    replace_atomic(path, (body + "\n").as_bytes(), || Ok(()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Committed {
    Created,
    /// A write-once target already existed; it was left untouched.
    AlreadyPresent,
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// (#3074) Unique per call (pid plus a counter), so two writers never share a temp inode. A crash
/// leaves a harmless `.<name>.tmp.*` orphan; readers open only the final name.
fn unique_tmp_path(path: &std::path::Path) -> Result<std::path::PathBuf> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("record path {} has no file name", path.display()))?;
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(path.with_file_name(format!(".{name}.tmp.{}.{seq}", std::process::id())))
}

fn write_new_owner_only(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// A hard link refused because the filesystem cannot link, not because of a race.
pub(crate) fn link_unsupported(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied)
}

/// (#3074) Write-once fallback for link-less filesystems: still `create_new`, and a failed write removes its partial
/// file rather than leaving a torn record.
pub(crate) fn create_new_in_place(path: &std::path::Path, bytes: &[u8]) -> Result<Committed> {
    match write_new_owner_only(path, bytes) {
        Ok(()) => Ok(Committed::Created),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Committed::AlreadyPresent),
        Err(e) => {
            let _ = fs::remove_file(path);
            Err(e).with_context(|| format!("creating {}", path.display()))
        }
    }
}

/// (#3074) Write-once: temp, fsync, then a hard link, which fails rather than replaces, so no reader sees a torn file.
/// A link-less volume (FAT, some network or FUSE mounts) falls back to `create_new`, which is not crash-atomic.
pub(crate) fn commit_write_once(
    path: &std::path::Path,
    bytes: &[u8],
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<Committed> {
    commit_write_once_with(path, bytes, before_commit, |a, b| fs::hard_link(a, b))
}

/// (#3074) [`commit_write_once`] with the link call injectable, so tests can force the link-less fallback.
pub(crate) fn commit_write_once_with(
    path: &std::path::Path,
    bytes: &[u8],
    before_commit: impl FnOnce() -> Result<()>,
    link: impl FnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> Result<Committed> {
    let dir = path.parent().with_context(|| format!("record path {} has no parent", path.display()))?;
    let tmp = unique_tmp_path(path)?;
    write_new_owner_only(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    let outcome = before_commit().and_then(|()| match link(&tmp, path) {
        Ok(()) => Ok(Committed::Created),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Committed::AlreadyPresent),
        Err(e) if link_unsupported(&e) => create_new_in_place(path, bytes),
        Err(e) => Err(e).with_context(|| format!("linking {} -> {}", tmp.display(), path.display())),
    });
    let _ = fs::remove_file(&tmp);
    if outcome? == Committed::Created {
        fsync_dir(dir).with_context(|| format!("fsync dir {}", dir.display()))?;
        return Ok(Committed::Created);
    }
    Ok(Committed::AlreadyPresent)
}

/// (#3074) Unique temp, fsync, rename: a failure before the rename leaves the previous bytes intact.
pub(crate) fn replace_atomic(
    path: &std::path::Path,
    bytes: &[u8],
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let dir = path.parent().with_context(|| format!("record path {} has no parent", path.display()))?;
    let tmp = unique_tmp_path(path)?;
    write_new_owner_only(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    let outcome = before_commit().and_then(|()| {
        fs::rename(&tmp, path)
            .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))
    });
    if outcome.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    outcome?;
    fsync_dir(dir).with_context(|| format!("fsync dir {}", dir.display()))
}

pub(crate) fn fsync_dir(dir: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        let f = fs::File::open(dir)
            .with_context(|| format!("open dir {} for fsync", dir.display()))?;
        f.sync_all()
            .with_context(|| format!("sync_all on dir {}", dir.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}


pub(crate) fn load_phase(mission_id: &str, phase_id: &str) -> Result<Phase> {
    let path = phase_path(mission_id, phase_id);
    if !path.is_file() {
        anyhow::bail!(
            "no phase with id `{phase_id}` found at {} (mission `{mission_id}`)",
            path.display()
        );
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    parse_state(StateKind::Phase, &path, &text)
}

/// (#148) Scans every mission for a bare phase id. A duplicate is possible only mid-migration: the first in
/// `(mission_id, phase_id)` order wins and a flow record says so.
pub(crate) fn load_phase_by_id(phase_id: &str) -> Result<Phase> {
    let all = load_phases()?;
    let mut matches: Vec<&Phase> = all.iter().filter(|s| s.id == phase_id).collect();
    match matches.as_slice() {
        [] => anyhow::bail!(
            "no phase with id `{phase_id}` found in any mission under {}",
            crate::loader::missions_dir().display()
        ),
        [_one] => Ok(matches.remove(0).clone()),
        _ => {
            matches.sort_by_key(|s| (s.mission_id.as_str(), s.id.as_str()));
            let chosen = matches[0];
            let count = matches.len();
            let _ = flow::record(FlowRecord {
                ts: flow::ts_utc_now(),
                level: Level::Warn,
                category: Category::Machinery,
                tier: Tier::Operator,
                stage: Stage::Scope,
                action: darkmux_flow::FlowAction::PhaseIdAmbiguous,
                handle: format!(
                    "phase id `{phase_id}` found in {count} missions; using `{}`",
                    chosen.mission_id
                ),
                phase_id: Some(phase_id.to_string()),
                session_id: None,
                execution_id: None,
                source: Some(darkmux_flow::FlowSource::PhaseLifecycle),
                model: None,
                reasoning: None,
                mission_id: Some(chosen.mission_id.clone()),
                machine_id: None,
                machine_uid: None,
                prev_hash: None,
                hash: None,
                payload: None,
            });
            Ok(chosen.clone())
        }
    }
}

/// (#1433) `envelope::finalize_mission` classifies a `mission_close` refusal off this; an `Err` reads as unknown status.
pub(crate) fn load_mission_by_id(id: &str) -> Result<Mission> {
    load_mission(id)
}

fn load_mission(id: &str) -> Result<Mission> {
    let path = mission_path(id);
    if !path.is_file() {
        anyhow::bail!("no mission with id `{id}` found at {}", path.display());
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    parse_state(StateKind::Mission, &path, &text)
}


/// The mission's own run session; `None` (said on stderr) for an empty id, which names no run.
fn mission_session(mission_id: &str) -> Option<SessionId> {
    match RunId::mission(mission_id) {
        Ok(run) => Some(SessionId::run(run)),
        Err(e) => {
            eprintln!("darkmux: a lifecycle record was not written: {e}");
            None
        }
    }
}

fn emit_phase_transition_record(phase_id: &str, mission_id: &str, action: darkmux_flow::FlowAction) {
    let Some(session) = mission_session(mission_id) else { return };
    let _ = flow::record(FlowRecord {
        tier: Tier::Operator,
        phase_id: Some(phase_id.to_string()),
        source: Some(darkmux_flow::FlowSource::PhaseLifecycle),
        ..FlowRecord::for_session(&session, Level::Info, Category::Work, Stage::Scope, action, phase_id.to_string())
    });
}

/// (#1959) Puts a launcher's own numbers on the same `mission start`/`close` record every mission emits, never a
/// second bespoke record.
fn emit_mission_transition_record_with_reasoning_and_payload(
    mission_id: &str,
    action: darkmux_flow::FlowAction,
    reasoning: Option<&str>,
    payload: Option<serde_json::Value>,
) {
    let Some(session) = mission_session(mission_id) else { return };
    let outcome = match payload {
        Some(serde_json::Value::Object(map)) => Some(OpenPayload(map)),
        _ => None,
    };
    let payload = outcome.map(|open| match action {
        darkmux_flow::FlowAction::MissionStart => darkmux_flow::Payload::MissionStart(open),
        darkmux_flow::FlowAction::MissionAbort => darkmux_flow::Payload::MissionAbort(open),
        _ => darkmux_flow::Payload::MissionClose(open),
    });
    let _ = flow::record(FlowRecord {
        tier: Tier::Operator,
        source: Some(darkmux_flow::FlowSource::MissionLifecycle),
        reasoning: reasoning.map(String::from),
        payload,
        ..FlowRecord::for_session(&session, Level::Info, Category::Work, Stage::Scope, action, mission_id.to_string())
    });
}

// (#1504) A terminal parent never holds a live child. Enforced inside `phase_complete`, `phase_abandon` and
// `mission_close_with_reasoning`, the only writes of those terminals, so no caller can skip it.

/// (#1504) `Abandoned`, not `Error`: this cannot see whether a live step failed. Best-effort; it warns only for a
/// `Running` step, a real backstop catch (#1959).
fn reconcile_phase_steps_terminal(mission_id: &str, phase_id: &str, stop: Option<&str>) -> Vec<String> {
    let Ok(steps) = load_steps_for_phase(mission_id, phase_id) else {
        return Vec::new();
    };
    let mut warned = Vec::new();
    for mut step in steps {
        if !matches!(step.status, NodeStatus::Planned | NodeStatus::Running) {
            continue;
        }
        let was_running = step.status == NodeStatus::Running;
        step.status = NodeStatus::Abandoned;
        // Named, so the step reads "aborted" as the run's row does (#3158).
        step.stop_reason = stop.map(str::to_string);
        if step.completed_ts.is_none() {
            step.completed_ts = Some(now_unix());
        }
        // (#1959) Only an orphaned `Running` step is an anomaly; a `Planned` one left by an early stop gets neutral output.
        if step.output.is_none() {
            step.output = Some(if was_running {
                format!(
                    "reconciled to Abandoned: phase `{phase_id}` reached a terminal status while \
                     this step was still Running (#1504 defensive backstop)"
                )
            } else {
                "not started: phase stopped early".to_string()
            });
        }
        if was_running {
            eprintln!(
                "warning: mission `{mission_id}` phase `{phase_id}` step `{}` was still Running \
                 while the phase reached a terminal status — reconciled to Abandoned (#1504 \
                 defensive backstop)",
                step.id,
            );
            warned.push(step.id.clone());
        }
        let _ = save_step(mission_id, phase_id, &step);
    }
    warned
}

/// The operator's stop the live steps of a mission end by: this process's own, or the abort recorded on disk, which
/// `darkmux mission abort` writes from a process nothing interrupted. Why: #3158.
fn operator_stop(mission_id: &str) -> Option<&'static str> {
    darkmux_types::interrupt::stop_reason().or_else(|| crate::step_stop::aborted(Some(mission_id), None))
}

/// (#2310) Rolls live steps under an already-terminal phase or mission, which `phase_abandon` cannot reach, so the
/// drift rules' `mission finalize` remedy clears the row. Idempotent and best-effort.
pub fn reconcile_terminal_steps(mission_id: &str) -> Vec<String> {
    let Ok(mission) = load_mission(mission_id) else {
        return Vec::new();
    };
    let mission_terminal =
        matches!(mission.status, MissionStatus::Finalized | MissionStatus::Aborted);
    let Ok(phases) = load_phases() else {
        return Vec::new();
    };
    let stop = operator_stop(mission_id);
    let mut rolled = Vec::new();
    for phase in phases.iter().filter(|p| p.mission_id == mission_id) {
        let phase_terminal =
            matches!(phase.status, PhaseStatus::Complete | PhaseStatus::Abandoned);
        if !(mission_terminal || phase_terminal) {
            continue;
        }
        let Ok(steps) = load_steps_for_phase(mission_id, &phase.id) else {
            continue;
        };
        for mut step in steps {
            if !matches!(step.status, NodeStatus::Planned | NodeStatus::Running) {
                continue;
            }
            step.status = NodeStatus::Abandoned;
            step.stop_reason = stop.map(str::to_string);
            if step.completed_ts.is_none() {
                step.completed_ts = Some(now_unix());
            }
            let scope = if phase_terminal {
                format!("phase `{}` already terminal", phase.id)
            } else {
                format!("mission `{mission_id}` already terminal")
            };
            step.output
                .get_or_insert_with(|| format!("reconciled by mission finalize: {scope}"));
            if save_step(mission_id, &phase.id, &step).is_ok() {
                rolled.push(step.id.clone());
            }
        }
    }
    rolled
}

/// (#1504) Routes through [`phase_abandon`] so each phase's step reconcile cascades too. Best-effort; a genuinely
/// rolled phase gets a named warning.
fn reconcile_mission_phases_terminal(mission_id: &str) {
    let Ok(phases) = load_phases() else {
        return;
    };
    for phase in phases.iter().filter(|p| p.mission_id == mission_id) {
        if !matches!(phase.status, PhaseStatus::Complete | PhaseStatus::Abandoned) {
            let outcome = phase_abandon(&phase.id);
            eprintln!("{}", reconcile_phase_warning(mission_id, phase, outcome.as_ref().err()));
        }
    }
}

/// (#3035) Says "reconciled" only when the abandon went through; a refused one is reported as left alone.
fn reconcile_phase_warning(mission_id: &str, phase: &Phase, refused: Option<&anyhow::Error>) -> String {
    match refused {
        None => format!(
            "warning: mission `{mission_id}` phase `{}` was still {:?} while the mission reached \
             Finalized: reconciled to Abandoned (#1504 defensive backstop)",
            phase.id, phase.status
        ),
        Some(e) => format!(
            "warning: mission `{mission_id}` phase `{}` was still {:?} while the mission reached \
             Finalized: NOT reconciled, left as it is: {e:#}",
            phase.id, phase.status
        ),
    }
}

/// (#1504) Closes a partly minted mission through an `Error` envelope (#3074) so a failed launch never strands an
/// `Active` mission. A no-op when `mission.json` was never written; best-effort, the caller's error propagates.
pub fn reconcile_mint_failure(mission_id: &str, reason: &str) {
    reconcile_mint_failure_with_payload(mission_id, reason, None);
}

/// (#1959) Puts a launcher's known numbers on the mint-failure terminal record.
pub fn reconcile_mint_failure_with_payload(mission_id: &str, reason: &str, payload: Option<serde_json::Value>) {
    if !mission_path(mission_id).is_file() {
        return; // never minted — nothing on disk to reconcile
    }
    // (#1504) This helper must never strand silently; `finalize_mission_with_payload` reports a refused close itself.
    let phase_ids: Vec<String> = load_mission(mission_id)
        .map(|m| m.phase_ids)
        .unwrap_or_default()
        .into_iter()
        .filter(|id| load_phase_by_id(id).is_ok())
        .collect();
    let phase_refs: Vec<&str> = phase_ids.iter().map(String::as_str).collect();
    let mut envelope =
        crate::envelope::MissionEnvelope::new(mission_id, crate::envelope::MissionOutcomeStatus::Error, &phase_refs);
    envelope.reason = Some(reason.to_string());
    crate::envelope::finalize_mission_with_payload(&envelope, payload);
}


/// (#1507) Refuses when the owning mission is terminal, so a closed mission's phase cannot be re-livened. Fails open
/// when the mission cannot be loaded: a phase without a readable `mission.json` must stay startable.
pub fn phase_start(id: &str) -> Result<Phase> {
    phase_start_impl(id, true)
}

/// (#1507) The reconcile-only door: teardown steps a phase through Running to close it even under a terminal mission.
/// Drops only the terminal-mission check, and no CLI verb reaches it.
pub fn phase_start_for_reconcile(id: &str) -> Result<Phase> {
    phase_start_impl(id, false)
}

/// A launch and `darkmux mission abort` move the same records from two processes: each move reads and writes one under
/// this lock, so neither writes over the other's. Why: #3763.
fn lock_statuses(mission_id: &str) -> Result<darkmux_types::flock::FlockGuard> {
    check_path_segment("mission id", mission_id)?;
    darkmux_types::flock::lock_exclusive(&mission_dir(mission_id).join("status.lock"))
}

fn change_phase(mission_id: &str, phase_id: &str, change: impl FnOnce(&mut Phase) -> Result<()>) -> Result<Phase> {
    let _lock = lock_statuses(mission_id)?;
    let mut phase = load_phase(mission_id, phase_id)?;
    change(&mut phase)?;
    save_phase(&phase)?;
    Ok(phase)
}

fn change_mission(id: &str, change: impl FnOnce(&mut Mission) -> Result<()>) -> Result<Mission> {
    load_mission(id)?;
    let _lock = lock_statuses(id)?;
    let mut mission = load_mission(id)?;
    change(&mut mission)?;
    save_mission(&mission)?;
    Ok(mission)
}

/// For the launch, which adds a phase's tasks while an abort may end the phase. Why: #3763.
pub fn edit_phase_task_ids(mission_id: &str, phase_id: &str, edit: impl FnOnce(&mut Vec<String>)) -> Result<Phase> {
    change_phase(mission_id, phase_id, |phase| {
        edit(&mut phase.task_ids);
        Ok(())
    })
}

fn phase_start_impl(id: &str, refuse_terminal_mission: bool) -> Result<Phase> {
    let phase = change_phase(&load_phase_by_id(id)?.mission_id, id, |phase| start_phase(phase, refuse_terminal_mission))?;
    emit_phase_transition_record(id, &phase.mission_id, darkmux_flow::FlowAction::PhaseStart);
    Ok(phase)
}

fn start_phase(phase: &mut Phase, refuse_terminal_mission: bool) -> Result<()> {
    let id = &phase.id;
    match phase.status {
        PhaseStatus::Planned => {}
        PhaseStatus::Abandoned => bail!("phase `{id}` is Abandoned (terminal): launch a fresh mission instead"),
        PhaseStatus::Running => bail!("phase `{id}` is already Running"),
        PhaseStatus::Complete => bail!("phase `{id}` is Complete (terminal) — create a new phase instead"),
        PhaseStatus::Unknown => return Err(unknown_status("phase", id)),
    }
    if refuse_terminal_mission {
        refuse_under_an_ended_mission(phase)?;
    }
    phase.status = PhaseStatus::Running;
    phase.started_ts = Some(now_unix());
    Ok(())
}

fn refuse_under_an_ended_mission(phase: &Phase) -> Result<()> {
    let Ok(mission) = load_mission_by_id(&phase.mission_id) else { return Ok(()) };
    match mission.status {
        MissionStatus::Finalized | MissionStatus::Aborted => bail!(
            "mission `{}` is {:?} (terminal) — phase `{}` can't be started; a terminal \
             mission's phases are frozen, launch a fresh mission instead (#1507)",
            phase.mission_id,
            mission.status,
            phase.id
        ),
        MissionStatus::Active => Ok(()),
        MissionStatus::Unknown => Err(unknown_status("mission", &phase.mission_id)),
    }
}

/// (#1504) Reconciles the phase's steps first: see [`reconcile_phase_steps_terminal`].
pub fn phase_complete(id: &str) -> Result<Phase> {
    let phase = change_phase(&load_phase_by_id(id)?.mission_id, id, complete_phase)?;
    emit_phase_transition_record(id, &phase.mission_id, darkmux_flow::FlowAction::PhaseComplete);
    Ok(phase)
}

fn complete_phase(phase: &mut Phase) -> Result<()> {
    let id = &phase.id;
    match phase.status {
        PhaseStatus::Running => {}
        PhaseStatus::Planned => bail!("phase `{id}` is Planned — it must be Running before it can complete (#1463)"),
        PhaseStatus::Abandoned => bail!("phase `{id}` is Abandoned (terminal): it cannot complete (#1463)"),
        PhaseStatus::Complete => bail!("phase `{id}` is already Complete"),
        PhaseStatus::Unknown => return Err(unknown_status("phase", id)),
    }
    // (#1504) Reconcile before the terminal write, so a crash between the two leaves a legal shape on disk.
    reconcile_phase_steps_terminal(&phase.mission_id, id, operator_stop(&phase.mission_id));
    phase.status = PhaseStatus::Complete;
    phase.completed_ts = Some(now_unix());
    Ok(())
}

/// (#1504) Reconciles the phase's steps first: see [`reconcile_phase_steps_terminal`].
pub fn phase_abandon(id: &str) -> Result<Phase> {
    phase_abandon_by(id, None)
}

/// `darkmux mission abort` ends this phase: its live steps name the abort. Why: #3158.
pub fn phase_abort(id: &str) -> Result<Phase> {
    phase_abandon_by(id, Some(crate::step_stop::PHASE_ABORT))
}

fn phase_abandon_by(id: &str, stop: Option<&'static str>) -> Result<Phase> {
    let phase = change_phase(&load_phase_by_id(id)?.mission_id, id, |phase| abandon_phase(phase, stop))?;
    emit_phase_transition_record(id, &phase.mission_id, darkmux_flow::FlowAction::PhaseAbandon);
    Ok(phase)
}

fn abandon_phase(phase: &mut Phase, stop: Option<&'static str>) -> Result<()> {
    let id = &phase.id;
    match phase.status {
        PhaseStatus::Planned | PhaseStatus::Running => {}
        PhaseStatus::Abandoned => bail!("phase `{id}` is already Abandoned"),
        PhaseStatus::Complete => bail!("phase `{id}` is Complete — can't abandon a finished phase"),
        PhaseStatus::Unknown => return Err(unknown_status("phase", id)),
    }
    // (#1504) Reconcile before the terminal write: see `phase_complete`.
    reconcile_phase_steps_terminal(&phase.mission_id, id, operator_stop(&phase.mission_id).or(stop));
    phase.status = PhaseStatus::Abandoned;
    phase.abandoned_ts = Some(now_unix());
    Ok(())
}

/// (#3035) A transition from a state this build does not know cannot be checked, so no verb moves it.
fn unknown_status(what: &str, id: &str) -> anyhow::Error {
    anyhow::anyhow!("{what} `{id}` has a status this darkmux does not know (written by a newer darkmux). Upgrade darkmux.")
}


/// (#2954) Not idempotent: an already started or terminal mission errors, so `started_ts` stays the one ground-truth instant.
pub fn mission_start_with_reasoning(id: &str, reasoning: Option<&str>) -> Result<Mission> {
    mission_start_with_reasoning_and_payload(id, reasoning, None)
}

pub fn mission_start_with_reasoning_and_payload(
    id: &str,
    reasoning: Option<&str>,
    payload: Option<serde_json::Value>,
) -> Result<Mission> {
    let mission = change_mission(id, start_mission)?;
    let payload = with_config_id(payload, mission.spec.as_ref().map(|s| s.config_id.as_str()));
    emit_mission_transition_record_with_reasoning_and_payload(id, darkmux_flow::FlowAction::MissionStart, reasoning, payload);
    Ok(mission)
}

fn start_mission(mission: &mut Mission) -> Result<()> {
    let id = &mission.id;
    match mission.status {
        MissionStatus::Active if mission.started_ts.is_some() => {
            bail!("mission `{id}` is already Active and was started at ts={:?}", mission.started_ts)
        }
        MissionStatus::Finalized | MissionStatus::Aborted => {
            bail!("mission `{id}` is terminal ({:?}) — create a new mission instead", mission.status)
        }
        MissionStatus::Unknown => return Err(unknown_status("mission", id)),
        MissionStatus::Active => {}
    }
    mission.status = MissionStatus::Active;
    mission.started_ts = Some(now_unix());
    Ok(())
}

/// (#3124) Lets a machine without a peer run's `mission.json` decide its kind as the owner does (FLOW 2.2.0).
pub const MISSION_START_CONFIG_ID_KEY: &str = "config_id";

/// (#3124) The spec is the authority, so it replaces a caller's key of the same name.
fn with_config_id(payload: Option<serde_json::Value>, config_id: Option<&str>) -> Option<serde_json::Value> {
    let Some(config_id) = config_id else { return payload };
    let mut payload = payload.unwrap_or_else(|| serde_json::Value::Object(Default::default()));
    if let Some(map) = payload.as_object_mut() {
        map.insert(MISSION_START_CONFIG_ID_KEY.to_string(), serde_json::Value::String(config_id.to_string()));
    }
    Some(payload)
}

/// (#1504) Abandons every live phase first, cascading into their steps: a Finalized mission never holds a live phase.
pub fn mission_close_with_reasoning(id: &str, reasoning: Option<&str>) -> Result<Mission> {
    mission_terminal_with_reasoning(id, MissionStatus::Finalized, reasoning)
}

/// (#1627) `Finalized` for success, `Aborted` for a teardown, so the board tells them apart. Both reconcile every live
/// phase first (#1504).
pub fn mission_terminal_with_reasoning(
    id: &str,
    terminal: MissionStatus,
    reasoning: Option<&str>,
) -> Result<Mission> {
    mission_terminal_with_reasoning_and_payload(id, terminal, reasoning, None)
}

pub fn mission_terminal_with_reasoning_and_payload(
    id: &str,
    terminal: MissionStatus,
    reasoning: Option<&str>,
    payload: Option<serde_json::Value>,
) -> Result<Mission> {
    debug_assert!(
        matches!(terminal, MissionStatus::Finalized | MissionStatus::Aborted),
        "only Finalized/Aborted are terminals"
    );
    if terminal == MissionStatus::Aborted {
        return Ok(begin_abort(id, reasoning, payload)?.finish());
    }
    refuse_ended(&load_mission(id)?)?;
    reconcile_mission_phases_terminal(id);
    let mission = change_mission(id, |mission| end_mission(mission, terminal))?;
    emit_mission_transition_record_with_reasoning_and_payload(id, darkmux_flow::FlowAction::MissionClose, reasoning, payload);
    Ok(mission)
}

fn refuse_ended(mission: &Mission) -> Result<()> {
    let id = &mission.id;
    match mission.status {
        MissionStatus::Active => Ok(()),
        MissionStatus::Finalized => bail!("mission `{id}` is already Finalized"),
        MissionStatus::Aborted => bail!("mission `{id}` is already Aborted"),
        MissionStatus::Unknown => Err(unknown_status("mission", id)),
    }
}

/// (#1627) `finalized_ts` is the one terminal timestamp for either status; `status` says how it ended.
fn end_mission(mission: &mut Mission, terminal: MissionStatus) -> Result<()> {
    refuse_ended(mission)?;
    mission.status = terminal;
    mission.finalized_ts = Some(now_unix());
    Ok(())
}

#[must_use]
pub struct AbortedMission {
    mission: Mission,
    /// As they were when the abort was recorded, read under the same lock.
    phases: Vec<Phase>,
}

/// Written before any phase ends: it is what stops the mission's launch, which reads an abandoned phase alone as an
/// abort of that phase and goes on to the next one. Why: #3763.
pub fn mission_abort_begin(id: &str) -> Result<AbortedMission> {
    begin_abort(id, None, None)
}

fn begin_abort(id: &str, reasoning: Option<&str>, payload: Option<serde_json::Value>) -> Result<AbortedMission> {
    let mut phases = Vec::new();
    let mission = change_mission(id, |mission| {
        phases = mission.phase_ids.iter().filter_map(|phase_id| load_phase(id, phase_id).ok()).collect();
        end_mission(mission, MissionStatus::Aborted)
    })?;
    emit_mission_transition_record_with_reasoning_and_payload(id, darkmux_flow::FlowAction::MissionAbort, reasoning, payload);
    Ok(AbortedMission { mission, phases })
}

impl AbortedMission {
    /// `phases`, each as it was when the abort was recorded; one this mission did not list stays as given. Why: #3763.
    pub fn phases_as_found(&self, phases: Vec<Phase>) -> Vec<Phase> {
        let found = |given: Phase| self.phases.iter().find(|p| p.id == given.id).cloned().unwrap_or(given);
        phases.into_iter().map(found).collect()
    }

    pub fn finish(self) -> Mission {
        reconcile_mission_phases_terminal(&self.mission.id);
        self.mission
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Mission, MissionStatus, Phase, PhaseStatus};

    /// (#2697) An alias over the one isolation guard, which pins every darkmux write destination; callers hold
    /// `#[serial_test::serial]`.
    type CrewGuard = darkmux_types::test_isolation::IsolatedState;

    /// Why: #3743.
    #[test]
    #[serial_test::serial]
    fn a_launch_reads_as_running_only_while_its_lock_is_held() {
        let _g = CrewGuard::new();
        assert_eq!(launch_state("m-lock"), LaunchState::Unknown);
        assert!(!launch_lock_path("m-lock").exists(), "asking makes no file");
        let held = hold_launch_lock("m-lock").unwrap();
        assert_eq!(launch_state("m-lock"), LaunchState::Running);
        drop(held);
        assert_eq!(launch_state("m-lock"), LaunchState::Ended);
    }

    fn seed_phase(id: &str, status: PhaseStatus) -> Phase {
        let s = Phase {
            id: id.to_string(),
            mission_id: "test-mission".to_string(),
            description: "test phase".to_string(),
            display_name: None,
            status,
            created_ts: 1_700_000_000,
            started_ts: None,
            completed_ts: None,
            abandoned_ts: None,
            task_ids: Vec::new(),
        };
        save_phase(&s).unwrap();
        s
    }

    fn seed_mission(id: &str, status: MissionStatus) -> Mission {
        let m = Mission {
            id: id.to_string(),
            description: "test mission".to_string(),
            status,
            phase_ids: Vec::new(),
            created_ts: 1_700_000_000,
            started_ts: None,
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        };
        save_mission(&m).unwrap();
        m
    }


    #[serial_test::serial]
    #[test]
    fn phase_start_from_planned_sets_running_and_started_ts() {
        let _g = CrewGuard::new();
        seed_phase("s1", PhaseStatus::Planned);

        let updated = phase_start("s1").unwrap();

        assert_eq!(updated.status, PhaseStatus::Running);
        assert!(updated.started_ts.is_some());
        assert!(updated.completed_ts.is_none());
        assert!(updated.abandoned_ts.is_none());
    }

    #[serial_test::serial]
    #[test]
    fn phase_start_from_running_errors() {
        let _g = CrewGuard::new();
        seed_phase("s2", PhaseStatus::Running);
        let err = phase_start("s2").unwrap_err();
        assert!(err.to_string().contains("already Running"));
    }

    #[serial_test::serial]
    #[test]
    fn phase_start_from_complete_errors() {
        let _g = CrewGuard::new();
        seed_phase("s3", PhaseStatus::Complete);
        let err = phase_start("s3").unwrap_err();
        assert!(err.to_string().contains("Complete"));
    }

    #[serial_test::serial]
    #[test]
    fn phase_start_from_abandoned_errors() {
        let _g = CrewGuard::new();
        seed_phase("s4", PhaseStatus::Abandoned);
        for start in [phase_start, phase_start_for_reconcile] {
            assert!(start("s4").unwrap_err().to_string().contains("Abandoned"));
        }
        assert_eq!(load_phase_by_id("s4").unwrap().status, PhaseStatus::Abandoned);
    }

    // (#1507) One case per arm of the guard's `match mission.status`; every other test covers the unloadable-mission arm.

    #[serial_test::serial]
    #[test]
    fn phase_start_refuses_when_mission_finalized() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Finalized);
        seed_phase("s1507-fin", PhaseStatus::Planned);

        let err = phase_start("s1507-fin").unwrap_err();
        assert!(err.to_string().contains("Finalized"), "{err}");
        assert!(err.to_string().contains("terminal"), "{err}");

        let on_disk = load_phase_by_id("s1507-fin").unwrap();
        assert_eq!(on_disk.status, PhaseStatus::Planned);
    }

    #[serial_test::serial]
    #[test]
    fn phase_start_refuses_when_mission_aborted() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Aborted);
        seed_phase("s1507-abrt", PhaseStatus::Planned);

        let err = phase_start("s1507-abrt").unwrap_err();
        assert!(err.to_string().contains("Aborted"), "{err}");

        let on_disk = load_phase_by_id("s1507-abrt").unwrap();
        assert_eq!(on_disk.status, PhaseStatus::Planned);
    }

    #[serial_test::serial]
    #[test]
    fn phase_start_succeeds_when_mission_active() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Active);
        seed_phase("s1507-act", PhaseStatus::Planned);

        let updated = phase_start("s1507-act").unwrap();
        assert_eq!(updated.status, PhaseStatus::Running);
    }

    #[serial_test::serial]
    #[test]
    fn phase_complete_from_running_sets_complete_and_completed_ts() {
        let _g = CrewGuard::new();
        let mut s = seed_phase("s5", PhaseStatus::Running);
        s.started_ts = Some(1_700_000_100);
        save_phase(&s).unwrap();

        let updated = phase_complete("s5").unwrap();
        assert_eq!(updated.status, PhaseStatus::Complete);
        assert!(updated.completed_ts.is_some());
        assert!(updated.completed_ts.unwrap() >= updated.started_ts.unwrap());
    }

    #[serial_test::serial]
    #[test]
    fn phase_complete_from_planned_errors() {
        let _g = CrewGuard::new();
        seed_phase("s6", PhaseStatus::Planned);
        let err = phase_complete("s6").unwrap_err();
        assert!(err.to_string().contains("Planned"));
    }

    #[serial_test::serial]
    #[test]
    fn phase_abandon_from_running_sets_abandoned_and_abandoned_ts() {
        let _g = CrewGuard::new();
        seed_phase("s7", PhaseStatus::Running);
        let updated = phase_abandon("s7").unwrap();
        assert_eq!(updated.status, PhaseStatus::Abandoned);
        assert!(updated.abandoned_ts.is_some());
    }

    #[serial_test::serial]
    #[test]
    fn phase_abandon_from_complete_errors() {
        let _g = CrewGuard::new();
        seed_phase("s8", PhaseStatus::Complete);
        let err = phase_abandon("s8").unwrap_err();
        assert!(err.to_string().contains("Complete"));
    }

    #[serial_test::serial]
    #[test]
    fn phase_round_trip_records_durations() {
        let _g = CrewGuard::new();
        seed_phase("s9", PhaseStatus::Planned);

        let s1 = phase_start("s9").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        let s2 = phase_complete("s9").unwrap();

        let started = s1.started_ts.expect("started_ts after start");
        let completed = s2.completed_ts.expect("completed_ts after complete");
        assert!(completed > started, "completed_ts ({completed}) > started_ts ({started})");
    }


    #[serial_test::serial]
    #[test]
    fn mission_start_sets_active_and_started_ts() {
        let _g = CrewGuard::new();
        seed_mission("m1", MissionStatus::Active);
        let updated = mission_start_with_reasoning("m1", None).unwrap();
        assert_eq!(updated.status, MissionStatus::Active);
        assert!(updated.started_ts.is_some());
    }

    #[serial_test::serial]
    #[test]
    fn mission_start_errors_when_already_started() {
        let _g = CrewGuard::new();
        seed_mission("m2", MissionStatus::Active);
        let _ = mission_start_with_reasoning("m2", None).unwrap();
        let err = mission_start_with_reasoning("m2", None).unwrap_err();
        assert!(err.to_string().contains("already Active"));
    }

    #[serial_test::serial]
    #[test]
    fn mission_close_from_active_sets_finalized_and_finalized_ts() {
        let _g = CrewGuard::new();
        seed_mission("m4", MissionStatus::Active);
        let updated = mission_close_with_reasoning("m4", None).unwrap();
        assert_eq!(updated.status, MissionStatus::Finalized);
        assert!(updated.finalized_ts.is_some());
    }

    #[serial_test::serial]
    #[test]
    fn mission_close_terminal_state_errors() {
        let _g = CrewGuard::new();
        seed_mission("m5", MissionStatus::Finalized);
        let err = mission_close_with_reasoning("m5", None).unwrap_err();
        assert!(err.to_string().contains("already Finalized"));
    }



    fn seed_step(mission_id: &str, phase_id: &str, id: &str, status: crate::types::NodeStatus) -> crate::types::Step {
        let s = crate::types::Step {
            id: id.to_string(),
            task_id: format!("{id}-task"),
            gate: None,
            kind: "procedural.noop".to_string(),
            status,
            config: serde_json::Value::Null,
            started_ts: Some(1_700_000_100),
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        save_step(mission_id, phase_id, &s).unwrap();
        s
    }

    fn stop_of(phase_id: &str, step_id: &str) -> Option<String> {
        load_step("test-mission", phase_id, step_id).unwrap().stop_reason
    }

    /// Why: #3763.
    #[serial_test::serial]
    #[test]
    fn an_abort_is_recorded_on_the_mission_before_any_phase_ends_and_every_step_names_it() {
        let g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Active);
        for (phase, status) in [("p1", PhaseStatus::Running), ("p2", PhaseStatus::Planned)] {
            seed_phase(phase, status);
            seed_step("test-mission", phase, &format!("{phase}-step"), crate::types::NodeStatus::Planned);
        }
        let begun = mission_abort_begin("test-mission").unwrap();
        let recorded = || records_with_action(&g, "mission.abort").len();
        assert_eq!(recorded(), 1, "an abort stopped while it waits for the launch has still said so");
        assert_eq!(load_mission("test-mission").unwrap().status, MissionStatus::Aborted);
        assert_eq!(load_phase_by_id("p1").unwrap().status, PhaseStatus::Running, "its phases are still to end");
        assert!(mission_abort_begin("test-mission").is_err(), "an ended mission is not aborted twice");
        phase_abort("p1").unwrap();
        begun.finish();
        assert_eq!(recorded(), 1);
        assert_eq!(load_phase_by_id("p2").unwrap().status, PhaseStatus::Abandoned);
        assert_eq!([stop_of("p1", "p1-step"), stop_of("p2", "p2-step")], [Some("darkmux mission abort".into()), Some("darkmux mission abort".into())]);
        seed_step("test-mission", "p2", "late-step", crate::types::NodeStatus::Running);
        reconcile_terminal_steps("test-mission");
        assert_eq!(stop_of("p2", "late-step").as_deref(), Some("darkmux mission abort"));
    }

    /// Why: #3158.
    #[serial_test::serial]
    #[test]
    fn only_an_aborted_phase_names_a_stop_on_the_steps_it_ends() {
        let _g = CrewGuard::new();
        for phase in ["p-abort", "p-abandon"] {
            seed_phase(phase, PhaseStatus::Running);
            seed_step("test-mission", phase, "s", crate::types::NodeStatus::Planned);
        }
        phase_abort("p-abort").unwrap();
        phase_abandon("p-abandon").unwrap();
        assert_eq!((stop_of("p-abort", "s").as_deref(), stop_of("p-abandon", "s")), (Some("darkmux mission abort --phase"), None));
    }

    #[serial_test::serial]
    #[test]
    fn phase_complete_reconciles_a_running_step_to_abandoned() {
        let _g = CrewGuard::new();
        seed_phase("adjudicate", PhaseStatus::Running);
        seed_step("test-mission", "adjudicate", "review-judge-step", crate::types::NodeStatus::Running);

        let updated = phase_complete("adjudicate").unwrap();
        assert_eq!(updated.status, PhaseStatus::Complete, "phase completes as requested");

        let step = load_step("test-mission", "adjudicate", "review-judge-step").unwrap();
        assert_eq!(
            step.status,
            crate::types::NodeStatus::Abandoned,
            "no Complete phase may persist with a live (running) step — #1504"
        );
        assert!(step.completed_ts.is_some(), "a reconciled step gets a completed_ts, not left null forever");
        assert!(step.output.is_some(), "the reconcile leaves a named reason on the step");
    }

    #[serial_test::serial]
    #[test]
    fn phase_complete_reconciles_a_planned_step_to_abandoned() {
        let _g = CrewGuard::new();
        seed_phase("p-planned", PhaseStatus::Running);
        seed_step("test-mission", "p-planned", "never-started-step", crate::types::NodeStatus::Planned);

        phase_complete("p-planned").unwrap();

        let step = load_step("test-mission", "p-planned", "never-started-step").unwrap();
        assert_eq!(step.status, crate::types::NodeStatus::Abandoned);
    }

    #[serial_test::serial]
    #[test]
    #[serial_test::serial]
    fn a_step_abandoned_after_an_operator_stop_names_the_stop() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let _g = CrewGuard::new();
        seed_phase("p-stop", PhaseStatus::Running);
        seed_step("test-mission", "p-stop", "stopped-step", crate::types::NodeStatus::Planned);
        seed_phase("p-plain", PhaseStatus::Running);
        seed_step("test-mission", "p-plain", "plain-step", crate::types::NodeStatus::Planned);
        darkmux_types::interrupt::reset_for_test();
        reconcile_phase_steps_terminal("test-mission", "p-plain", operator_stop("test-mission"));
        darkmux_types::interrupt::simulate_sigterm_for_test();
        reconcile_phase_steps_terminal("test-mission", "p-stop", operator_stop("test-mission"));
        darkmux_types::interrupt::reset_for_test();
        let stopped = load_step("test-mission", "p-stop", "stopped-step").unwrap();
        let plain = load_step("test-mission", "p-plain", "plain-step").unwrap();
        assert_eq!(stopped.stop_reason.as_deref(), Some("SIGTERM"));
        assert!(stopped.stopped_by_operator());
        assert_eq!(plain.stop_reason, None);
        assert!(!plain.stopped_by_operator());
    }

    #[serial_test::serial]
    #[test]
    fn reconcile_phase_steps_terminal_warns_only_for_running_not_planned() {
        let _g = CrewGuard::new();
        seed_phase("p-warn", PhaseStatus::Running);
        seed_step("test-mission", "p-warn", "never-started-step", crate::types::NodeStatus::Planned);
        seed_step("test-mission", "p-warn", "mid-flight-step", crate::types::NodeStatus::Running);

        let warned = reconcile_phase_steps_terminal("test-mission", "p-warn", None);

        assert_eq!(
            warned,
            vec!["mid-flight-step".to_string()],
            "only the Running step should be warned about — the Planned one is reconciled quietly"
        );

        let planned = load_step("test-mission", "p-warn", "never-started-step").unwrap();
        let running = load_step("test-mission", "p-warn", "mid-flight-step").unwrap();
        assert_eq!(planned.status, crate::types::NodeStatus::Abandoned, "still reconciled — just quietly");
        assert_eq!(running.status, crate::types::NodeStatus::Abandoned);
        assert_eq!(planned.output.as_deref(), Some("not started: phase stopped early"));
        assert!(
            running.output.as_deref().unwrap_or("").contains("#1504 defensive backstop"),
            "{:?}",
            running.output
        );
    }

    #[serial_test::serial]
    #[test]
    fn reconcile_terminal_steps_rolls_a_planned_step_under_a_complete_phase() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Finalized);
        seed_phase("p-closed", PhaseStatus::Complete);
        seed_step("test-mission", "p-closed", "orphan-step", crate::types::NodeStatus::Planned);
        seed_step("test-mission", "p-closed", "done-step", crate::types::NodeStatus::Complete);

        let rolled = reconcile_terminal_steps("test-mission");

        assert_eq!(rolled, vec!["orphan-step".to_string()]);
        let orphan = load_step("test-mission", "p-closed", "orphan-step").unwrap();
        assert_eq!(orphan.status, crate::types::NodeStatus::Abandoned);
        assert!(orphan.completed_ts.is_some());
        assert!(
            orphan.output.as_deref().unwrap_or("").contains("phase `p-closed` already terminal"),
            "{:?}",
            orphan.output
        );
        let done = load_step("test-mission", "p-closed", "done-step").unwrap();
        assert_eq!(done.status, crate::types::NodeStatus::Complete);
        assert!(reconcile_terminal_steps("test-mission").is_empty(), "must be idempotent");
    }

    #[serial_test::serial]
    #[test]
    fn reconcile_terminal_steps_leaves_a_live_phase_of_an_active_mission_alone() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Active);
        seed_phase("p-live", PhaseStatus::Running);
        seed_step("test-mission", "p-live", "in-flight-step", crate::types::NodeStatus::Running);

        assert!(reconcile_terminal_steps("test-mission").is_empty());
        let step = load_step("test-mission", "p-live", "in-flight-step").unwrap();
        assert_eq!(step.status, crate::types::NodeStatus::Running);
    }

    #[serial_test::serial]
    #[test]
    fn phase_abandon_reconciles_a_running_step_to_abandoned() {
        let _g = CrewGuard::new();
        seed_phase("p-abandon", PhaseStatus::Running);
        seed_step("test-mission", "p-abandon", "mid-flight-step", crate::types::NodeStatus::Running);

        phase_abandon("p-abandon").unwrap();

        let step = load_step("test-mission", "p-abandon", "mid-flight-step").unwrap();
        assert_eq!(step.status, crate::types::NodeStatus::Abandoned);
    }

    #[serial_test::serial]
    #[test]
    fn phase_complete_leaves_already_terminal_steps_untouched() {
        let _g = CrewGuard::new();
        seed_phase("p-mixed", PhaseStatus::Running);
        seed_step("test-mission", "p-mixed", "done-step", crate::types::NodeStatus::Complete);
        {
            // A distinguishing output shows whether the reconcile clobbered it.
            let mut s = load_step("test-mission", "p-mixed", "done-step").unwrap();
            s.output = Some("real output".to_string());
            save_step("test-mission", "p-mixed", &s).unwrap();
        }

        phase_complete("p-mixed").unwrap();

        let step = load_step("test-mission", "p-mixed", "done-step").unwrap();
        assert_eq!(step.status, crate::types::NodeStatus::Complete, "a terminal step is never touched");
        assert_eq!(step.output.as_deref(), Some("real output"), "its real output survives untouched");
    }

    #[serial_test::serial]
    #[test]
    fn an_aborted_mission_is_not_a_finalized_one() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Active);
        seed_phase("still-running", PhaseStatus::Running);

        let m = mission_terminal_with_reasoning(
            "test-mission",
            MissionStatus::Aborted,
            Some("operator tore it down"),
        )
        .unwrap();
        assert_eq!(
            m.status,
            MissionStatus::Aborted,
            "abort must not report the success terminal"
        );
        assert_ne!(m.status, MissionStatus::Finalized);

        let phase = load_phase("test-mission", "still-running").unwrap();
        assert_eq!(phase.status, PhaseStatus::Abandoned);

        let err = mission_terminal_with_reasoning("test-mission", MissionStatus::Aborted, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("already Aborted"), "{err}");
    }

    /// Without this half, a fix that made everything `Aborted` would pass the test above.
    #[serial_test::serial]
    #[test]
    fn finalize_still_writes_the_success_terminal() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Active);
        let m = mission_close_with_reasoning("test-mission", None).unwrap();
        assert_eq!(m.status, MissionStatus::Finalized);
    }

    #[serial_test::serial]
    #[test]
    fn mission_close_reconciles_a_non_terminal_phase_to_abandoned() {
        let _g = CrewGuard::new();
        // `seed_phase` writes under "test-mission", so the mission is seeded under the same id.
        seed_mission("test-mission", MissionStatus::Active);
        seed_phase("still-running", PhaseStatus::Running);
        let mission = mission_close_with_reasoning("test-mission", Some("test close")).unwrap();
        assert_eq!(mission.status, MissionStatus::Finalized);

        let phase = load_phase("test-mission", "still-running").unwrap();
        assert_eq!(
            phase.status,
            PhaseStatus::Abandoned,
            "no Finalized mission may persist with a non-terminal phase — #1504"
        );
    }

    #[serial_test::serial]
    #[test]
    fn mission_close_cascades_through_to_a_grandchild_step() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Active);
        seed_phase("open-with-step", PhaseStatus::Running);
        seed_step("test-mission", "open-with-step", "orphan-step", crate::types::NodeStatus::Running);

        mission_close_with_reasoning("test-mission", Some("test close")).unwrap();

        assert_eq!(load_phase("test-mission", "open-with-step").unwrap().status, PhaseStatus::Abandoned);
        assert_eq!(
            load_step("test-mission", "open-with-step", "orphan-step").unwrap().status,
            crate::types::NodeStatus::Abandoned,
            "the phase-level reconcile's own step-cascade fires even when triggered from the mission level"
        );
    }

    #[serial_test::serial]
    #[test]
    fn mission_close_is_a_noop_reconcile_when_every_phase_is_already_terminal() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Active);
        seed_phase("already-done", PhaseStatus::Complete);

        mission_close_with_reasoning("test-mission", Some("test close")).unwrap();

        assert_eq!(load_phase("test-mission", "already-done").unwrap().status, PhaseStatus::Complete);
    }

    #[serial_test::serial]
    #[test]
    fn reconcile_mint_failure_closes_a_minted_mission() {
        let _g = CrewGuard::new();
        seed_mission("test-mission", MissionStatus::Active);
        seed_phase("p1", PhaseStatus::Planned);

        reconcile_mint_failure("test-mission", "mission launch errored during mint: disk full");

        let mission = load_mission("test-mission").unwrap();
        assert_eq!(mission.status, MissionStatus::Finalized, "closed, never left stranded Active");
        let envelope = load_envelope("test-mission").unwrap().expect("a mint failure writes an envelope");
        assert_eq!(
            envelope.status,
            crate::envelope::MissionOutcomeStatus::Error,
            "a mint failure is an Error outcome, never Aborted (a human teardown) and never a clean finish (#3074)"
        );
        assert!(envelope.reason.as_deref().unwrap_or_default().contains("disk full"));
        assert_eq!(load_phase("test-mission", "p1").unwrap().status, PhaseStatus::Abandoned);
    }

    #[serial_test::serial]
    #[test]
    fn reconcile_mint_failure_is_a_noop_when_nothing_was_ever_minted() {
        let _g = CrewGuard::new();
        reconcile_mint_failure("never-minted", "mint failed before any write");
        assert!(!mission_path("never-minted").is_file(), "still nothing on disk");
    }


    #[serial_test::serial]
    #[test]
    fn phase_start_on_missing_id_errors() {
        let _g = CrewGuard::new();
        let err = phase_start("does-not-exist").unwrap_err();
        assert!(err.to_string().contains("no phase with id"));
    }

    #[serial_test::serial]
    #[test]
    fn mission_start_on_missing_id_errors() {
        let _g = CrewGuard::new();
        let err = mission_start_with_reasoning("does-not-exist", None).unwrap_err();
        assert!(err.to_string().contains("no mission with id"));
    }

    #[serial_test::serial]
    #[test]
    fn save_json_atomic_via_tmp_rename() {
        let _g = CrewGuard::new();
        seed_phase("s-atomic", PhaseStatus::Planned);
        let _ = phase_start("s-atomic").unwrap();
        let tmp_path = phase_path("test-mission", "s-atomic").with_extension("json.tmp");
        assert!(!tmp_path.exists(), "atomic save should rename, leaving no .tmp");
    }


    /// Runs `launcher` while the abort holds the records, then lets `abort` write them before it lets go.
    fn against<T: Send>(launcher: impl FnOnce() -> T + Send, abort: impl FnOnce()) -> T {
        let held = darkmux_types::flock::lock_exclusive(&mission_dir("test-mission").join("status.lock")).unwrap();
        std::thread::scope(|s| {
            let launcher = s.spawn(launcher);
            std::thread::sleep(std::time::Duration::from_millis(200));
            abort();
            drop(held);
            launcher.join().unwrap()
        })
    }

    /// Why: #3763.
    #[serial_test::serial]
    #[test]
    fn a_phase_abort_that_lands_as_the_launch_moves_the_phase_is_never_lost() {
        let moves: [(PhaseStatus, fn() -> bool); 4] = [
            (PhaseStatus::Planned, || phase_start("p-race").is_ok()),
            (PhaseStatus::Planned, || phase_start_for_reconcile("p-race").is_ok()),
            (PhaseStatus::Running, || phase_complete("p-race").is_ok()),
            (PhaseStatus::Running, || phase_abandon("p-race").is_ok()),
        ];
        for (n, (before, launcher)) in moves.into_iter().enumerate() {
            let _g = CrewGuard::new();
            seed_mission("test-mission", MissionStatus::Active);
            let phase = seed_phase("p-race", before);
            let moved = against(launcher, || save_phase(&Phase { status: PhaseStatus::Abandoned, ..phase }).unwrap());
            assert!(!moved, "move {n} overwrote the abort");
            assert_eq!(load_phase("test-mission", "p-race").unwrap().status, PhaseStatus::Abandoned, "move {n}");
        }
    }

    /// Why: #3741.
    #[serial_test::serial]
    #[test]
    fn a_record_that_names_a_mission_outside_the_store_locks_nothing_there() {
        let _g = CrewGuard::new();
        let mut phase = seed_phase("p-out", PhaseStatus::Running);
        phase.mission_id = "../outside".to_string();
        save_json(&phase_path("test-mission", "p-out"), &phase).unwrap();
        assert!(phase_abandon("p-out").unwrap_err().to_string().contains("safe path segment"));
        assert!(!mission_dir("../outside").exists());
    }

    /// Why: #3763.
    #[serial_test::serial]
    #[test]
    fn listing_a_phases_tasks_keeps_an_abort_that_lands_with_it() {
        let _g = CrewGuard::new();
        let phase = seed_phase("p-race", PhaseStatus::Planned);
        let list = || edit_phase_task_ids("test-mission", "p-race", |ids| ids.push("t1".into())).unwrap();
        against(list, || save_phase(&Phase { status: PhaseStatus::Abandoned, ..phase }).unwrap());
        let now = load_phase("test-mission", "p-race").unwrap();
        assert_eq!((now.status, now.task_ids), (PhaseStatus::Abandoned, vec!["t1".to_string()]));
    }

    /// Why: #3763.
    #[serial_test::serial]
    #[test]
    fn a_mission_that_ended_as_another_process_moved_it_stays_ended() {
        let aborted = || Mission { status: MissionStatus::Aborted, ..load_mission("test-mission").unwrap() };
        let moves: [fn() -> bool; 3] = [
            || mission_start_with_reasoning("test-mission", None).is_ok(),
            || mission_close_with_reasoning("test-mission", None).is_ok(),
            || mission_abort_begin("test-mission").is_ok(),
        ];
        for (n, launcher) in moves.into_iter().enumerate() {
            let g = CrewGuard::new();
            seed_mission("test-mission", MissionStatus::Active);
            assert!(!against(launcher, || save_mission(&aborted()).unwrap()), "move {n} overwrote the abort");
            assert_eq!(load_mission("test-mission").unwrap().status, MissionStatus::Aborted, "move {n}");
            for action in ["mission.start", "mission.close", "mission.abort"] {
                assert!(records_with_action(&g, action).is_empty(), "move {n} recorded {action}");
            }
        }
    }

    /// A launch and an abort save the same records at once. Why: #3763.
    #[serial_test::serial]
    #[test]
    fn two_writers_of_one_record_never_share_a_temp_file() {
        let _g = CrewGuard::new();
        seed_phase("s-two", PhaseStatus::Planned);
        let phase = load_phase("test-mission", "s-two").unwrap();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| (0..25).for_each(|_| save_phase(&phase).unwrap()));
            }
        });
        load_phase("test-mission", "s-two").unwrap();
        let left: Vec<_> = fs::read_dir(phases_dir("test-mission")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["s-two.json"], "no temp file is left");
    }

    fn records_with_action(guard: &CrewGuard, action: &str) -> Vec<serde_json::Value> {
        let day = darkmux_flow::day_utc_now();
        let path = guard.join("flows").join(format!("{day}.jsonl"));
        let raw = std::fs::read_to_string(&path).unwrap_or_default();
        raw.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["action"] == action)
            .collect()
    }

    #[serial_test::serial]
    #[test]
    fn mission_start_with_payload_carries_it_on_the_mission_start_record() {
        let g = CrewGuard::new();
        seed_mission("m-crawl-1", MissionStatus::Active);
        mission_start_with_reasoning_and_payload(
            "m-crawl-1",
            Some("launched from `darkmux mission launch crawl`"),
            Some(serde_json::json!({
                "workspace": "acme",
                "units_in_plan": 12,
                "units_selected": 8,
                "est_tokens": 40000,
                "sources": [{"id": "app", "sha": "abc123"}],
            })),
        )
        .unwrap();

        let records = records_with_action(&g, "mission.start");
        assert_eq!(records.len(), 1, "{records:?}");
        let payload = &records[0]["payload"];
        assert_eq!(payload["workspace"], "acme");
        assert_eq!(payload["units_in_plan"], 12);
        assert_eq!(payload["units_selected"], 8);
        assert_eq!(payload["sources"][0]["id"], "app");
    }

    #[serial_test::serial]
    #[test]
    fn mission_start_without_payload_emits_no_payload_key() {
        let g = CrewGuard::new();
        seed_mission("m-plain-1", MissionStatus::Active);
        mission_start_with_reasoning("m-plain-1", None).unwrap();

        let records = records_with_action(&g, "mission.start");
        assert_eq!(records.len(), 1, "{records:?}");
        assert!(records[0].as_object().unwrap().get("payload").is_none() || records[0]["payload"].is_null());
    }

    #[serial_test::serial]
    #[test]
    fn mission_start_names_the_specs_config_id() {
        let g = CrewGuard::new();
        for (id, config, payload) in [
            ("dispatch-coder-1", "dispatch", None),
            ("review-1", "review", Some(serde_json::json!({ "graph": { "pruned": 0 } }))),
        ] {
            let mut m = seed_mission(id, MissionStatus::Active);
            m.spec = Some(crate::types::MissionSpec {
                config_id: config.to_string(),
                inputs_fingerprint: "fp".to_string(),
                origin: None,
            });
            save_mission(&m).unwrap();
            mission_start_with_reasoning_and_payload(id, None, payload).unwrap();
        }
        let records = records_with_action(&g, "mission.start");
        let config_of = |id: &str| {
            records.iter().find(|r| r["mission_id"] == id).map(|r| r["payload"][MISSION_START_CONFIG_ID_KEY].clone())
        };
        assert_eq!(config_of("dispatch-coder-1"), Some(serde_json::json!("dispatch")), "{records:?}");
        assert_eq!(config_of("review-1"), Some(serde_json::json!("review")), "{records:?}");
        let review = records.iter().find(|r| r["mission_id"] == "review-1").unwrap();
        assert_eq!(review["payload"]["graph"]["pruned"], 0, "the caller's own keys stay");
    }

    #[serial_test::serial]
    #[test]
    fn mission_terminal_with_payload_carries_it_on_the_mission_close_record() {
        let g = CrewGuard::new();
        seed_mission("m-crawl-2", MissionStatus::Active);
        mission_terminal_with_reasoning_and_payload(
            "m-crawl-2",
            MissionStatus::Finalized,
            Some("crawl stopped_by=done"),
            Some(serde_json::json!({
                "units_completed": 8,
                "units_errored": 0,
                "units_skipped": 0,
                "units_not_run": 0,
                "findings": 3,
                "stopped_by": "done",
                "model": "darkmux:qwen3.6",
            })),
        )
        .unwrap();

        let records = records_with_action(&g, "mission.close");
        assert_eq!(records.len(), 1, "{records:?}");
        let payload = &records[0]["payload"];
        assert_eq!(payload["units_completed"], 8);
        assert_eq!(payload["findings"], 3);
        assert_eq!(payload["stopped_by"], "done");
        assert_eq!(payload["model"], "darkmux:qwen3.6");
    }
}

#[cfg(test)]
mod path_helper_tests {
    use super::*;
    use serial_test::serial;

    fn with_test_root<F: FnOnce(&std::path::Path)>(f: F) {
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        std::env::set_var("DARKMUX_HOME", tmp.path());
        f(tmp.path());
        match prev {
            Some(v) => std::env::set_var("DARKMUX_HOME", v),
            None => std::env::remove_var("DARKMUX_HOME"),
        }
    }

    #[test]
    #[serial]
    fn new_layout_resolvers() {
        with_test_root(|root| {
            assert_eq!(mission_dir("m"), root.join("missions/m"));
            assert_eq!(mission_path("m"), root.join("missions/m/mission.json"));
            assert_eq!(phases_dir("m"), root.join("missions/m/phases"));
            assert_eq!(phase_path("m", "s"), root.join("missions/m/phases/s.json"));
        });
    }

    #[test]
    #[serial]
    fn phases_dir_defaults_to_canonical_when_neither_exists() {
        with_test_root(|root| {
            assert_eq!(phases_dir("m"), root.join("missions/m/phases"));
        });
    }

    #[test]
    #[serial]
    fn task_step_resolvers() {
        with_test_root(|root| {
            assert_eq!(tasks_dir("m", "s"), root.join("missions/m/tasks/s"));
            assert_eq!(task_path("m", "s", "t"), root.join("missions/m/tasks/s/t.json"));
            assert_eq!(steps_dir("m", "s"), root.join("missions/m/steps/s"));
            assert_eq!(step_path("m", "s", "st"), root.join("missions/m/steps/s/st.json"));
        });
    }
}

#[cfg(test)]
mod task_step_storage_tests {
    use super::*;
    use crate::types::{NodeStatus, Step, Task};
    use serial_test::serial;

    /// (#2697) An alias over the one isolation guard, which pins every darkmux write destination; callers hold
    /// `#[serial_test::serial]`.
    type CrewGuard = darkmux_types::test_isolation::IsolatedState;

    fn task(id: &str, phase_id: &str) -> Task {
        Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: id.to_string(),
            phase_id: phase_id.to_string(),
            description: format!("task {id}"),
            display_name: None,
            step_ids: Vec::new(),
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        }
    }

    fn step(id: &str, task_id: &str) -> Step {
        Step {
            id: id.to_string(),
            task_id: task_id.to_string(),
            gate: None,
            kind: "procedural.noop".to_string(),
            status: NodeStatus::Planned,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    #[test]
    #[serial]
    fn save_and_load_task_round_trips() {
        let _g = CrewGuard::new();
        let t = task("t1", "s1");
        save_task("m1", &t).unwrap();
        let loaded = load_task("m1", "s1", "t1").unwrap();
        assert_eq!(loaded.id, "t1");
        assert_eq!(loaded.phase_id, "s1");
        assert_eq!(loaded.description, "task t1");
    }

    #[test]
    #[serial]
    fn load_tasks_for_phase_missing_dir_is_empty_not_error() {
        let _g = CrewGuard::new();
        let tasks = load_tasks_for_phase("ghost-mission", "ghost-phase").unwrap();
        assert!(tasks.is_empty());
    }

    #[test]
    #[serial]
    fn load_tasks_for_phase_returns_every_task_in_deterministic_order() {
        let _g = CrewGuard::new();
        save_task("m1", &task("t-b", "s1")).unwrap();
        save_task("m1", &task("t-a", "s1")).unwrap();
        save_task("m1", &task("t-other", "s2")).unwrap();

        let tasks = load_tasks_for_phase("m1", "s1").unwrap();
        let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["t-a", "t-b"], "sorted by filename, s2's task excluded");
    }

    #[test]
    #[serial]
    fn save_and_load_step_round_trips() {
        let _g = CrewGuard::new();
        let mut s = step("st1", "t1");
        s.status = NodeStatus::Complete;
        s.output = Some("done".to_string());
        save_step("m1", "s1", &s).unwrap();

        let loaded = load_step("m1", "s1", "st1").unwrap();
        assert_eq!(loaded.id, "st1");
        assert_eq!(loaded.status, NodeStatus::Complete);
        assert_eq!(loaded.output.as_deref(), Some("done"));
    }

    #[test]
    #[serial]
    fn load_steps_for_phase_missing_dir_is_empty_not_error() {
        let _g = CrewGuard::new();
        let steps = load_steps_for_phase("ghost-mission", "ghost-phase").unwrap();
        assert!(steps.is_empty());
    }

    #[test]
    #[serial]
    fn load_steps_for_phase_returns_every_step_across_tasks() {
        let _g = CrewGuard::new();
        save_step("m1", "s1", &step("st-b", "t1")).unwrap();
        save_step("m1", "s1", &step("st-a", "t2")).unwrap();
        save_step("m1", "s2", &step("st-other", "t3")).unwrap();

        let steps = load_steps_for_phase("m1", "s1").unwrap();
        let ids: Vec<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["st-a", "st-b"], "sorted by filename, s2's step excluded");
    }

    #[test]
    #[serial]
    fn save_step_is_a_small_atomic_write_no_tmp_left_behind() {
        let _g = CrewGuard::new();
        let s = step("st1", "t1");
        save_step("m1", "s1", &s).unwrap();
        let left: Vec<_> = fs::read_dir(steps_dir("m1", "s1")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["st1.json"], "only the step's own file is left");
    }


    fn on_disk(path: &std::path::Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    #[serial]
    fn every_state_save_writes_its_schema_version() {
        use darkmux_types::data_version as v;
        let _g = CrewGuard::new();
        let m: Mission = serde_json::from_value(serde_json::json!({"id": "m-ver", "description": "d", "created_ts": 1})).unwrap();
        save_mission(&m).unwrap();
        assert_eq!(on_disk(&mission_path("m-ver"))["schema_version"], v::MISSION_SCHEMA_VERSION);
        let p: Phase =
            serde_json::from_value(serde_json::json!({"id": "p-ver", "mission_id": "m-ver", "description": "d", "created_ts": 1})).unwrap();
        save_phase(&p).unwrap();
        assert_eq!(on_disk(&phase_path(&p.mission_id, &p.id))["schema_version"], v::PHASE_SCHEMA_VERSION);
        save_task("m-ver", &task("t-ver", "p-ver")).unwrap();
        assert_eq!(on_disk(&task_path("m-ver", "p-ver", "t-ver"))["schema_version"], v::TASK_SCHEMA_VERSION);
        save_step("m-ver", "p-ver", &step("st-ver", "t-ver")).unwrap();
        assert_eq!(on_disk(&step_path("m-ver", "p-ver", "st-ver"))["schema_version"], v::STEP_SCHEMA_VERSION);
    }

    #[test]
    #[serial]
    fn a_state_file_from_a_newer_darkmux_is_refused_and_an_unmarked_one_loads() {
        let _g = CrewGuard::new();
        save_task("m-new", &task("t-new", "p-new")).unwrap();
        save_step("m-new", "p-new", &step("st-new", "t-new")).unwrap();
        let (tp, sp) = (task_path("m-new", "p-new", "t-new"), step_path("m-new", "p-new", "st-new"));
        for path in [&tp, &sp] {
            let mut doc = on_disk(path);
            doc.as_object_mut().unwrap().remove("schema_version");
            std::fs::write(path, doc.to_string()).unwrap();
        }
        assert!(load_task("m-new", "p-new", "t-new").is_ok(), "pre-marker task loads");
        assert!(load_step("m-new", "p-new", "st-new").is_ok(), "pre-marker step loads");
        for path in [&tp, &sp] {
            let mut doc = on_disk(path);
            doc["schema_version"] = serde_json::json!("999.0");
            doc["a_field_from_the_future"] = serde_json::json!(true);
            std::fs::write(path, doc.to_string()).unwrap();
        }
        let err = load_task("m-new", "p-new", "t-new").unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux (task `999.0`") && err.contains("Upgrade darkmux."), "{err}");
        let err = load_step("m-new", "p-new", "st-new").unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux (step `999.0`"), "{err}");
        assert!(load_tasks_for_phase("m-new", "p-new").is_err());
    }

    #[test]
    #[serial]
    fn a_task_holding_its_launch_branch_is_marked_past_task_schema_1_0() {
        let _g = CrewGuard::new();
        let mut t = task("t-br", "p-br");
        t.branch = Some("darkmux/m-br".to_string());
        t.repo_root = Some(std::path::PathBuf::from("/repo"));
        save_task("m-br", &t).unwrap();
        let path = task_path("m-br", "p-br", "t-br");
        let mut doc = on_disk(&path);
        assert_eq!(doc["branch"], "darkmux/m-br", "{doc}");
        assert!(darkmux_types::data_version::newer(&doc, "1.0").is_some(), "a task schema 1.0 reader must not read it: {doc}");

        let obj = doc.as_object_mut().unwrap();
        obj.remove("branch");
        obj.remove("repo_root");
        obj.insert("schema_version".into(), serde_json::json!("1.0"));
        std::fs::write(&path, doc.to_string()).unwrap();
        let old = load_task("m-br", "p-br", "t-br").unwrap();
        assert_eq!((old.branch, old.repo_root), (None, None));
    }

    #[test]
    #[serial]
    fn a_mission_or_phase_with_an_unknown_status_is_refused_by_every_transition() {
        let _g = CrewGuard::new();
        let m: Mission = serde_json::from_value(
            serde_json::json!({"id": "m-unk", "description": "d", "status": "suspended", "created_ts": 1}),
        )
        .unwrap();
        save_mission(&m).unwrap();
        let p: Phase = serde_json::from_value(
            serde_json::json!({"id": "p-unk", "mission_id": "m-unk", "description": "d", "status": "blocked", "created_ts": 1}),
        )
        .unwrap();
        save_phase(&p).unwrap();
        let errs = [
            mission_start_with_reasoning("m-unk", None).unwrap_err(),
            mission_terminal_with_reasoning("m-unk", MissionStatus::Finalized, None).unwrap_err(),
            phase_start("p-unk").unwrap_err(),
            phase_complete("p-unk").unwrap_err(),
            phase_abandon("p-unk").unwrap_err(),
        ];
        for e in errs {
            let e = e.to_string();
            assert!(e.contains("status this darkmux does not know") && e.contains("Upgrade darkmux."), "{e}");
        }
        assert_eq!(load_mission("m-unk").unwrap().status, MissionStatus::Unknown, "nothing was rewritten");
    }

    #[test]
    #[serial]
    fn the_graph_report_is_stamped_and_a_newer_one_is_refused() {
        let _g = CrewGuard::new();
        save_graph_report("m-gr", &Default::default()).unwrap();
        let path = graph_report_path("m-gr");
        let mut doc = on_disk(&path);
        assert_eq!(doc["schema_version"], darkmux_types::data_version::GRAPH_REPORT_SCHEMA_VERSION);
        assert!(load_graph_report("m-gr").unwrap().is_some());
        doc["schema_version"] = serde_json::json!("999.0");
        std::fs::write(&path, doc.to_string()).unwrap();
        let err = load_graph_report("m-gr").unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux (graph report `999.0`"), "{err}");
    }

    #[test]
    #[serial]
    fn the_reconcile_warning_does_not_claim_a_reconcile_that_was_refused() {
        let _g = CrewGuard::new();
        let m: Mission = serde_json::from_value(serde_json::json!({"id": "m-rw", "description": "d", "created_ts": 1})).unwrap();
        save_mission(&m).unwrap();
        let p: Phase = serde_json::from_value(
            serde_json::json!({"id": "p-rw", "mission_id": "m-rw", "description": "d", "status": "blocked", "created_ts": 1}),
        )
        .unwrap();
        save_phase(&p).unwrap();
        let refused = phase_abandon("p-rw").unwrap_err();
        let said = reconcile_phase_warning("m-rw", &p, Some(&refused));
        assert!(said.contains("NOT reconciled") && !said.contains("reconciled to Abandoned"), "{said}");
        assert_eq!(load_phase_by_id("p-rw").unwrap().status, PhaseStatus::Unknown, "left as it is");
        let live: Phase = serde_json::from_value(
            serde_json::json!({"id": "p-live", "mission_id": "m-rw", "description": "d", "status": "running", "created_ts": 1}),
        )
        .unwrap();
        assert!(reconcile_phase_warning("m-rw", &live, None).contains("reconciled to Abandoned"));
    }

    /// Why: #3741.
    #[test]
    #[serial]
    fn every_record_path_refuses_an_id_that_is_not_one_path_segment() {
        let _g = CrewGuard::new();
        let task = |phase: &str, id: &str| -> crate::types::Task {
            serde_json::from_value(serde_json::json!({"id": id, "phase_id": phase, "description": "d", "created_ts": 1})).unwrap()
        };
        let step = |id: &str| -> crate::types::Step {
            serde_json::from_value(serde_json::json!({"id": id, "task_id": "t", "kind": "procedural.noop", "created_ts": 1})).unwrap()
        };
        let mission = |id: &str| -> Mission {
            serde_json::from_value(serde_json::json!({"id": id, "description": "d", "status": "active", "created_ts": 1})).unwrap()
        };
        let phase = |m: &str, id: &str| -> Phase {
            serde_json::from_value(serde_json::json!({"id": id, "mission_id": m, "description": "d", "status": "planned", "created_ts": 1})).unwrap()
        };
        for bad in ["../escape", "a/b", "a\\b", "..", ".", "", "a..b", "a\0b"] {
            let refused = [
                ("save_mission", save_mission(&mission(bad))),
                ("save_phase mission", save_phase(&phase(bad, "p"))),
                ("save_phase phase", save_phase(&phase("m", bad))),
                ("save_task mission", save_task(bad, &task("p", "t"))),
                ("save_task phase", save_task("m", &task(bad, "t"))),
                ("save_task task", save_task("m", &task("p", bad))),
                ("save_step mission", save_step(bad, "p", &step("s"))),
                ("save_step phase", save_step("m", bad, &step("s"))),
                ("save_step step", save_step("m", "p", &step(bad))),
                ("load_task mission", load_task(bad, "p", "t").map(|_| ())),
                ("load_task phase", load_task("m", bad, "t").map(|_| ())),
                ("load_task task", load_task("m", "p", bad).map(|_| ())),
                ("load_step mission", load_step(bad, "p", "s").map(|_| ())),
                ("load_step phase", load_step("m", bad, "s").map(|_| ())),
                ("load_step step", load_step("m", "p", bad).map(|_| ())),
                ("load_tasks mission", load_tasks_for_phase(bad, "p").map(|_| ())),
                ("load_tasks phase", load_tasks_for_phase("m", bad).map(|_| ())),
                ("load_steps mission", load_steps_for_phase(bad, "p").map(|_| ())),
                ("load_steps phase", load_steps_for_phase("m", bad).map(|_| ())),
            ];
            for (what, result) in refused {
                let err = result.expect_err(what).to_string();
                assert!(err.contains("is not a safe path segment"), "{what} {bad:?}: {err}");
            }
        }
    }

    /// Ids an older darkmux stored keep loading: the record paths refuse only what leaves the directory.
    #[test]
    #[serial]
    fn a_stored_id_with_dots_or_uppercase_still_round_trips() {
        let _g = CrewGuard::new();
        let step: crate::types::Step = serde_json::from_value(
            serde_json::json!({"id": "unit-src.Foo", "task_id": "t", "kind": "procedural.noop", "created_ts": 1}),
        )
        .unwrap();
        save_step("M-1", "Build.v2", &step).unwrap();
        assert_eq!(load_step("M-1", "Build.v2", "unit-src.Foo").unwrap().id, "unit-src.Foo");
    }
}
