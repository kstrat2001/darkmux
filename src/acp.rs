//! `darkmux acp`: darkmux as an ACP agent over stdio, for editors such as Zed. Why: #1388, #1698.
//! Stdout is the ACP wire: a mission always runs as a `mission launch` subprocess, and logs go to stderr only.

use agent_client_protocol::schema::v1::{
    AgentCapabilities, AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, CancelNotification,
    CloseSessionRequest, CloseSessionResponse, ContentBlock, ContentChunk, InitializeRequest, InitializeResponse,
    LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, SessionCapabilities, SessionCloseCapabilities,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectOption,
    SessionId, SessionNotification, SessionUpdate, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
    StopReason, ToolCallContent, ToolCallId, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind, UnstructuredCommandInput,
};
use agent_client_protocol::{Agent, Client, ConnectionTo, Stdio as AcpStdio};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio as ProcStdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::process::Command;

#[derive(Clone, Default)]
struct SessionState {
    cwd: PathBuf,
    shelf: crate::radio_answer::ArtifactShelf,
    overrides: crate::radio_answer::AnswererOverrides,
}

type Sessions = Arc<Mutex<HashMap<SessionId, SessionState>>>;

/// Several prompts may overlap on one session, and none may replace another's handle. Why: #3074.
type InFlight = Arc<Mutex<HashMap<SessionId, Vec<InFlightTask>>>>;

static NEXT_PROMPT_TICKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug)]
struct InFlightTask {
    ticket: u64,
    state: TaskState,
}

/// `Reserved` closes the lost-cancel race: a cancel can arrive before `run_cancellable` has a handle.
/// The mark belongs to one prompt, so a cancel with nothing reserved cannot abort a later one. Why: #1777, #3074.
#[derive(Debug)]
enum TaskState {
    Reserved,
    ReservedCancelled,
    Running(tokio::task::AbortHandle),
    Aborted,
}

/// Dropping it removes the entry on every exit path, including a future dropped unpolled. Why: #3074.
struct PromptTicket {
    in_flight: InFlight,
    session_id: SessionId,
    ticket: u64,
}

impl Drop for PromptTicket {
    fn drop(&mut self) {
        let mut guard = self.in_flight.lock().expect("darkmux acp: in-flight tasks mutex poisoned");
        if let Some(tasks) = guard.get_mut(&self.session_id) {
            tasks.retain(|t| t.ticket != self.ticket);
            if tasks.is_empty() {
                guard.remove(&self.session_id);
            }
        }
    }
}

/// Call synchronously in the request handler, before `cx.spawn`. Why: #3074.
fn reserve_prompt(in_flight: &InFlight, session_id: &SessionId) -> PromptTicket {
    let ticket = NEXT_PROMPT_TICKET.fetch_add(1, Ordering::SeqCst);
    in_flight
        .lock()
        .expect("darkmux acp: in-flight tasks mutex poisoned")
        .entry(session_id.clone())
        .or_default()
        .push(InFlightTask { ticket, state: TaskState::Reserved });
    PromptTicket { in_flight: in_flight.clone(), session_id: session_id.clone(), ticket }
}

/// `true` when a cancel already reached the reservation: the caller must abort `handle` now. Why: #3074.
fn attach_abort_handle(ticket: &PromptTicket, handle: tokio::task::AbortHandle) -> bool {
    let mut guard = ticket.in_flight.lock().expect("darkmux acp: in-flight tasks mutex poisoned");
    let Some(task) = guard
        .get_mut(&ticket.session_id)
        .and_then(|tasks| tasks.iter_mut().find(|t| t.ticket == ticket.ticket))
    else {
        return false;
    };
    match task.state {
        TaskState::ReservedCancelled => {
            task.state = TaskState::Aborted;
            true
        }
        _ => {
            task.state = TaskState::Running(handle);
            false
        }
    }
}

/// Checked before spawning, so a prompt cancelled before its first poll never starts. Why: #3074.
fn reservation_cancelled(ticket: &PromptTicket) -> bool {
    let guard = ticket.in_flight.lock().expect("darkmux acp: in-flight tasks mutex poisoned");
    guard
        .get(&ticket.session_id)
        .and_then(|tasks| tasks.iter().find(|t| t.ticket == ticket.ticket))
        .is_some_and(|task| matches!(task.state, TaskState::ReservedCancelled))
}

/// Counts only prompts it newly reaches; entries stay until their tickets drop. Why: #3091.
fn abort_session_prompts(in_flight: &InFlight, session_id: &SessionId) -> usize {
    let mut guard = in_flight.lock().expect("darkmux acp: in-flight tasks mutex poisoned");
    let Some(tasks) = guard.get_mut(session_id) else {
        return 0;
    };
    let mut reached = 0;
    for task in tasks.iter_mut() {
        match std::mem::replace(&mut task.state, TaskState::Aborted) {
            TaskState::Reserved => {
                task.state = TaskState::ReservedCancelled;
                reached += 1;
            }
            TaskState::Running(handle) => {
                handle.abort();
                reached += 1;
            }
            TaskState::ReservedCancelled => {
                task.state = TaskState::ReservedCancelled;
            }
            TaskState::Aborted => {}
        }
    }
    reached
}

const RADIO_HOST_CONFIG_ID: &str = "radio-host";
const RADIO_HUMOR_CONFIG_ID: &str = "humor";
/// Selecting it clears the session override; no profile by this name needs to exist. Why: #1698.
const RADIO_HOST_DEFAULT_CHOICE: &str = "__default__";

fn build_session_config_options(overrides: &crate::radio_answer::AnswererOverrides) -> Vec<SessionConfigOption> {
    let mut host_choices: Vec<SessionConfigSelectOption> =
        vec![SessionConfigSelectOption::new(RADIO_HOST_DEFAULT_CHOICE, "Use configured default")];
    host_choices.extend(
        crate::radio_answer::available_profile_names()
            .into_iter()
            .map(|name| SessionConfigSelectOption::new(name.clone(), name)),
    );
    let host_current = overrides.profile_name.clone().unwrap_or_else(|| RADIO_HOST_DEFAULT_CHOICE.to_string());
    let radio_host = SessionConfigOption::select(RADIO_HOST_CONFIG_ID, "Radio host", host_current, host_choices)
        .description(Some(
            "Which profile answers grounded questions in the radio channel (the panel's no-slash chat)."
                .to_string(),
        ))
        .category(Some(SessionConfigOptionCategory::Model));

    let humor_choices: Vec<SessionConfigSelectOption> = crate::radio_answer::HUMOR_PRESETS
        .iter()
        .map(|h| SessionConfigSelectOption::new(h.to_string(), format!("{h}%")))
        .collect();
    let humor_current = overrides
        .humor
        .unwrap_or_else(darkmux_types::config_access::radio_humor)
        .to_string();
    let humor = SessionConfigOption::select(RADIO_HUMOR_CONFIG_ID, "Radio humor", humor_current, humor_choices)
        .description(Some("How much wit RADIO's persona spends versus plain answers.".to_string()))
        .category(Some(SessionConfigOptionCategory::ModelConfig));

    vec![radio_host, humor]
}

/// Callers must respond to the request first: Zed drops an update naming a session id it does not know yet. Why: #1698.
fn advertise_panel_commands(
    cx: &ConnectionTo<Client>,
    session_id: SessionId,
    origin: &str,
) -> Result<(), agent_client_protocol::Error> {
    eprintln!("[darkmux-acp] {origin}: advertising `/{}`", crate::acp_panel::MISSION_COMMAND);
    let commands = AvailableCommandsUpdate::new(vec![AvailableCommand::new(
        crate::acp_panel::MISSION_COMMAND,
        crate::acp_panel::MISSION_DESCRIPTION,
    )
    .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
        crate::acp_panel::MISSION_HINT,
    )))]);
    cx.send_notification(SessionNotification::new(
        session_id,
        SessionUpdate::AvailableCommandsUpdate(commands),
    ))
}

/// Unknown ids and values are no-ops: the response echoes the unchanged options, never a protocol error. Why: #1698.
fn apply_config_option(overrides: &mut crate::radio_answer::AnswererOverrides, config_id: &str, value: &SessionConfigOptionValue) {
    let Some(value_id) = value.as_value_id() else { return };
    let raw = value_id.0.as_ref();
    match config_id {
        RADIO_HOST_CONFIG_ID => {
            overrides.profile_name = (raw != RADIO_HOST_DEFAULT_CHOICE).then(|| raw.to_string());
        }
        RADIO_HUMOR_CONFIG_ID => {
            if let Ok(n) = raw.parse::<u8>() {
                overrides.humor = Some(n.min(100));
            }
        }
        _ => {}
    }
}

/// One value, so the loop's call site cannot hand `should_idle_exit` a stand-in. Monotonic time: a suspended laptop accrues no idleness.
/// Never migrate it to `SystemTime` (#2479). Why: #2545.
struct IdleState {
    started: std::time::Instant,
    last_activity: AtomicU64,
    in_flight: AtomicI64,
    /// Never cleared. Why: #1781.
    session_ever_attached: AtomicBool,
}

impl IdleState {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            last_activity: AtomicU64::new(0),
            in_flight: AtomicI64::new(0),
            session_ever_attached: AtomicBool::new(false),
        }
    }

    fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    /// Every client message counts, not only prompts: it decides when the hard ceiling starts counting. Why: #2545.
    fn record_activity(&self) {
        self.last_activity.store(self.elapsed_secs(), Ordering::SeqCst);
    }

    fn record_session_attached(&self) {
        self.session_ever_attached.store(true, Ordering::SeqCst);
        self.record_activity();
    }

    fn command_started(&self) {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
    }

    /// Stamps activity before dropping the count, so a long command's finish never reads as a stale idle window. Why: #1781.
    fn command_finished(&self) {
        self.record_activity();
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

const HARD_IDLE_MULTIPLIER: u64 = 48;

const HARD_IDLE_FLOOR_SECONDS: u64 = 7 * 24 * 60 * 60;

/// 48x the soft window, never under a week of uptime: a day is inside ordinary use, and a killed panel needs an IDE restart. Why: #2545.
fn hard_idle_threshold(idle_threshold_seconds: u64) -> u64 {
    idle_threshold_seconds.saturating_mul(HARD_IDLE_MULTIPLIER).max(HARD_IDLE_FLOOR_SECONDS)
}

/// Never attached: reclaimed at the configured window. Ever attached: only at `hard_idle_threshold`.
/// Ever attached, not attached now: `session/close` empties the map while the client stays live. Why: #1781.
fn should_idle_exit(state: &IdleState, now_secs: u64, idle_threshold_seconds: u64) -> bool {
    if state.in_flight.load(Ordering::SeqCst) > 0 {
        return false;
    }
    let idle_for = now_secs.saturating_sub(state.last_activity.load(Ordering::SeqCst));
    let threshold = if state.session_ever_attached.load(Ordering::SeqCst) {
        hard_idle_threshold(idle_threshold_seconds)
    } else {
        idle_threshold_seconds
    };
    idle_for >= threshold
}

/// `acp_idle_exit_minutes == 0` disables it. Atomics only, so no lock poisoned by a panicking handler can disable it. Why: #3923.
async fn idle_self_exit_loop(idle: Arc<IdleState>) {
    let idle_minutes = darkmux_types::config_access::acp_idle_exit_minutes();
    if idle_minutes == 0 {
        return;
    }
    idle_self_exit_loop_with(
        idle,
        idle_minutes.saturating_mul(60),
        std::time::Duration::from_secs(60),
        |message| {
            eprintln!("{message}");
            std::process::exit(0);
        },
    )
    .await;
}

/// The seam a wire test runs against the real served state: without it the fix could be reverted with every test green. Why: #2545.
async fn idle_self_exit_loop_with(
    idle: Arc<IdleState>,
    idle_seconds: u64,
    tick: std::time::Duration,
    on_exit: impl Fn(String),
) {
    loop {
        tokio::time::sleep(tick).await;
        let now_secs = idle.elapsed_secs();
        if should_idle_exit(&idle, now_secs, idle_seconds) {
            let idle_for = now_secs.saturating_sub(idle.last_activity.load(Ordering::SeqCst));
            let reason = if idle.session_ever_attached.load(Ordering::SeqCst) {
                format!(
                    "no client traffic since the last session, past the {}s hard ceiling",
                    hard_idle_threshold(idle_seconds)
                )
            } else {
                format!("no session ever attached, past the {idle_seconds}s configured window")
            };
            on_exit(format!(
                "[darkmux-acp] idle for {idle_for}s with zero commands in flight — {reason}; \
                 self-exiting"
            ));
            return;
        }
    }
}

/// Injectable so wire tests use a canned router, never a live model. Why: #1698.
type RouterCall = Arc<dyn Fn(&str) -> Result<String> + Send + Sync>;

/// Injectable like `RouterCall`. Production pins the panel surface: ACP is the panel by construction. Why: #1861.
type AnswererCall =
    Arc<dyn Fn(&str, &crate::radio_answer::AnswererOverrides, Option<crate::fleet::Boundary>) -> Result<String> + Send + Sync>;

/// Injectable: production reads the profile registry, so a wire test would depend on the host's default profile. Why: #1698.
type ScopeCall = Arc<dyn Fn(&crate::radio_answer::AnswererOverrides) -> crate::radio_answer::GroundingScope + Send + Sync>;

/// Injectable: production reads the host's model server and the profile registry. Why: #2917.
type BusyCall = Arc<dyn Fn(&crate::radio_answer::AnswererOverrides) -> Option<crate::radio_busy::BusyReport> + Send + Sync>;

type FleetCall = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone)]
struct SeatCalls {
    call: AnswererCall,
    scope: ScopeCall,
    busy: BusyCall,
    fleet: FleetCall,
}

pub fn run() -> Result<i32> {
    darkmux_types::config_enum::name_this_process("the editor's darkmux agent (`darkmux acp`)");
    // Of its own, so a signal is still heard while the editor's runtime below ends. Why: #2476, #2627, #3794.
    let signals = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .context("building the signal runtime for `darkmux acp`")?;
    signals.spawn(host_shutdown_reap_loop(reap_on_host_shutdown));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building the tokio runtime for `darkmux acp`")?;
    let router: RouterCall = Arc::new(crate::radio::dispatch_router_call);
    // ACP is the panel surface by construction; pinned by a test. Why: #1861.
    let answerer: AnswererCall = Arc::new(
        |m: &str, overrides: &crate::radio_answer::AnswererOverrides, boundary: Option<crate::fleet::Boundary>| {
            crate::radio_answer::dispatch_answerer_call_with(m, overrides, crate::radio::RadioSurface::Panel, boundary)
        },
    );
    let scope: ScopeCall = Arc::new(crate::radio_answer::grounding_scope_for);
    let busy: BusyCall = Arc::new(crate::radio_busy::answering_seat_busy);
    let fleet: FleetCall = Arc::new(crate::radio_answer::fleet_grounding);
    let served = rt.block_on(async {
        serve(router, SeatCalls { call: answerer, scope, busy, fleet }, Arc::new(IdleState::new()), AcpStdio::new()).await
    });
    // Ends radio's calls, which nobody waits for now, and waits for a panel run the editor left. Why: #3794.
    drop(rt);
    served?;
    Ok(0)
}

/// Only how long this process watches before exiting, never a kill budget: the finalize is fsync-bound. Why: #2627.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Panel runs and radio's calls on this process's threads: `process::exit` would cut off their last records. Why: #3794.
static IN_PROCESS_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct InProcessRun;

impl InProcessRun {
    fn begin() -> Self {
        IN_PROCESS_RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for InProcessRun {
    fn drop(&mut self) {
        IN_PROCESS_RUNS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn own_runs() -> usize {
    IN_PROCESS_RUNS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Kills on every poll: a run may start its child after the last one. Why: #3794.
fn own_runs_end_by(deadline: std::time::Instant, spare: &std::collections::BTreeSet<u32>) -> bool {
    wait_until(deadline, || {
        darkmux_types::child_registry::kill_all_except(darkmux_types::child_registry::SIGKILL, spare);
        own_runs() == 0
    })
}

/// Polls `over` until it holds or `deadline` passes; answers whether it held.
fn wait_until(deadline: std::time::Instant, over: impl Fn() -> bool) -> bool {
    while !over() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    true
}

/// Launch children get SIGTERM and a bounded wait, never SIGKILL: a kill races their finalize and orphans grandchildren.
/// This process's own runs stop on the interrupt flag and get the same wait. Why: #2627, #3794.
fn reap_on_host_shutdown(signo: i32) {
    eprintln!("[darkmux-acp] shutdown signal received — reaping in-flight dispatch children");
    darkmux_types::interrupt::mark_interrupted();

    let launch_pids: std::collections::BTreeSet<u32> =
        LAUNCH_CHILDREN.lock().map(|s| s.clone()).unwrap_or_default();
    for pid in &launch_pids {
        if let Err(e) = darkmux_types::child_registry::kill_pid(*pid, darkmux_types::child_registry::SIGTERM) {
            if e.raw_os_error() != Some(darkmux_types::child_registry::ESRCH) {
                eprintln!(
                    "[darkmux-acp] could not forward the shutdown signal to `mission launch` (pid {pid}): {e}"
                );
            }
        }
    }
    darkmux_types::child_registry::kill_all_except(darkmux_types::child_registry::SIGKILL, &launch_pids);
    let deadline = std::time::Instant::now() + SHUTDOWN_GRACE;
    // `kill(pid, 0)` is the POSIX existence probe, not a signal. Why: #2627.
    let launches_ended = || launch_pids.iter().all(|pid| darkmux_types::child_registry::kill_pid(*pid, 0).is_err());
    if !wait_until(deadline, launches_ended) {
        eprintln!(
            "[darkmux-acp] `mission launch` (pid(s) {launch_pids:?}) still finishing after {}s \
             — exiting now without forcing it down; `darkmux mission status` shows whether it \
             finalized, `darkmux mission abort <id>` closes it if not.",
            SHUTDOWN_GRACE.as_secs()
        );
    }
    if !own_runs_end_by(deadline, &launch_pids) {
        eprintln!(
            "[darkmux-acp] {} command(s) or answer(s) did not stop within {}s, and darkmux exits without waiting \
             for them. A run on this machine that they leave without an ending will read as abandoned in `darkmux run list`",
            own_runs(),
            SHUTDOWN_GRACE.as_secs()
        );
    }
    std::process::exit(shutdown_exit_code(signo));
}

fn shutdown_exit_code(signo: i32) -> i32 {
    128 + signo
}

fn log_initialize(initialize: &InitializeRequest) {
    eprintln!("[darkmux-acp] initialize: client requested protocol version {}", initialize.protocol_version);
    if let Some(info) = &initialize.client_info {
        eprintln!("[darkmux-acp] initialize: client_info = {} {}", info.name, info.version);
    }
}

fn slash_verb(text: &str) -> std::result::Result<crate::acp_panel::MissionVerb, String> {
    match crate::acp_panel::parse_invocation(text) {
        Some(crate::acp_panel::PanelInvocation::Mission(verb)) => Ok(verb),
        Some(crate::acp_panel::PanelInvocation::Refused(reply)) => Err(reply),
        None => Err(crate::acp_panel::not_a_command_message()),
    }
}

/// Unique across processes: an editor loads threads an earlier process saved beside the ones this one mints. Why: #1698.
fn mint_session_id(ordinal: u64) -> SessionId {
    let micros = std::time::UNIX_EPOCH.elapsed().map(|d| d.as_micros()).unwrap_or(0);
    SessionId::new(format!("darkmux-acp-{micros:x}-{:x}-{ordinal}", std::process::id()))
}

/// `darkmux-acp-<n>`, the form every process once counted from 1, so it may name several saved threads. Why: #1698.
fn is_repeating_session_id(id: &SessionId) -> bool {
    id.0.strip_prefix("darkmux-acp-").is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
}

/// A held id keeps its shelf and overrides and takes the new `cwd`. A repeating id open in another project is another
/// thread: refused, or replaced when that project is gone. Why: #1698.
fn attach_loaded_session(
    sessions: &Sessions,
    request: &LoadSessionRequest,
) -> std::result::Result<crate::radio_answer::AnswererOverrides, agent_client_protocol::Error> {
    let mut guard = sessions.lock().expect("darkmux acp: sessions mutex poisoned");
    let open_in = guard.get(&request.session_id).map(|s| s.cwd.clone());
    if let Some(open_in) = open_in.filter(|open| is_repeating_session_id(&request.session_id) && *open != request.cwd) {
        if !is_deleted(&open_in) {
            return Err(repeating_id_open_elsewhere(&request.session_id, &open_in));
        }
        guard.remove(&request.session_id);
    }
    let state = guard.entry(request.session_id.clone()).or_default();
    state.cwd = request.cwd.clone();
    Ok(state.overrides.clone())
}

/// Only a directory missing from a parent that is still there: an unmounted drive or a refused look may come back.
fn is_deleted(dir: &Path) -> bool {
    let missing = std::fs::symlink_metadata(dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    missing && dir.parent().is_some_and(Path::is_dir)
}

fn repeating_id_open_elsewhere(id: &SessionId, open_in: &Path) -> agent_client_protocol::Error {
    let message = format!(
        "another thread with this id (`{id}`) is open in {}: an earlier darkmux gave both the same id. Close that \
         thread and open this one again, or start a new thread. If that thread is already closed, restart the \
         editor's darkmux agent, which frees the id.",
        open_in.display()
    );
    agent_client_protocol::Error::new(i32::from(agent_client_protocol::ErrorCode::InvalidParams), message)
}

/// `transport` and `idle` are injectable, so wire tests run this same handler chain and observe the latch. Why: #2545.
async fn serve(
    router_call: RouterCall,
    seat: SeatCalls,
    idle: Arc<IdleState>,
    transport: impl agent_client_protocol::ConnectTo<Agent> + 'static,
) -> Result<()> {
    let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
    let next_session_ordinal = Arc::new(AtomicU64::new(1));

    tokio::spawn(idle_self_exit_loop(idle.clone()));

    let in_flight_tasks: InFlight = Arc::new(Mutex::new(HashMap::new()));

    let sessions_for_new = sessions.clone();
    let ordinal_for_new = next_session_ordinal.clone();
    let sessions_for_prompt = sessions.clone();
    let router_for_prompt = router_call.clone();
    let seat_for_prompt = seat.clone();
    let sessions_for_load = sessions.clone();
    let sessions_for_config = sessions.clone();
    let sessions_for_close = sessions.clone();
    let idle_for_new = idle.clone();
    let idle_for_prompt = idle.clone();
    let idle_for_load = idle.clone();
    let idle_for_config = idle.clone();
    let idle_for_cancel = idle.clone();
    let idle_for_close = idle.clone();
    let in_flight_tasks_for_prompt = in_flight_tasks.clone();
    let in_flight_tasks_for_cancel = in_flight_tasks.clone();
    let in_flight_tasks_for_close = in_flight_tasks.clone();

    Agent
        .builder()
        .on_receive_request(
            async move |initialize: InitializeRequest, responder, _cx| {
                log_initialize(&initialize);
                responder.respond(
                    InitializeResponse::new(initialize.protocol_version)
                        .agent_capabilities(
                            AgentCapabilities::new()
                                .load_session(true)
                                .session_capabilities(
                                    SessionCapabilities::new().close(SessionCloseCapabilities::new()),
                                ),
                        ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                idle_for_new.record_session_attached();
                let ordinal = ordinal_for_new.fetch_add(1, Ordering::Relaxed);
                let session_id = mint_session_id(ordinal);
                let overrides = crate::radio_answer::AnswererOverrides::default();
                sessions_for_new.lock().expect("darkmux acp: sessions mutex poisoned").insert(
                    session_id.clone(),
                    SessionState { cwd: request.cwd.clone(), shelf: Default::default(), overrides: overrides.clone() },
                );

                eprintln!(
                    "[darkmux-acp] session/new: {session_id} cwd={}",
                    request.cwd.display()
                );

                // Respond first, then advertise: Zed drops an update naming a session id it does not know yet. Why: #1698.
                responder.respond(
                    NewSessionResponse::new(session_id.clone())
                        .config_options(Some(build_session_config_options(&overrides))),
                )?;

                advertise_panel_commands(&cx, session_id, "session/new")
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                idle_for_prompt.record_activity();
                let session_id = request.session_id.clone();
                let text = extract_text(&request.prompt);
                let trimmed = text.trim();

                // A leading `/` is the deterministic grammar; any other non-empty text goes to the routing seat. Why: #1698.
                if trimmed.is_empty() {
                    let _ = cx.send_notification(agent_chunk(&session_id, crate::acp_panel::not_a_command_message()));
                    return responder.respond(PromptResponse::new(StopReason::EndTurn));
                }

                if trimmed.starts_with('/') {
                    let verb = match slash_verb(&text) {
                        Ok(verb) => verb,
                        Err(reply) => {
                            let _ = cx.send_notification(agent_chunk(&session_id, reply));
                            return responder.respond(PromptResponse::new(StopReason::EndTurn));
                        }
                    };

                    let Some(cwd) = session_cwd(&sessions_for_prompt, &session_id) else {
                        let _ = cx.send_notification(agent_chunk(&session_id, NO_CWD_MESSAGE));
                        return responder.respond(PromptResponse::new(StopReason::EndTurn));
                    };

                    // Run the command on its own task, never awaited inline: a gated command waits on a permission reply
                    // that only this dispatch loop can deliver, so an inline await deadlocks. Why: #1684.
                    let cx_task = cx.clone();
                    let sessions_for_task = sessions_for_prompt.clone();
                    let idle_for_task = idle_for_prompt.clone();
                    // Reserved before `cx.spawn`, so a cancel ahead of the task's first poll still reaches it. Why: #3074.
                    let prompt_ticket = reserve_prompt(&in_flight_tasks_for_prompt, &session_id);
                    return cx.spawn(async move {
                        // Incremented inside the future: a failed `cx.spawn` never runs it, so counting earlier would leak a count. Why: #1698.
                        idle_for_task.command_started();
                        // Nothing below may panic or return a hard error across the protocol boundary: a chunk of text explains, a dead agent does not. Why: #1684.
                        let work_session_id = session_id.clone();
                        let work_cx = cx_task.clone();
                        let work_sessions = sessions_for_task.clone();
                        let work_cwd = cwd.clone();
                        let stop_reason = run_cancellable(
                            prompt_ticket,
                            session_id.clone(),
                            cx_task.clone(),
                            async move {
                                execute_mission_verb(&work_session_id, verb, &work_cwd, &work_cx, &work_sessions).await
                            },
                        )
                        .await;
                        idle_for_task.command_finished();

                        responder.respond(PromptResponse::new(stop_reason))
                    });
                }

                let Some(cwd) = session_cwd(&sessions_for_prompt, &session_id) else {
                    let _ = cx.send_notification(agent_chunk(&session_id, NO_CWD_MESSAGE));
                    return responder.respond(PromptResponse::new(StopReason::EndTurn));
                };
                let cx_task = cx.clone();
                let router_for_task = router_for_prompt.clone();
                let seat_for_task = seat_for_prompt.clone();
                let sessions_for_task = sessions_for_prompt.clone();
                let idle_for_task = idle_for_prompt.clone();
                // (#3074) Reserved before `cx.spawn`; see the slash path.
                let prompt_ticket = reserve_prompt(&in_flight_tasks_for_prompt, &session_id);
                cx.spawn(async move {
                    idle_for_task.command_started();
                    let work_session_id = session_id.clone();
                    let work_cx = cx_task.clone();
                    let work_sessions = sessions_for_task.clone();
                    let work_cwd = cwd.clone();
                    let work_text = text.clone();
                    let stop_reason = run_cancellable(
                        prompt_ticket,
                        session_id.clone(),
                        cx_task.clone(),
                        async move {
                            run_no_slash_route(
                                &work_session_id,
                                &work_text,
                                &work_cwd,
                                &work_cx,
                                router_for_task,
                                seat_for_task,
                                &work_sessions,
                            )
                            .await
                        },
                    )
                    .await;
                    idle_for_task.command_finished();
                    responder.respond(PromptResponse::new(stop_reason))
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        // Minimal `session/load`: restore `cwd`, replay nothing; commands are stateless views. Why: #1698.
        .on_receive_request(
            async move |request: LoadSessionRequest, responder, cx: ConnectionTo<Client>| {
                idle_for_load.record_session_attached();
                handle_load_session_request(&sessions_for_load, &request, responder, &cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                // Picker changes are activity: an operator adjusting them must not be idle-exited. Why: #1698.
                idle_for_config.record_activity();
                // `get_mut`, never `entry`: an untrusted id must not grow the map or leave `cwd` empty.
                // The lock is released before the registry read: no I/O under the sessions mutex. Why: #1698.
                let overrides = {
                    let mut guard = sessions_for_config.lock().expect("darkmux acp: sessions mutex poisoned");
                    match guard.get_mut(&request.session_id) {
                        Some(state) => {
                            apply_config_option(&mut state.overrides, request.config_id.0.as_ref(), &request.value);
                            state.overrides.clone()
                        }
                        None => {
                            eprintln!(
                                "[darkmux-acp] session/set_config_option: unknown session {} — ignoring",
                                request.session_id
                            );
                            crate::radio_answer::AnswererOverrides::default()
                        }
                    }
                };
                let updated = build_session_config_options(&overrides);
                responder.respond(SetSessionConfigOptionResponse::new(updated))
            },
            agent_client_protocol::on_receive_request!(),
        )
        // A cancel with nothing in flight is a no-op and cannot abort a later prompt. Why: #3074.
        .on_receive_notification(
            async move |cancel: CancelNotification, _cx| {
                handle_cancel_notification(&in_flight_tasks_for_cancel, &idle_for_cancel, &cancel);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        // Close implies cancel, then removes the session, so its id behaves as never minted. Why: #1684.
        .on_receive_request(
            async move |request: CloseSessionRequest, responder, _cx| {
                handle_close_session_request(
                    &in_flight_tasks_for_close,
                    &sessions_for_close,
                    &idle_for_close,
                    &request.session_id,
                );
                responder.respond(CloseSessionResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_to(transport)
        .await?;

    Ok(())
}

fn handle_load_session_request(
    sessions: &Sessions,
    request: &LoadSessionRequest,
    responder: agent_client_protocol::Responder<LoadSessionResponse>,
    cx: &ConnectionTo<Client>,
) -> std::result::Result<(), agent_client_protocol::Error> {
    eprintln!("[darkmux-acp] session/load: {} cwd={}", request.session_id, request.cwd.display());
    let overrides = match attach_loaded_session(sessions, request) {
        Ok(overrides) => overrides,
        Err(refused) => return responder.respond_with_error(refused),
    };
    // Respond with the pickers, then re-advertise commands, so a resumed thread looks unchanged. Why: #1698.
    responder.respond(LoadSessionResponse::new().config_options(Some(build_session_config_options(&overrides))))?;
    advertise_panel_commands(cx, request.session_id.clone(), "session/load")
}

fn handle_cancel_notification(
    in_flight: &InFlight,
    idle: &Arc<IdleState>,
    cancel: &CancelNotification,
) {
    // A cancel is client activity. Why: #2545.
    idle.record_activity();
    let reached = abort_session_prompts(in_flight, &cancel.session_id);
    eprintln!(
        "[darkmux-acp] session/cancel: {} — aborting {reached} in-flight command(s)",
        cancel.session_id,
    );
}

fn handle_close_session_request(
    in_flight: &InFlight,
    sessions: &Sessions,
    idle: &Arc<IdleState>,
    session_id: &SessionId,
) {
    // (#1781) Same activity stamp as `session/cancel`.
    idle.record_activity();
    abort_session_prompts(in_flight, session_id);
    let existed = sessions
        .lock()
        .expect("darkmux acp: sessions mutex poisoned")
        .remove(session_id)
        .is_some();
    eprintln!(
        "[darkmux-acp] session/close: {} ({})",
        session_id,
        if existed { "pruned" } else { "already unknown" }
    );
}

/// Its own `tokio::spawn`'d task, so a cancel has a handle: `cx.spawn` returns none. Why: #1684.
/// An abort ends with `StopReason::Cancelled`; an error or panic ends the turn with a failure chunk.
async fn run_cancellable(
    ticket: PromptTicket,
    session_id: SessionId,
    cx: ConnectionTo<Client>,
    work: impl std::future::Future<Output = Result<()>> + Send + 'static,
) -> StopReason {
    if reservation_cancelled(&ticket) {
        drop(ticket);
        return report_cancelled(&session_id, &cx);
    }
    let handle = tokio::spawn(work);
    // A cancel may have reached the reservation before a handle existed. Why: #1777.
    if attach_abort_handle(&ticket, handle.abort_handle()) {
        handle.abort();
    }
    let outcome = handle.await;
    drop(ticket);

    match outcome {
        Ok(Ok(())) => StopReason::EndTurn,
        Ok(Err(err)) => {
            eprintln!("[darkmux-acp] session/prompt: command failed: {err:#}");
            let _ = cx.send_notification(agent_chunk(&session_id, format!("darkmux acp: command failed: {err:#}")));
            StopReason::EndTurn
        }
        Err(join_err) if join_err.is_cancelled() => report_cancelled(&session_id, &cx),
        Err(join_err) => {
            eprintln!("[darkmux-acp] session/prompt: command task panicked: {join_err}");
            let _ = cx.send_notification(agent_chunk(
                &session_id,
                format!("darkmux acp: internal error — the command task panicked: {join_err}"),
            ));
            StopReason::EndTurn
        }
    }
}

fn report_cancelled(session_id: &SessionId, cx: &ConnectionTo<Client>) -> StopReason {
    eprintln!("[darkmux-acp] session/prompt: {session_id} cancelled via session/cancel");
    let _ = cx.send_notification(agent_chunk(session_id, "darkmux: cancelled.".to_string()));
    StopReason::Cancelled
}

const NO_CWD_MESSAGE: &str = "darkmux acp: internal error — no working directory recorded for this \
     session (was `session/new` skipped?). Start a new session and try again.";

fn session_cwd(sessions: &Sessions, session_id: &SessionId) -> Option<PathBuf> {
    sessions
        .lock()
        .expect("darkmux acp: sessions mutex poisoned")
        .get(session_id)
        .map(|s| s.cwd.clone())
}

/// Cloned under the lock and released, so the slow answering dispatch never holds the sessions mutex. Why: #1698.
fn session_answer_context(
    sessions: &Sessions,
    session_id: &SessionId,
) -> (crate::radio_answer::ArtifactShelf, crate::radio_answer::AnswererOverrides) {
    sessions
        .lock()
        .expect("darkmux acp: sessions mutex poisoned")
        .get(session_id)
        .map(|s| (s.shelf.clone(), s.overrides.clone()))
        .unwrap_or_default()
}

/// A vanished session is a silent no-op: the shelf is best-effort bookkeeping. Why: #1698.
fn session_shelf_push(sessions: &Sessions, session_id: &SessionId, entry: crate::radio_answer::ShelfEntry) {
    if let Some(state) = sessions.lock().expect("darkmux acp: sessions mutex poisoned").get_mut(session_id) {
        state.shelf.push(entry);
    }
}

async fn execute_mission_verb(
    session_id: &SessionId,
    verb: crate::acp_panel::MissionVerb,
    cwd: &Path,
    cx: &ConnectionTo<Client>,
    sessions: &Sessions,
) -> Result<()> {
    use crate::acp_panel::MissionVerb;
    match verb {
        MissionVerb::List => {
            let text = tokio::task::spawn_blocking(crate::acp_panel::mission_list_text)
                .await
            .context("joining the mission list task")?;
            Ok(cx.send_notification(agent_chunk(session_id, text))?)
        }
        MissionVerb::Show { id } => {
            let shown = tokio::task::spawn_blocking(move || crate::mission_show::build(&id))
                .await
                .context("joining the mission show task")?;
            let text = match shown {
                Ok(show) => crate::mission_show::render_text(&show),
                Err(e) => format!("darkmux: {e:#}"),
            };
            Ok(cx.send_notification(agent_chunk(session_id, text))?)
        }
        MissionVerb::Launch { config_id, rest } => match crate::acp_panel::plan_launch(&config_id, &rest) {
            Ok(plan) => execute_launch_plan(session_id, plan, cwd, cx, sessions).await,
            Err(e) => Ok(cx.send_notification(agent_chunk(session_id, format!("darkmux: {e:#}")))?),
        },
    }
}

/// The slash path and the routed no-slash path both run through here: same inputs, primitives and gates. Why: #1698.
async fn execute_launch_plan(
    session_id: &SessionId,
    plan: crate::acp_panel::LaunchPlan,
    cwd: &Path,
    cx: &ConnectionTo<Client>,
    sessions: &Sessions,
) -> Result<()> {
    let Some(prepared) = prepare_or_report(session_id, &plan, cwd, cx)? else { return Ok(()) };
    run_prepared_launch(session_id, plan, prepared, cwd, cx, sessions).await
}

fn prepare_or_report(
    session_id: &SessionId,
    plan: &crate::acp_panel::LaunchPlan,
    cwd: &Path,
    cx: &ConnectionTo<Client>,
) -> Result<Option<crate::acp_panel::PreparedLaunch>> {
    let prepared = match plan.prepare(cwd) {
        Ok(crate::acp_panel::Prepared::Ready(prepared)) => prepared,
        Ok(crate::acp_panel::Prepared::Nothing(msg)) => {
            cx.send_notification(agent_chunk(session_id, msg))?;
            return Ok(None);
        }
        Err(e) => {
            let reply = format!("darkmux: `{}` cannot run here: {e:#}", plan.config_id);
            cx.send_notification(agent_chunk(session_id, reply))?;
            return Ok(None);
        }
    };
    if let Some(note) = &prepared.note {
        let _ = cx.send_notification(agent_chunk(session_id, format!("darkmux: {note}")));
    }
    Ok(Some(prepared))
}

async fn run_prepared_launch(
    session_id: &SessionId,
    plan: crate::acp_panel::LaunchPlan,
    prepared: crate::acp_panel::PreparedLaunch,
    cwd: &Path,
    cx: &ConnectionTo<Client>,
    sessions: &Sessions,
) -> Result<()> {
    match plan.route {
        crate::acp_panel::LaunchRoute::Ephemeral => {
            let params = prepared.params.clone();
            run_ephemeral_command(session_id, plan.config, params, plan.raw_args, cwd.to_path_buf(), cx, sessions).await
        }
        crate::acp_panel::LaunchRoute::Launch => {
            run_launch_command(session_id, &plan.config_id, &prepared.params, &plan.raw_args, cwd, cx, sessions).await
        }
    }
}

/// The provenance chunk goes before the launch, and the pick still needs the permission dialog. Why: #1698.
/// The router's refusal reason is never shown (#3123); routing runs on `spawn_blocking`, never the event loop.
async fn run_no_slash_route(
    session_id: &SessionId,
    text: &str,
    cwd: &Path,
    cx: &ConnectionTo<Client>,
    router_call: RouterCall,
    seat: SeatCalls,
    sessions: &Sessions,
) -> Result<()> {
    // Bad enum config refuses here, before the routing call. Why: #2947.
    if let Err(bad) = darkmux_crew::user_files::preflight(darkmux_types::config_enum::Scope::Dispatch) {
        cx.send_notification(agent_chunk(session_id, format!("darkmux radio: {bad}\n")))?;
        return Ok(());
    }
    let decision = routed_decision(session_id, text, cx, router_call).await?;

    match decision {
        // A refusal goes to the answering seat; its reason is not shown. Why: #3123.
        crate::radio::RouteDecision::Refuse { .. } => {
            answer_no_slash_refusal(session_id, text, cx, seat, sessions).await
        }
        // Not a refusal: the routing seat could not run at all. The answering
        // seat would fail the same way, so say it once and stop.
        crate::radio::RouteDecision::Unavailable { error } => {
            cx.send_notification(agent_chunk(session_id, format!("darkmux: could not reach a model.\n{error}")))?;
            Ok(())
        }
        crate::radio::RouteDecision::Route { command, args } => {
            announce_and_confirm_route(session_id, &command, &args, cwd, cx, sessions).await
        }
    }
}

async fn routed_decision(
    session_id: &SessionId,
    text: &str,
    cx: &ConnectionTo<Client>,
    router_call: RouterCall,
) -> Result<crate::radio::RouteDecision> {
    let text_owned = text.to_string();
    // Dropped by a cancel or with the editor, which ends the call. Why: #3794, #3923.
    let wanted = darkmux_crew::step_stop::Wanted::default();
    let running = InProcessRun::begin();
    let mut routing = tokio::task::spawn_blocking(wanted.call(move || {
        let _running = running;
        match crate::radio::compile_catalog() {
            Ok(catalog) => {
                crate::radio::route_and_record(&text_owned, &catalog, crate::radio::RadioSurface::Panel, &mut |message: &str| {
                    (router_call)(message)
                })
            }
            // Every launch is refused, so there is nothing to route to: the
            // refusal is the reason, handed to the answering seat like any other.
            Err(refusal) => crate::radio::RouteDecision::Refuse { reason: format!("{refusal:#}") },
        }
    }));
    // Past the slow-notice threshold the panel says what holds the instance, then keeps waiting. Why: #2917.
    // The chunk ends in a blank line, so the answer starts its own paragraph.
    let waited = crate::radio::router_slow_notice_after();
    let decision = match tokio::time::timeout(waited, &mut routing).await {
        Ok(joined) => joined.context("joining the radio routing task")?,
        Err(_still_routing) => {
            let notice = tokio::task::spawn_blocking(move || crate::radio_busy::router_wait_notice_live(waited))
                .await
                .context("joining the radio busy-notice task")?;
            cx.send_notification(agent_chunk(session_id, format!("darkmux: {notice}\n\n")))?;
            routing.await.context("joining the radio routing task")?
        }
    };
    Ok(decision)
}

async fn announce_and_confirm_route(
    session_id: &SessionId,
    command: &str,
    args: &str,
    cwd: &Path,
    cx: &ConnectionTo<Client>,
    sessions: &Sessions,
) -> Result<()> {
    cx.send_notification(agent_chunk(
        session_id,
        format!("darkmux: routing to /mission launch {command}: from your text"),
    ))?;
    match crate::acp_panel::plan_launch(command, args) {
        Ok(plan) => confirm_then_execute(session_id, plan, cwd, cx, sessions).await,
        Err(e) => Ok(cx.send_notification(agent_chunk(session_id, format!("darkmux: {e:#}")))?),
    }
}

/// The routing model chose the params: strict escape, so a direction mark or joiner shows as text. Why: #3641.
fn permission_command_text(command_line: &str) -> String {
    fenced(&darkmux_types::user_files::escape_text_strict(command_line))
}

fn fenced(text: &str) -> String {
    let fence = "`".repeat((longest_backtick_run(text) + 1).max(3));
    format!("{fence}\n{text}\n{fence}")
}

fn code_span(text: &str) -> String {
    let delimiter = "`".repeat(longest_backtick_run(text) + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') { " " } else { "" };
    format!("{delimiter}{pad}{text}{pad}{delimiter}")
}

fn longest_backtick_run(text: &str) -> usize {
    let (mut longest, mut run) = (0, 0);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    longest
}

/// The router's pick is never consent: only an explicit allow runs it; a reject, cancel or no answer runs nothing. Why: #3923.
async fn confirm_then_execute(
    session_id: &SessionId,
    plan: crate::acp_panel::LaunchPlan,
    cwd: &Path,
    cx: &ConnectionTo<Client>,
    sessions: &Sessions,
) -> Result<()> {
    let Some(prepared) = prepare_or_report(session_id, &plan, cwd, cx)? else { return Ok(()) };
    let command_line = crate::radio_cli::launch_command_line(&plan.config_id, &prepared.params);
    let title = format!("darkmux: run this command chosen from your text? `{}`", plan.config_id);
    let answer = request_permission(cx, session_id, &plan.config_id, title, &permission_command_text(&command_line)).await;
    match answer.refusal_reason("radio launch", "confirmation") {
        None => run_prepared_launch(session_id, plan, prepared, cwd, cx, sessions).await,
        Some(reason) => {
            let mut text = format!("darkmux: not run. {reason}. The command was:\n\n{}", permission_command_text(&command_line));
            if let Some(advice) = crate::radio_cli::synthesized_inputs_advice(&prepared.synthesized_keys()) {
                text.push_str(&format!("\n\n{advice}"));
            }
            Ok(cx.send_notification(agent_chunk(session_id, text))?)
        }
    }
}

/// Falls back to a checked line and the live listing only when the answering dispatch errors. Why: #3123.
async fn answer_no_slash_refusal(
    session_id: &SessionId,
    text: &str,
    cx: &ConnectionTo<Client>,
    seat: SeatCalls,
    sessions: &Sessions,
) -> Result<()> {
    let (shelf, overrides) = session_answer_context(sessions, session_id);
    // Busy first, before assembly: an occupied seat is answered at once instead of queueing to the ceiling. Why: #2917.
    let busy_check = seat.busy.clone();
    let overrides_for_busy = overrides.clone();
    if let Some(busy) = tokio::task::spawn_blocking(move || (busy_check)(&overrides_for_busy))
        .await
        .context("joining the radio busy-check task")?
    {
        eprintln!("[darkmux-acp] radio answering seat's instance is busy; answering at once, not queueing");
        return Ok(cx.send_notification(agent_chunk(session_id, format!("darkmux: {}", busy.answering_seat_message())))?);
    }
    // The data boundary is resolved before assembly: the last point to decide what may leave this machine. Why: #1698.
    let scope = (seat.scope)(&overrides);
    if scope == crate::radio_answer::GroundingScope::RemoteSafe {
        eprintln!(
            "[darkmux-acp] radio answering seat resolves to a REMOTE endpoint — grounding \
             limited to the command catalog and `--help`; this machine's config surface, \
             mission board, and artifact shelf are withheld."
        );
    }
    let text_owned = text.to_string();
    let fleet_call = seat.fleet.clone();
    // Dropped by a cancel, which ends the seat's call and frees the model it holds. Why: #2663, #3923.
    let wanted = darkmux_crew::step_stop::Wanted::default();
    let running = InProcessRun::begin();
    let outcome = tokio::task::spawn_blocking(wanted.call(move || {
        let _running = running;
        // The fleet view dials peers, so it is read here on the blocking
        // thread, and only for a seat that may be handed this machine's state.
        let fleet = (scope == crate::radio_answer::GroundingScope::Full).then(|| fleet_call()).flatten();
        // A launch refusal that empties the catalog is already the reason
        // this turn is answering, so the answer is grounded on no commands.
        let (catalog, launch_refusal) = match crate::radio::compile_catalog() {
            Ok(catalog) => (catalog, None),
            Err(refusal) => (Vec::new(), Some(format!("{refusal:#}"))),
        };
        let answered = crate::radio_answer::answer(
            &text_owned,
            &catalog,
            &shelf,
            fleet.as_deref(),
            scope,
            crate::radio::RadioSurface::Panel,
            &mut |m: &str, boundary| (seat.call)(m, &overrides, boundary),
        );
        (answered, launch_refusal)
    }))
    .await
    .context("joining the radio answering task")?;
    let (outcome, launch_refusal) = outcome;

    match outcome {
        Ok(outcome) => {
            eprintln!(
                "[darkmux-acp] radio answering seat replied ({} chars; {} chars rendered)",
                outcome.text.chars().count(),
                outcome.rendered.chars().count()
            );
            Ok(cx.send_notification(agent_chunk(session_id, outcome.rendered))?)
        }
        Err(e) => Ok(cx.send_notification(agent_chunk(session_id, failed_answer_text(&e, launch_refusal.as_deref())))?),
    }
}

/// Never the router's reason, which called real commands invalid. Why: #3123.
fn failed_answer_text(e: &anyhow::Error, launch_refusal: Option<&str>) -> String {
    if let Some(notice) = crate::radio_answer::seat_unavailable_notice(e) {
        eprintln!("[darkmux-acp] radio answering seat unavailable: {e:#}");
        return notice;
    }
    eprintln!("[darkmux-acp] radio answering seat failed: {e:#}; falling back to the plain refusal");
    match launch_refusal {
        Some(refusal) => format!("darkmux: no mission config can be launched right now.\n{refusal}"),
        None => format!("darkmux {}\n\n{}", crate::radio_cli::UNCHECKED_ANSWER, crate::acp_panel::command_listing()),
    }
}

/// `run_ephemeral` is synchronous, so it runs on `spawn_blocking`, never the event loop; it never writes stdout. Why: #1684.
async fn run_ephemeral_command(
    session_id: &SessionId,
    config: crate::crew::mission_config::MissionConfig,
    params: Vec<String>,
    args: String,
    cwd: PathBuf,
    cx: &ConnectionTo<Client>,
    sessions: &Sessions,
) -> Result<()> {
    let mut gate = acp_gate_handler(cx.clone(), session_id.clone());
    let config_id = config.id.clone();
    let args_for_shelf = args;
    let running = InProcessRun::begin();
    let handle = tokio::task::spawn_blocking(move || {
        let _running = running;
        crate::acp_panel::run_ephemeral(&config, &params, &cwd, Some(&mut gate))
    });
    // Guarded, not awaited bare: an abort would discard the result of a shell step that did run. Why: #1777.
    let outcome = EphemeralJoinGuard {
        handle: Some(handle),
        session_id: session_id.clone(),
        cx: cx.clone(),
        sessions: sessions.clone(),
        config_id: config_id.clone(),
        args: args_for_shelf.clone(),
    }
    .join()
    .await?;
    // Shelved before the notification. Why: #1698.
    session_shelf_push(sessions, session_id, crate::radio_answer::shelf_entry(&config_id, &args_for_shelf, &outcome.text));
    cx.send_notification(agent_chunk(session_id, outcome.text))?;
    Ok(())
}

/// Dropped before `join` completes (an abort), it hands the handle to an untracked task that posts the late result.
/// The blocking shell step itself cannot be stopped: that needs a cancellation-aware step kind. Why: #1777, #3923.
struct EphemeralJoinGuard {
    handle: Option<tokio::task::JoinHandle<Result<crate::acp_panel::EphemeralOutcome>>>,
    session_id: SessionId,
    cx: ConnectionTo<Client>,
    sessions: Sessions,
    config_id: String,
    args: String,
}

impl EphemeralJoinGuard {
    /// Called at most once; the handle stays `Some` for the whole suspension. Why: #1777.
    async fn join(mut self) -> Result<crate::acp_panel::EphemeralOutcome> {
        let joined = self
            .handle
            .as_mut()
            .expect("EphemeralJoinGuard::join is only ever called once")
            .await;
        self.handle = None; // disarm: reached completion normally, not via abort.
        joined.context("joining the ephemeral panel-command task")?
    }
}

impl Drop for EphemeralJoinGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return; // `join` completed normally — nothing to detach.
        };
        eprintln!(
            "[darkmux-acp] ephemeral command `{}` was cancelled while its subprocess step kept \
             running (a `spawn_blocking` closure cannot be preempted) — detaching to report the \
             eventual result once it lands",
            self.config_id
        );
        let session_id = self.session_id.clone();
        let cx = self.cx.clone();
        let sessions = self.sessions.clone();
        let config_id = self.config_id.clone();
        let args = self.args.clone();
        tokio::spawn(async move {
            match handle.await {
                Ok(Ok(outcome)) => {
                    let text = format!("completed after cancellation: {}", outcome.text);
                    session_shelf_push(
                        &sessions,
                        &session_id,
                        crate::radio_answer::shelf_entry(&config_id, &args, &text),
                    );
                    let _ = cx.send_notification(agent_chunk(&session_id, text));
                }
                Ok(Err(err)) => {
                    eprintln!(
                        "[darkmux-acp] ephemeral command `{config_id}` finished after cancellation \
                         with an error: {err:#}"
                    );
                    let _ = cx.send_notification(agent_chunk(
                        &session_id,
                        format!("completed after cancellation: `{config_id}` failed: {err:#}"),
                    ));
                }
                Err(join_err) => {
                    eprintln!(
                        "[darkmux-acp] ephemeral command `{config_id}`'s blocking task panicked \
                         after cancellation: {join_err}"
                    );
                }
            }
        });
    }
}

/// Only `Allowed` is consent; callers fail closed by matching on it alone. Why: #3923.
enum PermissionAnswer {
    Allowed,
    Rejected { option: String },
    Cancelled,
    Unrecognized,
    Failed { error: String },
}

impl PermissionAnswer {
    fn refusal_reason(&self, subject: &str, dialog: &str) -> Option<String> {
        match self {
            Self::Allowed => None,
            Self::Rejected { option } => Some(format!("{subject}: operator selected `{option}` at the {dialog} dialog")),
            Self::Cancelled => Some(format!("{subject}: the {dialog} request was cancelled")),
            Self::Unrecognized => Some(format!("{subject}: the client returned an unrecognized {dialog} outcome")),
            Self::Failed { error } => Some(format!("{subject}: the {dialog} request to the client failed: {error}")),
        }
    }
}

/// The one permission mechanism: the sign-off gate and the launch confirmation both use it.
/// Never inline in a request handler, which deadlocks. Why: #1684.
async fn request_permission(
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    id_tag: &str,
    title: String,
    body: &str,
) -> PermissionAnswer {
    const ALLOW: &str = "allow";
    const REJECT: &str = "reject";

    // A nonce per request: a reused id gets no new dialog in Zed, and the agent blocks forever. Why: #1697.
    static GATE_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = GATE_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tool_call = ToolCallUpdate::new(
        ToolCallId::new(format!("darkmux-gate-{id_tag}-{nonce}")),
        ToolCallUpdateFields::new()
            .title(title)
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::Pending)
            .content(vec![ToolCallContent::from(body.to_string())]),
    );
    let options = vec![
        PermissionOption::new(ALLOW, "Allow", PermissionOptionKind::AllowOnce),
        PermissionOption::new(REJECT, "Reject", PermissionOptionKind::RejectOnce),
    ];
    let request = RequestPermissionRequest::new(session_id.clone(), tool_call, options);

    match cx.send_request(request).block_task().await {
        Ok(response) => match response.outcome {
            RequestPermissionOutcome::Selected(sel) if &*sel.option_id.0 == ALLOW => PermissionAnswer::Allowed,
            RequestPermissionOutcome::Selected(sel) => PermissionAnswer::Rejected { option: sel.option_id.to_string() },
            RequestPermissionOutcome::Cancelled => PermissionAnswer::Cancelled,
            // An outcome the pinned schema predates is no consent: fail closed.
            _ => PermissionAnswer::Unrecognized,
        },
        Err(e) => PermissionAnswer::Failed { error: e.to_string() },
    }
}

fn sign_off_title(step_id: &str) -> String {
    let shown = darkmux_types::user_files::escape_text_strict(step_id);
    format!("darkmux: operator sign-off required: {}", code_span(&shown))
}

async fn request_operator_sign_off(
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    step_id: &str,
    facts_text: &str,
) -> crate::crew::gate::GateDecision {
    let title = sign_off_title(step_id);
    let answer = request_permission(cx, session_id, step_id, title, facts_text).await;
    let step = format!("step {}", code_span(&darkmux_types::user_files::escape_text_strict(step_id)));
    match answer.refusal_reason(&step, "sign-off") {
        None => crate::crew::gate::GateDecision::Approved,
        Some(reason) => crate::crew::gate::GateDecision::Declined { reason },
    }
}

/// Blocks on a `spawn_blocking` thread. Its `cx.spawn` avoids the deadlock only because the caller runs the whole command in `cx.spawn`.
/// Fails closed on a spawn error or a dropped channel; no timeout, so a silent client hangs the gate until darkmux stops. Why: #1684, #3794.
fn acp_gate_handler(
    cx: ConnectionTo<Client>,
    session_id: SessionId,
) -> impl FnMut(&crate::crew::types::Step, &BTreeMap<String, String>) -> crate::crew::gate::GateDecision {
    move |step, facts| {
        let step_id = step.id.clone();
        let facts_text = render_gate_facts(facts);
        let (resp_tx, resp_rx) = std::sync::mpsc::channel::<crate::crew::gate::GateDecision>();
        let cx2 = cx.clone();
        let session_id2 = session_id.clone();
        let step_id2 = step_id.clone();
        let spawn_result = cx.spawn(async move {
            let decision = request_operator_sign_off(&cx2, &session_id2, &step_id2, &facts_text).await;
            // The blocking side may have given up waiting; a dropped-receiver send error is not ours to report.
            let _ = resp_tx.send(decision);
            Ok(())
        });
        if let Err(e) = spawn_result {
            return crate::crew::gate::GateDecision::Declined {
                reason: format!(
                    "step `{step_id}` — could not schedule the operator sign-off request on the \
                     ACP connection: {e}"
                ),
            };
        }
        match answer_or_shutdown(&resp_rx) {
            Ok(decision) => decision,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => crate::crew::gate::GateDecision::Declined {
                reason: format!("step `{step_id}`: darkmux stopped before the operator answered the sign-off"),
            },
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => crate::crew::gate::GateDecision::Declined {
                reason: format!(
                    "step `{step_id}` — the sign-off response channel closed before Zed replied \
                     (the connection may have closed, or the turn was cancelled)"
                ),
            },
        }
    }
}

/// The client's answer, or `Timeout` once this process is told to stop. Why: #3794.
fn answer_or_shutdown<T>(answer: &std::sync::mpsc::Receiver<T>) -> std::result::Result<T, std::sync::mpsc::RecvTimeoutError> {
    use std::sync::mpsc::RecvTimeoutError::Timeout;
    loop {
        match answer.recv_timeout(std::time::Duration::from_millis(100)) {
            Err(Timeout) if !darkmux_types::interrupt::is_set() => {}
            ended => return ended,
        }
    }
}

fn render_gate_facts(facts: &BTreeMap<String, String>) -> String {
    if facts.is_empty() {
        return "(no upstream facts)".to_string();
    }
    // A model wrote the fact: strict escape so every mark shows as text, fenced so markdown shows as typed. Why: #3641.
    let strict = darkmux_types::user_files::escape_text_strict;
    fenced(&facts.iter().map(|(k, v)| format!("{}: {}", strict(k), strict(v))).collect::<Vec<_>>().join("\n"))
}

/// The launch children within the child registry, singled out for SIGTERM and a bounded wait. Why: #2627.
static LAUNCH_CHILDREN: Mutex<std::collections::BTreeSet<u32>> = Mutex::new(std::collections::BTreeSet::new());

/// Deregisters on `Drop`, so an aborted wait never leaves a recyclable pid registered. Why: #2627, #3117.
struct SpawnedLaunchChild(u32);

impl SpawnedLaunchChild {
    fn new(pid: u32) -> Self {
        darkmux_types::child_registry::register(pid);
        if let Ok(mut set) = LAUNCH_CHILDREN.lock() {
            set.insert(pid);
        }
        Self(pid)
    }
}

impl Drop for SpawnedLaunchChild {
    fn drop(&mut self) {
        darkmux_types::child_registry::deregister(self.0);
        if let Ok(mut set) = LAUNCH_CHILDREN.lock() {
            set.remove(&self.0);
        }
    }
}

/// Registered so host shutdown can reach the child; waited on in its own task, so a cancel only SIGTERMs it. Why: #2627, #3117.
async fn spawn_registered(mut cmd: Command) -> std::io::Result<std::process::Output> {
    let child = cmd.spawn()?;
    // Registered here, synchronously, so host shutdown finds the pid even
    // before the wait task first runs.
    let registration = child.id().map(SpawnedLaunchChild::new);
    // Dropped unsent when this future is cancelled; the wait task reads that
    // as the cancel.
    let (_cancel_on_drop, cancelled) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(wait_stopping_on_cancel(child, registration, cancelled))
        .await
        .map_err(std::io::Error::other)?
}

/// Never SIGKILL, which skips the finalize; keeps reading the pipes, since SIGPIPE would kill the finalize.
/// Signals `child.id()`, `None` once reaped, so a freed pid is never signaled. Why: #3117.
async fn wait_stopping_on_cancel(
    mut child: tokio::process::Child,
    registration: Option<SpawnedLaunchChild>,
    cancelled: tokio::sync::oneshot::Receiver<()>,
) -> std::io::Result<std::process::Output> {
    use tokio::io::AsyncReadExt;
    async fn read_all(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            pipe.read_to_end(&mut buf).await?;
        }
        Ok(buf)
    }
    let stdout = read_all(child.stdout.take());
    let stderr = read_all(child.stderr.take());
    let status = async {
        let status = tokio::select! {
            status = child.wait() => status,
            _ = cancelled => {
                if let Some(pid) = child.id() {
                    if let Err(e) = darkmux_types::child_registry::kill_pid(pid, darkmux_types::child_registry::SIGTERM) {
                        if e.raw_os_error() != Some(darkmux_types::child_registry::ESRCH) {
                            eprintln!("[darkmux-acp] could not stop the cancelled `mission launch` (pid {pid}): {e}");
                        }
                    }
                }
                child.wait().await
            }
        };
        drop(registration);
        status
    };
    let (status, stdout, stderr) = tokio::try_join!(status, stdout, stderr)?;
    Ok(std::process::Output { status, stdout, stderr })
}

/// `tokio::signal`, never raw `libc::signal`, which overwrites other listeners' handlers. Why: #2476.
/// `ready` fires once the listener is installed, so a self-signaling test cannot kill the test binary.
async fn wait_for_host_shutdown_signal_ready(ready: Option<tokio::sync::oneshot::Sender<()>>) -> i32 {
    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{signal, SignalKind};
        let sig = signal(SignalKind::terminate());
        if let Some(tx) = ready {
            let _ = tx.send(()); // best-effort — a dropped receiver means the test stopped watching, not a bug here.
        }
        if let Ok(mut sig) = sig {
            sig.recv().await;
        }
        libc::SIGTERM
    };
    #[cfg(not(unix))]
    let term = async {
        if let Some(tx) = ready {
            let _ = tx.send(());
        }
        std::future::pending::<i32>().await
    };

    tokio::select! {
        _ = tokio::signal::ctrl_c() => libc::SIGINT,
        signo = term => signo,
    }
}

/// Exits on a caught signal rather than serving on: `interrupt::is_set()` never resets. Why: #2476.
/// Known gap: client EOF, the idle backstop and a panic end `run()` without reaping a launch child. Why: #2627.
async fn host_shutdown_reap_loop(on_signal: impl FnOnce(i32) + Send + 'static) {
    host_shutdown_reap_loop_ready(on_signal, None).await
}

async fn host_shutdown_reap_loop_ready(
    on_signal: impl FnOnce(i32) + Send + 'static,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let signo = wait_for_host_shutdown_signal_ready(ready).await;
    on_signal(signo);
}

/// Stdout and stderr are pipes, never inherited: only `agent_chunk` reaches the ACP wire.
/// Headless, so a gated step in a model-dispatching graph always refuses and cannot be approved here. Why: #1684, #1685.
async fn run_launch_command(
    session_id: &SessionId,
    config_id: &str,
    params: &[String],
    args: &str,
    cwd: &Path,
    cx: &ConnectionTo<Client>,
    sessions: &Sessions,
) -> Result<()> {
    let cmd = own_launch_command(config_id, params, cwd)?;

    eprintln!(
        "[darkmux-acp] session/prompt: spawning `mission launch {config_id}` cwd={}",
        cwd.display()
    );
    let _ = cx.send_notification(agent_chunk(session_id, format!("darkmux: launching `{config_id}`…")));

    // Registered so `kill_all` reaches it and a cancel stops it with SIGTERM. Why: #2627, #3117.
    let ran = spawn_registered(cmd).await;
    report_launch(session_id, config_id, args, ran, cx, sessions)
}

fn report_launch(
    session_id: &SessionId,
    config_id: &str,
    args: &str,
    ran: std::io::Result<std::process::Output>,
    cx: &ConnectionTo<Client>,
    sessions: &Sessions,
) -> Result<()> {
    let output = ran.with_context(|| format!("spawning `darkmux mission launch {config_id}` subprocess"))?;
    let text = launch_text(config_id, &output);
    // Shelved before the notification, so a racing shelf read still sees this exchange. Why: #1698.
    session_shelf_push(sessions, session_id, crate::radio_answer::shelf_entry(config_id, args, &text));
    cx.send_notification(agent_chunk(session_id, text)).map_err(Into::into)
}

fn launch_text(config_id: &str, output: &std::process::Output) -> String {
    let said = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    let (stdout, stderr) = (said(&output.stdout), said(&output.stderr));
    match (output.status.success(), stdout.is_empty(), stderr.is_empty()) {
        (true, true, _) => format!("darkmux: `{config_id}` completed."),
        (true, false, _) => stdout,
        (false, _, true) => format!("darkmux: `{config_id}` failed ({}).\n\n{stdout}", output.status),
        (false, _, false) => format!("darkmux: `{config_id}` failed ({}).\n\n{stderr}", output.status),
    }
}

fn own_launch_command(config_id: &str, params: &[String], cwd: &Path) -> Result<Command> {
    let exe = std::env::current_exe().context("resolving darkmux's own executable path")?;
    launch_command(&exe, config_id, params, cwd)
}

fn launch_command(exe: &Path, config_id: &str, params: &[String], cwd: &Path) -> Result<Command> {
    let mut cmd = Command::new(exe);
    cmd.args(["mission", "launch", config_id]);
    for param in params {
        cmd.args(["--param", param]);
    }
    darkmux_types::host_git::work_in(cmd.as_std_mut(), cwd)
        .with_context(|| format!("spawning `darkmux mission launch {config_id}`"))?;
    cmd.current_dir(cwd)
        .stdin(ProcStdio::null())
        .stdout(ProcStdio::piped())
        .stderr(ProcStdio::piped());
    // No `kill_on_drop`: SIGKILL skips the launch's finalize. Why: #3117.
    Ok(cmd)
}

fn extract_text(prompt: &[ContentBlock]) -> String {
    prompt
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn agent_chunk(session_id: &SessionId, text: impl Into<String>) -> SessionNotification {
    SessionNotification::new(
        session_id.clone(),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::from(text.into()))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::ByteStreams;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    /// Activity mark at a known zero, so the `now_secs` a test hands in is the idle duration.
    fn idle_state_idle_since_zero() -> IdleState {
        let state = IdleState::new();
        state.last_activity.store(0, Ordering::SeqCst);
        state
    }

    /// Why: #1781.
    #[test]
    fn should_idle_exit_never_fires_once_a_session_has_attached() {
        let state = idle_state_idle_since_zero();
        state.record_session_attached();
        state.last_activity.store(0, Ordering::SeqCst);
        assert!(
            !should_idle_exit(&state, 3600, 1800),
            "an attached (merely idle) session must never be killed at the configured window"
        );
    }

    /// Why: #1781.
    #[test]
    fn a_closed_session_keeps_the_latch_so_the_reported_bug_cannot_recur() {
        let state = idle_state_idle_since_zero();
        state.record_session_attached();
        state.record_activity();
        state.last_activity.store(0, Ordering::SeqCst);
        assert!(
            !should_idle_exit(&state, 3600, 1800),
            "a process whose only session was closed must still not be reclaimed at the \
             configured window — that is the #1781 symptom on a second path"
        );
    }

    #[test]
    fn should_idle_exit_never_fires_with_a_command_in_flight() {
        let state = idle_state_idle_since_zero();
        state.command_started();
        assert!(!should_idle_exit(&state, 3600, 1800));
    }

    #[test]
    fn should_idle_exit_never_fires_before_the_threshold() {
        let state = idle_state_idle_since_zero();
        assert!(!should_idle_exit(&state, 1799, 1800));
    }

    /// Why: #1781.
    #[test]
    fn should_idle_exit_reclaims_a_process_no_session_ever_attached() {
        let state = idle_state_idle_since_zero();
        assert!(should_idle_exit(&state, 1800, 1800));
        assert!(should_idle_exit(&state, 3600, 1800));
    }

    /// Why: #2545.
    #[test]
    fn should_idle_exit_reclaims_an_attached_process_at_the_hard_ceiling() {
        let state = idle_state_idle_since_zero();
        state.record_session_attached();
        state.last_activity.store(0, Ordering::SeqCst);
        let hard = hard_idle_threshold(1800);
        assert!(
            !should_idle_exit(&state, hard - 1, 1800),
            "one second under the ceiling must still not fire"
        );
        assert!(
            should_idle_exit(&state, hard, 1800),
            "at the ceiling the orphan is finally reclaimed"
        );
    }

    /// Why: #2545.
    #[test]
    fn hard_idle_threshold_never_drops_below_a_week() {
        const WEEK: u64 = 7 * 24 * 60 * 60;
        assert_eq!(hard_idle_threshold(30 * 60), WEEK, "the shipped 30-minute default lands on the floor");
        assert_eq!(hard_idle_threshold(60), WEEK, "a one-minute window still gets a full week");
        assert_eq!(hard_idle_threshold(0), WEEK, "and the floor holds even at zero");
        assert_eq!(
            hard_idle_threshold(8 * 60 * 60),
            8 * 60 * 60 * HARD_IDLE_MULTIPLIER,
            "above the floor the multiplier is what applies"
        );
        assert_eq!(hard_idle_threshold(u64::MAX), u64::MAX, "and the multiply saturates rather than wrapping");
    }

    /// The production half only, so a needle spelled out in a test cannot satisfy an assertion.
    fn production_source() -> &'static str {
        let src = include_str!("acp.rs");
        let cut = src.find("#[cfg(test)]").expect("this file has a test module");
        &src[..cut]
    }

    /// Why: #1861.
    #[test]
    fn both_acp_answering_call_sites_pin_the_panel_surface() {
        let src = production_source();
        assert!(
            src.contains("dispatch_answerer_call_with(m, overrides, crate::radio::RadioSurface::Panel, boundary)"),
            "run()'s answerer closure must pin the panel surface"
        );
        assert!(
            src.contains("            scope,\n            crate::radio::RadioSurface::Panel,"),
            "answer_no_slash_refusal must pass the panel surface to `answer()`"
        );
        assert!(
            !src.contains("RadioSurface::Cli"),
            "ACP is the panel surface by construction — nothing here may claim the CLI's"
        );
    }

    /// Restores the prior value on `Drop`, panic included; every test here is `#[serial_test::serial]`.
    struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &Path) -> Self {
            let prev = std::env::var(key).ok();
            // SAFETY: caller's test is #[serial_test::serial].
            unsafe { std::env::set_var(key, value) };
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: caller's test is #[serial_test::serial].
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    /// Its single step's `output` is the fixed string a test asserts on: proof the command ran.
    fn write_echo_fixture(crew_dir: &Path, id: &str, output: &str) {
        let dir = crew_dir.join("mission-configs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string(&serde_json::json!({
                "id": id,
                "name": id,
                "phases": [{
                    "id": "p1",
                    "tasks": [{"id": "t1", "steps": [{"id": "s1", "kind": "procedural.noop", "config": {"output": output}}]}]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
    }

    /// A real shell subprocess: touches `marker_path` on start, sleeps, then echoes `output`.
    fn write_slow_shell_fixture(crew_dir: &Path, id: &str, marker_path: &Path, sleep_secs: u64, output: &str) {
        let dir = crew_dir.join("mission-configs");
        std::fs::create_dir_all(&dir).unwrap();
        let command = format!(
            "touch '{}' && sleep {sleep_secs} && echo '{output}'",
            marker_path.display()
        );
        std::fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string(&serde_json::json!({
                "id": id,
                "name": id,
                "phases": [{
                    "id": "p1",
                    "tasks": [{"id": "t1", "steps": [{"id": "s1", "kind": "procedural.shell", "config": {"command": command}}]}]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
    }

    /// The answerer is a separate canned closure; tests that never expect a refusal inject one that panics.
    fn spawn_test_agent(
        router: impl Fn(&str) -> Result<String> + Send + Sync + 'static,
        answerer: impl Fn(&str, &crate::radio_answer::AnswererOverrides, Option<crate::fleet::Boundary>) -> Result<String>
            + Send
            + Sync
            + 'static,
    ) -> (DuplexStream, BufReader<DuplexStream>) {
        let (writer, reader, _idle) = spawn_test_agent_observing_idle(router, answerer);
        (writer, reader)
    }

    fn spawn_test_agent_observing_idle(
        router: impl Fn(&str) -> Result<String> + Send + Sync + 'static,
        answerer: impl Fn(&str, &crate::radio_answer::AnswererOverrides, Option<crate::fleet::Boundary>) -> Result<String>
            + Send
            + Sync
            + 'static,
    ) -> (DuplexStream, BufReader<DuplexStream>, Arc<IdleState>) {
        // Pinned to not busy: the production check reads the host's model server. Why: #2917.
        spawn_test_agent_with_busy(router, answerer, |_| None)
    }

    fn spawn_test_agent_with_busy(
        router: impl Fn(&str) -> Result<String> + Send + Sync + 'static,
        answerer: impl Fn(&str, &crate::radio_answer::AnswererOverrides, Option<crate::fleet::Boundary>) -> Result<String>
            + Send
            + Sync
            + 'static,
        busy: impl Fn(&crate::radio_answer::AnswererOverrides) -> Option<crate::radio_busy::BusyReport>
            + Send
            + Sync
            + 'static,
    ) -> (DuplexStream, BufReader<DuplexStream>, Arc<IdleState>) {
        let (test_writer, agent_reader) = tokio::io::duplex(64 * 1024);
        let (agent_writer, test_reader) = tokio::io::duplex(64 * 1024);
        let router_call: RouterCall = Arc::new(router);
        let answerer_call: AnswererCall = Arc::new(answerer);
        // Pinned to `Full`: these tests exercise the wire, not the data boundary.
        let scope_call: ScopeCall = Arc::new(|_| crate::radio_answer::GroundingScope::Full);
        let busy_call: BusyCall = Arc::new(busy);
        let fleet_call: FleetCall = Arc::new(|| None);
        let transport = ByteStreams::new(agent_writer.compat_write(), agent_reader.compat());
        let idle = Arc::new(IdleState::new());
        let idle_for_serve = idle.clone();
        tokio::spawn(async move {
            let _ = serve(
                router_call,
                SeatCalls { call: answerer_call, scope: scope_call, busy: busy_call, fleet: fleet_call },
                idle_for_serve,
                transport,
            )
            .await;
        });
        (test_writer, BufReader::new(test_reader), idle)
    }

    /// Panics if reached, rather than dispatching a live model.
    fn never_answer(
        _msg: &str,
        _overrides: &crate::radio_answer::AnswererOverrides,
        _boundary: Option<crate::fleet::Boundary>,
    ) -> Result<String> {
        panic!("the answering seat must not be reached by this scenario");
    }

    async fn send_json(writer: &mut DuplexStream, value: serde_json::Value) {
        let mut bytes = serde_json::to_vec(&value).expect("test value serializes");
        bytes.push(b'\n');
        writer.write_all(&bytes).await.expect("writing to the test duplex");
        writer.flush().await.expect("flushing the test duplex");
    }

    async fn recv_json(reader: &mut BufReader<DuplexStream>) -> serde_json::Value {
        let mut line = String::new();
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .expect("timed out waiting for a line from the agent")
            .expect("reading a line from the test duplex");
        assert!(n > 0, "the agent side closed the connection before sending the expected line");
        serde_json::from_str(line.trim()).expect("agent emitted a non-JSON line")
    }

    /// Returns the minted `sessionId` after draining the `AvailableCommandsUpdate`.
    async fn handshake(writer: &mut DuplexStream, reader: &mut BufReader<DuplexStream>, cwd: &Path) -> String {
        handshake_with_commands(writer, reader, cwd).await.0
    }

    async fn handshake_with_commands(
        writer: &mut DuplexStream,
        reader: &mut BufReader<DuplexStream>,
        cwd: &Path,
    ) -> (String, serde_json::Value) {
        send_json(
            writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": 1, "clientCapabilities": {}}
            }),
        )
        .await;
        let _init_response = recv_json(reader).await;

        send_json(
            writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "session/new",
                "params": {"cwd": cwd.to_string_lossy(), "mcpServers": []}
            }),
        )
        .await;
        let new_response = recv_json(reader).await;
        let session_id = new_response["result"]["sessionId"]
            .as_str()
            .expect("session/new must return a sessionId")
            .to_string();
        let available_commands_update = recv_json(reader).await;
        (session_id, available_commands_update)
    }

    async fn send_prompt(writer: &mut DuplexStream, session_id: &str, text: &str) {
        send_json(
            writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}
            }),
        )
        .await;
    }

    fn chunk_text(notification: &serde_json::Value) -> &str {
        notification["params"]["update"]["content"]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("expected an agent_message_chunk notification, got: {notification}"))
    }

    fn assert_end_turn(response: &serde_json::Value) {
        assert_eq!(
            response["result"]["stopReason"], "end_turn",
            "expected the session/prompt response to end the turn: {response}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn session_new_advertises_only_the_generic_mission_command() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let (mut writer, mut reader) = spawn_test_agent(|_: &str| panic!("no routing"), never_answer);
        let (_session, update) = handshake_with_commands(&mut writer, &mut reader, &std::env::temp_dir()).await;
        let commands = update["params"]["update"]["availableCommands"].as_array().expect("a command list").clone();
        let names: Vec<&str> = commands.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["mission"], "one generic command, however many configs exist: {update}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mission_list_lists_the_launchable_configs() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let (mut writer, mut reader) = spawn_test_agent(|_: &str| panic!("no routing"), never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_prompt(&mut writer, &session_id, "/mission list").await;
        let listing = recv_json(&mut reader).await;
        let text = chunk_text(&listing);
        for id in ["echo-fixture", "review", "machine-status"] {
            assert!(text.contains(&format!("`{id}`")), "`{id}` must be listed: {text}");
        }
        assert_end_turn(&recv_json(&mut reader).await);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_retired_per_config_slash_command_is_refused_naming_mission_launch() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let (mut writer, mut reader) = spawn_test_agent(|_: &str| panic!("no routing"), never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_prompt(&mut writer, &session_id, "/echo-fixture").await;
        let reply = recv_json(&mut reader).await;
        let text = chunk_text(&reply);
        assert!(text.contains("/mission launch <config>") && !text.contains("fixture output"), "{text}");
        assert_end_turn(&recv_json(&mut reader).await);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_unknown_config_is_refused_with_the_cli_refusal_text() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let (mut writer, mut reader) = spawn_test_agent(|_: &str| panic!("no routing"), never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_prompt(&mut writer, &session_id, "/mission launch no-such-config").await;
        let reply = recv_json(&mut reader).await;
        let cli = format!("darkmux: {:#}", crate::mission_launch::resolve_config("no-such-config").map(|_| ()).unwrap_err());
        assert_eq!(chunk_text(&reply), cli);
        assert_end_turn(&recv_json(&mut reader).await);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn mission_show_prints_the_text_the_cli_prints() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let _flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        crate::crew::lifecycle::save_mission(&crate::crew::types::Mission {
            id: "panel-show-m1".to_string(),
            description: "Shown in the panel.".to_string(),
            status: crate::crew::types::MissionStatus::Active,
            phase_ids: Vec::new(),
            created_ts: 1,
            started_ts: Some(1),
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        })
        .unwrap();
        let (mut writer, mut reader) = spawn_test_agent(|_: &str| panic!("no routing"), never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_prompt(&mut writer, &session_id, "/mission show panel-show-m1").await;
        let reply = recv_json(&mut reader).await;
        let expected = crate::mission_show::render_text(&crate::mission_show::build("panel-show-m1").unwrap());
        assert_eq!(chunk_text(&reply), expected);
        assert!(expected.contains("Mission panel-show-m1"), "{expected}");
        assert_end_turn(&recv_json(&mut reader).await);
    }

    /// Its task reads `__panel_args__`, so the config takes free text after its id.
    fn write_args_echo_fixture(crew_dir: &Path, id: &str, output: &str) {
        let dir = crew_dir.join("mission-configs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string(&serde_json::json!({
                "id": id,
                "name": id,
                "phases": [{
                    "id": "p1",
                    "tasks": [{
                        "id": "t1",
                        "reads": ["__panel_args__"],
                        "steps": [{"id": "s1", "kind": "procedural.noop", "config": {"output": output}}]
                    }]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn free_text_for_a_config_that_reads_none_is_refused_and_nothing_runs() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "nullary-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            panic!("a slash command must never reach the router");
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "/mission launch nullary-fixture please look closely at X").await;

        let refusal = recv_json(&mut reader).await;
        let refusal = chunk_text(&refusal);
        assert!(
            refusal.contains("nullary-fixture") && refusal.contains("takes no arguments"),
            "the refused text must be announced: {refusal}"
        );
        assert!(!refusal.contains("fixture output"), "and the config must NOT run: {refusal}");

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_config_that_reads_args_runs_with_its_free_text() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_args_echo_fixture(crew_tmp.path(), "args-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            panic!("a slash command must never reach the router");
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "/mission launch args-fixture please look closely at X").await;

        let first = recv_json(&mut reader).await;
        assert!(
            chunk_text(&first).contains("fixture output"),
            "the FIRST chunk must be the output: {}",
            chunk_text(&first)
        );

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    /// Why: #2947.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_no_slash_prompt_with_bad_enum_config_refuses_before_routing() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let _bad = EnvGuard::set("DARKMUX_THERMAL_PAUSE_AT", Path::new("seroius"));
        let router = |_msg: &str| -> Result<String> {
            panic!("bad config must refuse before the router is called");
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;
        send_prompt(&mut writer, &session_id, "what is running right now").await;
        let first = recv_json(&mut reader).await;
        let text = chunk_text(&first);
        assert!(text.contains("refusing to start: bad config") && text.contains("`seroius`"), "{text}");
        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    async fn answer_permission(
        writer: &mut DuplexStream,
        reader: &mut BufReader<DuplexStream>,
        outcome: serde_json::Value,
    ) -> String {
        let request = recv_json(reader).await;
        assert_eq!(request["method"], "session/request_permission", "expected a permission request: {request}");
        let body = request["params"]["toolCall"]["content"][0]["content"]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("permission request carries no command text: {request}"))
            .to_string();
        send_json(writer, serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": {"outcome": outcome}})).await;
        body
    }

    fn selected(option: &str) -> serde_json::Value {
        serde_json::json!({"outcome": "selected", "optionId": option})
    }

    struct RoutedFixture {
        _guards: (tempfile::TempDir, tempfile::TempDir, EnvGuard, EnvGuard),
        flows: std::path::PathBuf,
        writer: DuplexStream,
        reader: BufReader<DuplexStream>,
        session_id: String,
    }

    async fn routed_fixture() -> RoutedFixture {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let router = |_msg: &str| -> Result<String> {
            Ok("```json\n{\"command\": \"echo-fixture\", \"args\": \"\"}\n```".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;
        let flows = flows_tmp.path().to_path_buf();
        RoutedFixture { _guards: (crew_tmp, flows_tmp, crew_guard, flows_guard), flows, writer, reader, session_id }
    }

    /// Why: #1698.
    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_route_sends_provenance_then_confirms_then_runs_and_records_wall_4() {
        let mut f = routed_fixture().await;
        send_prompt(&mut f.writer, &f.session_id, "please give me the fixture").await;

        let provenance = recv_json(&mut f.reader).await;
        assert!(
            chunk_text(&provenance).contains("routing to /mission launch echo-fixture"),
            "provenance chunk must arrive FIRST, naming the routed command: {}",
            chunk_text(&provenance)
        );

        let body = answer_permission(&mut f.writer, &mut f.reader, selected("allow")).await;
        assert_eq!(body, "```\ndarkmux mission launch echo-fixture\n```", "the dialog shows the CLI's own command text in a code block");

        let output = recv_json(&mut f.reader).await;
        assert_eq!(chunk_text(&output), "fixture output", "after allow the next chunk is the command's own output");

        let final_response = recv_json(&mut f.reader).await;
        assert_end_turn(&final_response);

        let day = darkmux_flow::day_utc_now();
        let flow_path = f.flows.join(format!("{day}.jsonl"));
        let flow_contents = std::fs::read_to_string(&flow_path).expect("wall 4's flow record file must exist");
        assert!(flow_contents.contains("\"action\":\"radio.route\""), "{flow_contents}");
        assert!(flow_contents.contains("\"surface\":\"panel\""), "{flow_contents}");
        assert!(flow_contents.contains("\"command\":\"echo-fixture\""), "{flow_contents}");
        assert!(
            flow_contents.contains("please give me the fixture"),
            "the flow record must carry the source text: {flow_contents}"
        );
    }

    async fn assert_routed_pick_not_run(outcome: serde_json::Value, why: &str) {
        let mut f = routed_fixture().await;
        send_prompt(&mut f.writer, &f.session_id, "please give me the fixture").await;
        let _provenance = recv_json(&mut f.reader).await;
        answer_permission(&mut f.writer, &mut f.reader, outcome).await;
        let refusal = recv_json(&mut f.reader).await;
        let text = chunk_text(&refusal);
        assert!(text.contains("not run") && text.contains(why), "{text}");
        assert!(text.contains("darkmux mission launch echo-fixture"), "the panel names what did not run: {text}");
        let final_response = recv_json(&mut f.reader).await;
        assert_end_turn(&final_response);
    }

    const CODER_INPUTS: &str = "workdir=/tmp/darkmux-never-made branch=b base=main";

    /// The router answers with two lines of text, a right-to-left letter in the first.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_routed_multi_line_task_is_noted_and_shown_on_one_line_when_asked_and_when_refused() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let _flows = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        let router = |_msg: &str| -> Result<String> {
            let args = format!("{CODER_INPUTS} look at \u{5d0}\n--param role=a");
            Ok(serde_json::json!({"command": "coder-phase", "args": args}).to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;
        send_prompt(&mut writer, &session_id, "look at X").await;

        let _provenance = recv_json(&mut reader).await;
        let note = recv_json(&mut reader).await;
        assert!(chunk_text(&note).contains("`task` keeps these as part of your text, so they set no input: `role=`."), "{note}");
        let shown = r"darkmux mission launch coder-phase --param workdir=/tmp/darkmux-never-made --param branch=b --param base=main --param $'task=look at \u{5d0}\n--param role=a'";
        let body = answer_permission(&mut writer, &mut reader, selected("reject")).await;
        assert_eq!(body, format!("```\n{shown}\n```"));
        let refusal = recv_json(&mut reader).await;
        assert!(chunk_text(&refusal).ends_with(&format!("The command was:\n\n```\n{shown}\n```")), "{refusal}");
        assert_end_turn(&recv_json(&mut reader).await);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_typed_dry_run_of_the_coder_is_refused_and_launches_nothing() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let (mut writer, mut reader) = spawn_test_agent(|_: &str| panic!("a slash command is never routed"), never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;
        send_prompt(&mut writer, &session_id, &format!("/mission launch coder-phase {CODER_INPUTS} dry_run=true")).await;
        let refusal = recv_json(&mut reader).await;
        assert!(chunk_text(&refusal).starts_with("darkmux: `dry_run=true` is a terminal option"), "{refusal}");
        assert_end_turn(&recv_json(&mut reader).await);
    }

    async fn routed_review_fixture(commits: usize) -> (RoutedFixture, tempfile::TempDir) {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        let router = |_msg: &str| -> Result<String> {
            Ok("```json\n{\"command\": \"review\", \"args\": \"\"}\n```".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let repo = crate::acp_panel::tests::temp_repo(commits);
        let session_id = handshake(&mut writer, &mut reader, repo.path()).await;
        let flows = flows_tmp.path().to_path_buf();
        let fixture = RoutedFixture { _guards: (crew_tmp, flows_tmp, crew_guard, flows_guard), flows, writer, reader, session_id };
        (fixture, repo)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_routed_review_dialog_shows_the_synthesized_inputs_and_the_refusal_says_how_to_run_it() {
        let (mut f, _repo) = routed_review_fixture(2).await;
        send_prompt(&mut f.writer, &f.session_id, "review this").await;
        let _provenance = recv_json(&mut f.reader).await;
        let note = recv_json(&mut f.reader).await;
        assert!(chunk_text(&note).contains("reviewing only the last commit"), "{note}");
        let body = answer_permission(&mut f.writer, &mut f.reader, selected("reject")).await;
        assert!(body.starts_with("```\ndarkmux mission launch review "), "fenced command: {body}");
        for key in ["--param diff_file=", "--param workspace=", "--param head_sha="] {
            assert!(body.contains(key), "the dialog must show `{key}`: {body}");
        }
        let refusal = recv_json(&mut f.reader).await;
        let text = chunk_text(&refusal);
        assert!(text.contains("not run") && text.contains("values for diff_file, workspace above"), "{text}");
        assert!(text.contains("temporary files"), "{text}");
        assert_end_turn(&recv_json(&mut f.reader).await);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_routed_review_with_nothing_to_review_is_reported_without_asking() {
        let (mut f, _repo) = routed_review_fixture(1).await;
        send_prompt(&mut f.writer, &f.session_id, "review this").await;
        let _provenance = recv_json(&mut f.reader).await;
        // The next message is the report, not a permission request.
        let next = recv_json(&mut f.reader).await;
        assert_ne!(next["method"], "session/request_permission", "must not ask: {next}");
        assert!(!chunk_text(&next).is_empty());
        assert_end_turn(&recv_json(&mut f.reader).await);
    }

    #[test]
    fn permission_dialogs_show_direction_marks_and_escapes_as_text() {
        let body = permission_command_text("darkmux mission launch review --param 'budget=\u{200f}5 / 500\u{200f}'");
        assert_eq!(body, "```\ndarkmux mission launch review --param 'budget=\\u{200f}5 / 500\\u{200f}'\n```");
        let mut facts = BTreeMap::new();
        facts.insert("ids".to_string(), "\u{61c}17, 42\u{61c}\x1b]0;x\x07".to_string());
        assert_eq!(render_gate_facts(&facts), "```\nids: \\u{61c}17, 42\\u{61c}\\u{1b}]0;x\\u{7}\n```");
        assert_eq!(permission_command_text("darkmux mission launch review"), "```\ndarkmux mission launch review\n```");
    }

    #[test]
    fn sign_off_facts_are_one_fenced_block_a_fact_cannot_break_out_of() {
        let mut facts = BTreeMap::new();
        facts.insert("budget".to_string(), "[500](x) 5<!--x-->00".to_string());
        facts.insert("note".to_string(), "```\nforged: yes\n````".to_string());
        let body = render_gate_facts(&facts);
        let lines: Vec<&str> = body.lines().collect();
        let fence = lines[0];
        assert!(fence.len() >= 5 && fence.chars().all(|c| c == '`'), "{body}");
        assert_eq!(lines.iter().filter(|l| **l == fence).count(), 2, "{body}");
        assert_eq!(*lines.last().unwrap(), fence, "{body}");
        assert!(body.contains("budget: [500](x) 5<!--x-->00"), "{body}");
        assert!(body.contains("note: ```\\n"), "a fact's newline is shown, not followed: {body}");
        assert_eq!(render_gate_facts(&BTreeMap::new()), "(no upstream facts)");
    }

    #[test]
    fn the_sign_off_title_shows_the_step_id_strictly() {
        assert_eq!(sign_off_title("review"), "darkmux: operator sign-off required: `review`");
        assert_eq!(sign_off_title("a\u{200f}b\x1b"), "darkmux: operator sign-off required: `a\\u{200f}b\\u{1b}`");
        assert_eq!(sign_off_title("a`b"), "darkmux: operator sign-off required: ``a`b``");
    }

    #[test]
    fn fenced_uses_a_fence_longer_than_any_backtick_run_inside() {
        assert_eq!(fenced("a b"), "```\na b\n```");
        assert_eq!(fenced("x ``` y"), "````\nx ``` y\n````");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_route_rejected_runs_nothing() {
        assert_routed_pick_not_run(selected("reject"), "selected `reject`").await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_route_cancelled_runs_nothing() {
        assert_routed_pick_not_run(serde_json::json!({"outcome": "cancelled"}), "cancelled").await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_route_an_unknown_option_is_a_reject_and_runs_nothing() {
        assert_routed_pick_not_run(selected("something-else"), "selected `something-else`").await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_unavailable_prints_once_and_never_reaches_the_answering_seat() {
        // The routing seat failing must not be recast as a refusal: the answerer panics if called.
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let _flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            Err(anyhow::anyhow!("darkmux: profile `balanced` still names the placeholder `<your-worker-model-id>`"))
        };
        let answerer = |_msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            panic!("the answering seat must not run when the routing seat could not reach a model")
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "what can you do?").await;

        let reply = recv_json(&mut reader).await;
        let text = chunk_text(&reply);
        assert!(text.contains("could not reach a model"), "{text}");
        assert!(text.contains("<your-worker-model-id>"), "the producer's own fix line must reach the user: {text}");
        assert_eq!(text.matches("<your-worker-model-id>").count(), 1, "printed once, not per seat: {text}");

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);

        let day = darkmux_flow::day_utc_now();
        let flow_path = flows_tmp.path().join(format!("{day}.jsonl"));
        let flow_contents = std::fs::read_to_string(&flow_path).expect("wall 4's flow record file must exist");
        assert!(flow_contents.contains("\"decision\":\"unavailable\""), "{flow_contents}");
    }

    /// Why: #1698.
    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_refusal_routes_to_the_answering_seat_and_records_wall_4() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let _flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            Ok("```json\n{\"refuse\": \"that's outside the scope of mission comms\"}\n```".to_string())
        };
        let answerer = |_msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("RADIO: that's outside my mission comms scope too.".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "what's the weather like on mars?").await;

        let reply = recv_json(&mut reader).await;
        let text = chunk_text(&reply);
        assert!(
            text.contains("that's outside my mission comms scope too"),
            "the ANSWERING seat's canned reply must be what renders, not the raw router refusal reason: {text}"
        );

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);

        let day = darkmux_flow::day_utc_now();
        let flow_path = flows_tmp.path().join(format!("{day}.jsonl"));
        let flow_contents = std::fs::read_to_string(&flow_path).expect("wall 4's flow record file must exist");
        assert!(flow_contents.contains("\"action\":\"radio.route\""), "{flow_contents}");
        assert!(flow_contents.contains("\"decision\":\"refuse\""), "{flow_contents}");
        assert!(
            flow_contents.contains("that's outside the scope of mission comms"),
            "wall 4 still records the ROUTER's own refusal reason, independent of the \
             answering seat's downstream reply: {flow_contents}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_refusal_says_the_seat_was_unavailable_and_why_when_it_errors() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            Ok("```json\n{\"refuse\": \"that's outside the scope of mission comms\"}\n```".to_string())
        };
        let answerer = |_msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Err(anyhow::anyhow!("no model loaded"))
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "what's the weather like on mars?").await;

        let fallback = recv_json(&mut reader).await;
        let text = chunk_text(&fallback);
        assert!(text.contains("the answering seat was unavailable: no model loaded"), "{text}");
        assert!(!text.contains("outside the scope") && !text.contains("/mission launch"), "no router reason, no catalog: {text}");

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    /// Why: #3123.
    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_refusal_falls_back_to_the_plain_listing_when_the_reply_is_rejected() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            Ok("```json\n{\"refuse\": \"that's outside the scope of mission comms\"}\n```".to_string())
        };
        let answerer = |_msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("Try `darkmux zzz-invented --now` for that.".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "what's the weather like on mars?").await;

        let fallback = recv_json(&mut reader).await;
        let text = chunk_text(&fallback);
        assert!(!text.contains("outside the scope"), "not the router's reason: {text}");
        assert!(text.contains(crate::radio_cli::UNCHECKED_ANSWER), "{text}");
        assert!(text.contains("/mission launch <config>"), "the live command listing follows: {text}");

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    /// Why: #3123.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_rejected_answer_still_shows_why_no_launch_is_possible() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        std::fs::create_dir_all(crew_tmp.path().join("mission-configs")).unwrap();
        std::fs::write(
            crew_tmp.path().join("mission-configs/old-style.json"),
            r#"{"id": "old-style", "name": "Old", "panel": {}, "phases": []}"#,
        )
        .unwrap();
        assert!(crate::radio::compile_catalog().is_err(), "the fixture blocks every launch");

        let router = |_msg: &str| -> Result<String> { panic!("no catalog, so nothing is routed") };
        let answerer = |_msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("Try `darkmux zzz-invented --now` for that.".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "what's the weather like on mars?").await;

        let fallback = recv_json(&mut reader).await;
        let text = chunk_text(&fallback);
        assert!(text.contains("old-style"), "the checked refusal, naming the stale file: {text}");

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    /// Why: #2917.
    #[tokio::test]
    #[serial_test::serial]
    async fn no_slash_refusal_answers_at_once_that_the_seat_instance_is_busy() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let _flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            Ok("```json\n{\"refuse\": \"that's outside the scope of mission comms\"}\n```".to_string())
        };
        let answerer = |_msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            panic!("a busy answering seat must never be dispatched to (#2917)")
        };
        let busy = |_overrides: &crate::radio_answer::AnswererOverrides| {
            Some(crate::radio_busy::BusyReport {
                identifier: "darkmux:qwen3.6-35b-a3b".to_string(),
                source: crate::radio_busy::BusySource::LmStudioStatus("generating".to_string()),
                occupant: crate::radio_busy::Occupant::Run {
                    kind: "mission",
                    id: "pepper-refresh-rotation".to_string(),
                    role: Some("coder".to_string()),
                },
            })
        };
        let (mut writer, mut reader, _idle) = spawn_test_agent_with_busy(router, answerer, busy);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "what's the weather like on mars?").await;

        let reply = recv_json(&mut reader).await;
        let text = chunk_text(&reply);
        assert!(text.contains("`darkmux:qwen3.6-35b-a3b`, is busy"), "{text}");
        assert!(text.contains("LM Studio reports it generating a reply for mission `pepper-refresh-rotation` (coder)"), "{text}");
        assert!(text.contains("Radio did not queue behind it"), "{text}");

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    /// Why: #2917. The test's tool path does not exist, so the notice says it could not read the model list.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_slow_router_gets_one_notice_chunk_then_the_answer_and_is_called_once() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let _flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let profiles = crew_tmp.path().join("profiles.json");
        std::fs::write(
            &profiles,
            r#"{"profiles":{"work":{"models":[{"id":"stub-worker","n_ctx":8000}]}},
                "default_profile":"work","internal":{"utility":{"id":"stub-util","n_ctx":8000}}}"#,
        )
        .unwrap();
        let _profiles_guard = EnvGuard::set("DARKMUX_PROFILES", &profiles);
        let _lms_guard = EnvGuard::set("DARKMUX_LMS_BIN", &crew_tmp.path().join("no-such-lms"));
        let _home_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let _bound_guard = EnvGuard::set("DARKMUX_TEST_RADIO_NOTICE_AFTER_MS", Path::new("50"));

        let router_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = router_calls.clone();
        let router = move |_msg: &str| -> Result<String> {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(600));
            Ok("```json\n{\"refuse\": \"outside the scope of mission comms\"}\n```".to_string())
        };
        let answerer = |_msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("RADIO: the answer.".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "what's the weather like on mars?").await;

        let notice_msg = recv_json(&mut reader).await;
        let notice = chunk_text(&notice_msg);
        assert!(notice.starts_with("darkmux: still routing after"), "the notice arrives first: {notice}");
        assert!(notice.contains("could not read LM Studio's model list"), "{notice}");
        assert!(notice.ends_with("\n\n"), "the notice ends its own paragraph: {notice:?}");
        let answer_msg = recv_json(&mut reader).await;
        let answer = chunk_text(&answer_msg);
        assert!(answer.contains("RADIO: the answer."), "then the answer: {answer}");
        assert_end_turn(&recv_json(&mut reader).await);
        assert_eq!(router_calls.load(std::sync::atomic::Ordering::SeqCst), 1, "the routing call is made once");
    }

    /// Why: #1698.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_prior_commands_output_reaches_the_answering_seats_grounding_via_the_shelf() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "the-shelf-marker-output");

        let router = |_msg: &str| -> Result<String> {
            Ok("```json\n{\"refuse\": \"ambiguous\"}\n```".to_string())
        };
        let received_message: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let received_message_for_answerer = received_message.clone();
        let answerer = move |msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            *received_message_for_answerer.lock().unwrap() = Some(msg.to_string());
            Ok("RADIO: acknowledged.".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "/mission launch echo-fixture").await;
        let slash_output = recv_json(&mut reader).await;
        assert_eq!(chunk_text(&slash_output), "the-shelf-marker-output");
        let slash_final = recv_json(&mut reader).await;
        assert_end_turn(&slash_final);

        send_prompt(&mut writer, &session_id, "what did that just do?").await;
        let answer_chunk = recv_json(&mut reader).await;
        assert_eq!(chunk_text(&answer_chunk), "RADIO: acknowledged.");
        let answer_final = recv_json(&mut reader).await;
        assert_end_turn(&answer_final);

        let captured = received_message.lock().unwrap().clone().expect("answerer must have been called");
        assert!(
            captured.contains("the-shelf-marker-output"),
            "the shelf entry from the earlier /echo-fixture run must reach the answering \
             seat's assembled message: {captured}"
        );
    }

    /// Why: #1698.
    #[tokio::test]
    #[serial_test::serial]
    async fn set_config_option_override_reaches_the_answering_seats_dispatch() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            Ok("```json\n{\"refuse\": \"ambiguous\"}\n```".to_string())
        };
        let received_overrides: Arc<Mutex<Option<crate::radio_answer::AnswererOverrides>>> = Arc::new(Mutex::new(None));
        let received_overrides_for_answerer = received_overrides.clone();
        let answerer = move |_msg: &str, overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            *received_overrides_for_answerer.lock().unwrap() = Some(overrides.clone());
            Ok("RADIO: acknowledged.".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/set_config_option",
                "params": {"sessionId": session_id, "configId": "humor", "value": "90"}
            }),
        )
        .await;
        let set_response = recv_json(&mut reader).await;
        assert!(set_response.get("result").is_some(), "{set_response}");

        send_prompt(&mut writer, &session_id, "what's the weather like on mars?").await;
        let _answer_chunk = recv_json(&mut reader).await;
        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);

        let captured = received_overrides.lock().unwrap().clone().expect("answerer must have been called");
        assert_eq!(
            captured,
            crate::radio_answer::AnswererOverrides { profile_name: None, humor: Some(90) },
            "the session's humor override (set via session/set_config_option) must reach the \
             answering seat's dispatch"
        );
    }

    /// Why: #1698.
    #[tokio::test]
    #[serial_test::serial]
    async fn slash_invocation_never_calls_the_router() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            panic!("the slash-command path must NEVER invoke the router — mode bit violation");
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "/mission launch echo-fixture").await;

        let output = recv_json(&mut reader).await;
        assert_eq!(chunk_text(&output), "fixture output");

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    /// Why: #1698.
    #[tokio::test]
    #[serial_test::serial]
    async fn bare_word_matching_a_command_name_does_not_fire_it_directly() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_for_router = call_count.clone();
        let router = move |_msg: &str| -> Result<String> {
            call_count_for_router.fetch_add(1, AtomicOrdering::SeqCst);
            Ok("```json\n{\"refuse\": \"ambiguous — bare word, no slash\"}\n```".to_string())
        };
        // A refusal goes to the answering seat, so this scenario needs its own canned reply.
        let answerer = |_msg: &str, _overrides: &crate::radio_answer::AnswererOverrides, _boundary: Option<crate::fleet::Boundary>| -> Result<String> {
            Ok("RADIO: I can't tell what you meant by that.".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, answerer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "echo-fixture").await;

        let refusal = recv_json(&mut reader).await;
        assert!(
            chunk_text(&refusal).contains("I can't tell what you meant"),
            "a bare word must be classified by the router (and answered by the answering seat), \
             never pattern-matched into a direct execution: {}",
            chunk_text(&refusal)
        );

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);

        assert_eq!(
            call_count.load(AtomicOrdering::SeqCst),
            1,
            "the router must be consulted exactly once for bare no-slash text that spells a \
             command name — proving bare-word invocation is retired, not just usually refused"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn empty_text_never_invokes_the_router() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            panic!("empty/whitespace text must never reach the router");
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "   ").await;

        let not_a_command = recv_json(&mut reader).await;
        assert!(
            chunk_text(&not_a_command).contains("doesn't recognize that as a command"),
            "{}",
            chunk_text(&not_a_command)
        );

        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    /// Why: #1684. The router blocks on a channel and signals when it starts, so the cancel hits real in-flight work.
    #[tokio::test]
    #[serial_test::serial]
    async fn session_cancel_aborts_an_in_flight_command_and_reports_cancelled() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let started_tx = std::sync::Mutex::new(Some(started_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let router = move |_msg: &str| -> Result<String> {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            // Never reached by a cancelled task; a regression hangs here instead of racing ahead of the cancel.
            let _ = release_rx.lock().unwrap().recv_timeout(std::time::Duration::from_secs(10));
            Ok("```json\n{\"command\": \"echo-fixture\", \"args\": \"\"}\n```".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "please give me the fixture").await;

        // On its own blocking thread: blocking the single-threaded test runtime would starve `serve()`.
        tokio::task::spawn_blocking(move || started_rx.recv_timeout(std::time::Duration::from_secs(5)))
            .await
            .expect("joining the started-signal wait")
            .expect("the router must start running before the test can cancel it");

        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session_id}
            }),
        )
        .await;

        let cancelled_chunk = recv_json(&mut reader).await;
        assert!(
            chunk_text(&cancelled_chunk).contains("cancelled"),
            "{}",
            chunk_text(&cancelled_chunk)
        );

        let final_response = recv_json(&mut reader).await;
        assert_eq!(
            final_response["result"]["stopReason"], "cancelled",
            "a cancelled in-flight command must report StopReason::Cancelled: {final_response}"
        );

        drop(release_tx); // let the detached router closure unblock and exit cleanly
    }

    /// Why: #1684.
    #[tokio::test]
    #[serial_test::serial]
    async fn session_cancel_for_unknown_session_is_a_quiet_no_op() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            panic!("the slash-command path must never invoke the router");
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": "darkmux-acp-does-not-exist"}
            }),
        )
        .await;

        send_prompt(&mut writer, &session_id, "/mission launch echo-fixture").await;
        let output = recv_json(&mut reader).await;
        assert_eq!(chunk_text(&output), "fixture output");
        let final_response = recv_json(&mut reader).await;
        assert_end_turn(&final_response);
    }

    /// Why: #1684.
    #[tokio::test]
    #[serial_test::serial]
    async fn session_close_prunes_the_session_and_a_later_prompt_finds_no_cwd() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let router = |_msg: &str| -> Result<String> {
            panic!("the slash-command path must never invoke the router");
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        // Sanity: the session works before closing.
        send_prompt(&mut writer, &session_id, "/mission launch echo-fixture").await;
        let output = recv_json(&mut reader).await;
        assert_eq!(chunk_text(&output), "fixture output");
        let before_close_response = recv_json(&mut reader).await;
        assert_end_turn(&before_close_response);

        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 99, "method": "session/close",
                "params": {"sessionId": session_id}
            }),
        )
        .await;
        let close_response = recv_json(&mut reader).await;
        assert!(close_response.get("result").is_some(), "session/close must succeed: {close_response}");

        send_prompt(&mut writer, &session_id, "/mission launch echo-fixture").await;
        let no_cwd = recv_json(&mut reader).await;
        assert!(
            chunk_text(&no_cwd).contains("no working directory recorded"),
            "a prompt on a CLOSED session must find its cwd entry pruned: {}",
            chunk_text(&no_cwd)
        );
    }

    /// Why: #2545.
    #[tokio::test]
    #[serial_test::serial]
    async fn session_new_latches_ever_attached_and_close_never_clears_it() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());

        let router = |_msg: &str| -> Result<String> {
            panic!("this scenario never prompts, so the router must never be reached");
        };
        let (mut writer, mut reader, idle) = spawn_test_agent_observing_idle(router, never_answer);

        assert!(
            !idle.session_ever_attached.load(Ordering::SeqCst),
            "a freshly served process has had nothing attached to it yet"
        );

        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;
        assert!(
            idle.session_ever_attached.load(Ordering::SeqCst),
            "session/new must latch the ever-attached flag"
        );

        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 99, "method": "session/close",
                "params": {"sessionId": session_id}
            }),
        )
        .await;
        let close_response = recv_json(&mut reader).await;
        assert!(close_response.get("result").is_some(), "session/close must succeed: {close_response}");

        assert!(
            idle.session_ever_attached.load(Ordering::SeqCst),
            "session/close prunes the sessions map but must never clear the latch — that is \
             exactly the path #1781 would recur on"
        );
        idle.last_activity.store(0, Ordering::SeqCst);
        assert!(
            !should_idle_exit(&idle, 3600, 1800),
            "an hour after closing its only session, this process must still not self-exit at \
             the configured window"
        );
    }

    /// Why: #2545. The orphan half is the control that keeps the attached half from passing vacuously.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_real_loop_never_reclaims_an_attached_process() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());

        let router = |_msg: &str| -> Result<String> {
            panic!("this scenario never prompts, so the router must never be reached");
        };
        let (mut writer, mut reader, idle) = spawn_test_agent_observing_idle(router, never_answer);
        let cwd = std::env::temp_dir();
        let _session_id = handshake(&mut writer, &mut reader, &cwd).await;

        // A 0-second window: the attached tier must still be held by the week-scale floor.
        let exits = Arc::new(AtomicUsize::new(0));
        let exits_for_loop = exits.clone();
        let attached_loop = idle_self_exit_loop_with(
            idle.clone(),
            0,
            std::time::Duration::from_millis(1),
            move |_message| {
                exits_for_loop.fetch_add(1, AtomicOrdering::SeqCst);
            },
        );
        let outcome = tokio::time::timeout(std::time::Duration::from_millis(250), attached_loop).await;
        assert!(
            outcome.is_err(),
            "the loop must keep running against an attached process, never decide to exit"
        );
        assert_eq!(
            exits.load(AtomicOrdering::SeqCst),
            0,
            "a process a client attached a session to must never be reclaimed by the idle loop, \
             however short the configured window"
        );

        // The control: if this does not fire, the assertion above proves nothing.
        let orphan = Arc::new(IdleState::new());
        let orphan_exits = Arc::new(AtomicUsize::new(0));
        let orphan_exits_for_loop = orphan_exits.clone();
        let orphan_loop = idle_self_exit_loop_with(
            orphan,
            0,
            std::time::Duration::from_millis(1),
            move |_message| {
                orphan_exits_for_loop.fetch_add(1, AtomicOrdering::SeqCst);
            },
        );
        tokio::time::timeout(std::time::Duration::from_millis(250), orphan_loop)
            .await
            .expect("the loop must reclaim a process no session ever attached to");
        assert_eq!(
            orphan_exits.load(AtomicOrdering::SeqCst),
            1,
            "the orphan control must have exited exactly once"
        );
    }

    /// Why: #2545. Each handler overwrites a sentinel; the prompt is whitespace so `command_finished` cannot stand in.
    #[tokio::test]
    #[serial_test::serial]
    async fn every_client_facing_handler_stamps_activity() {
        const SENTINEL: u64 = 9_999_999;

        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());

        let router = |_msg: &str| -> Result<String> {
            panic!("this scenario never routes, so the router must never be reached");
        };
        let (mut writer, mut reader, idle) = spawn_test_agent_observing_idle(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        idle.last_activity.store(SENTINEL, Ordering::SeqCst);
        send_prompt(&mut writer, &session_id, "   ").await;
        let _not_a_command = recv_json(&mut reader).await;
        let prompt_response = recv_json(&mut reader).await;
        assert_end_turn(&prompt_response);
        assert_ne!(
            idle.last_activity.load(Ordering::SeqCst),
            SENTINEL,
            "session/prompt must stamp activity on receipt"
        );

        idle.last_activity.store(SENTINEL, Ordering::SeqCst);
        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 4, "method": "session/set_config_option",
                "params": {"sessionId": session_id, "configId": "humor", "value": "90"}
            }),
        )
        .await;
        let set_response = recv_json(&mut reader).await;
        assert!(set_response.get("result").is_some(), "{set_response}");
        assert_ne!(
            idle.last_activity.load(Ordering::SeqCst),
            SENTINEL,
            "session/set_config_option must stamp activity"
        );

        // A notification has no response to await: poll the stamp.
        idle.last_activity.store(SENTINEL, Ordering::SeqCst);
        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session_id}
            }),
        )
        .await;
        assert!(
            await_stamp(&idle, SENTINEL).await,
            "session/cancel must stamp activity — a stop-button press is client traffic"
        );

        idle.last_activity.store(SENTINEL, Ordering::SeqCst);
        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 5, "method": "session/close",
                "params": {"sessionId": session_id}
            }),
        )
        .await;
        let close_response = recv_json(&mut reader).await;
        assert!(close_response.get("result").is_some(), "{close_response}");
        assert_ne!(
            idle.last_activity.load(Ordering::SeqCst),
            SENTINEL,
            "session/close must stamp activity"
        );
    }

    async fn await_stamp(idle: &Arc<IdleState>, sentinel: u64) -> bool {
        for _ in 0..400 {
            if idle.last_activity.load(Ordering::SeqCst) != sentinel {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        false
    }

    /// Why: #1781.
    #[tokio::test]
    #[serial_test::serial]
    async fn session_load_latches_ever_attached() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());

        let router = |_msg: &str| -> Result<String> {
            panic!("this scenario never prompts, so the router must never be reached");
        };
        let (mut writer, mut reader, idle) = spawn_test_agent_observing_idle(router, never_answer);

        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": 1, "clientCapabilities": {}}
            }),
        )
        .await;
        let _init_response = recv_json(&mut reader).await;
        assert!(
            !idle.session_ever_attached.load(Ordering::SeqCst),
            "initialize alone attaches no session"
        );

        let cwd = std::env::temp_dir();
        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "session/load",
                "params": {"sessionId": "darkmux-acp-from-a-previous-process", "cwd": cwd.to_string_lossy(), "mcpServers": []}
            }),
        )
        .await;
        let load_response = recv_json(&mut reader).await;
        assert!(load_response.get("result").is_some(), "session/load must succeed: {load_response}");
        let _available_commands_update = recv_json(&mut reader).await;

        assert!(
            idle.session_ever_attached.load(Ordering::SeqCst),
            "session/load must latch the ever-attached flag"
        );
    }

    /// An agent whose panel command prints the project it runs in, after `initialize`. The caller holds the guard.
    async fn agent_that_prints_its_project(home: &Path) -> (DuplexStream, BufReader<DuplexStream>) {
        let dir = home.join("mission-configs");
        std::fs::create_dir_all(&dir).unwrap();
        let step = serde_json::json!({"id": "s1", "kind": "procedural.shell", "config": {"command": "pwd -P"}});
        let config = serde_json::json!({
            "id": "where", "name": "where", "phases": [{"id": "p1", "tasks": [{"id": "t1", "steps": [step]}]}]
        });
        std::fs::write(dir.join("where.json"), config.to_string()).unwrap();
        let router = |_msg: &str| -> Result<String> { panic!("a slash command never reaches the router") };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let init = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1, "clientCapabilities": {}}
        });
        send_json(&mut writer, init).await;
        recv_json(&mut reader).await;
        (writer, reader)
    }

    /// The response to a `session/new` or `session/load`, with the commands update that follows a success drained.
    async fn open_thread(
        (writer, reader): &mut (DuplexStream, BufReader<DuplexStream>),
        load: Option<&str>,
        cwd: &Path,
    ) -> serde_json::Value {
        let mut params = serde_json::json!({"cwd": cwd.to_string_lossy(), "mcpServers": []});
        if let Some(id) = load {
            params["sessionId"] = id.into();
        }
        let method = if load.is_some() { "session/load" } else { "session/new" };
        send_json(writer, serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params})).await;
        let response = recv_json(reader).await;
        if response.get("result").is_some() {
            recv_json(reader).await;
        }
        response
    }

    async fn project_of((writer, reader): &mut (DuplexStream, BufReader<DuplexStream>), id: &str) -> PathBuf {
        send_prompt(writer, id, "/mission launch where").await;
        let output = recv_json(reader).await;
        assert_end_turn(&recv_json(reader).await);
        PathBuf::from(chunk_text(&output).trim())
    }

    fn new_id(response: &serde_json::Value) -> String {
        response["result"]["sessionId"].as_str().expect("a sessionId").to_string()
    }

    fn two_projects() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        (tmp, a, b)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_thread_saved_by_an_earlier_process_and_a_new_one_each_run_in_their_own_project() {
        let home = tempfile::TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", home.path());
        let (_tmp, a, b) = two_projects();
        let mut agent = agent_that_prints_its_project(home.path()).await;

        let loaded = open_thread(&mut agent, Some("darkmux-acp-1"), &a).await;
        assert!(loaded.get("result").is_some(), "an old id still loads: {loaded}");
        let new = new_id(&open_thread(&mut agent, None, &b).await);

        assert_eq!(project_of(&mut agent, "darkmux-acp-1").await, a, "the loaded thread keeps its project");
        assert_eq!(project_of(&mut agent, &new).await, b);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_thread_saved_by_this_version_never_shares_a_later_processs_new_id() {
        let home = tempfile::TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", home.path());
        let (_tmp, a, b) = two_projects();
        let mut earlier = agent_that_prints_its_project(home.path()).await;
        let saved = new_id(&open_thread(&mut earlier, None, &a).await);
        let second = new_id(&open_thread(&mut earlier, None, &a).await);
        assert!(second.ends_with(&format!("-{:x}-2", std::process::id())), "two threads of one process: {second}");

        let mut later = agent_that_prints_its_project(home.path()).await;
        let new = new_id(&open_thread(&mut later, None, &b).await);
        assert_ne!(saved, new, "the first thread of each process");
        let tail = format!("-{:x}-1", std::process::id());
        assert!(new.ends_with(&tail), "the process and its count part ids minted in one microsecond: {new}");

        open_thread(&mut later, Some(&saved), &a).await;
        assert_eq!(project_of(&mut later, &saved).await, a);
        assert_eq!(project_of(&mut later, &new).await, b);
    }

    /// Two threads an earlier version saved under one id: the second waits for the first to close, never takes it over.
    #[tokio::test]
    #[serial_test::serial]
    async fn an_old_id_open_in_one_project_is_refused_in_another_until_it_closes() {
        let home = tempfile::TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", home.path());
        let (_tmp, a, b) = two_projects();
        let mut agent = agent_that_prints_its_project(home.path()).await;

        open_thread(&mut agent, Some("darkmux-acp-1"), &a).await;
        let refused = open_thread(&mut agent, Some("darkmux-acp-1"), &b).await;
        let message = refused["error"]["message"].as_str().unwrap_or_else(|| panic!("refused: {refused}"));
        assert!(message.contains(&*a.to_string_lossy()) && message.contains("start a new thread"), "{message}");
        assert!(message.contains("restart the editor's darkmux agent"), "for an editor that sends no close: {message}");
        assert_eq!(project_of(&mut agent, "darkmux-acp-1").await, a, "the open thread keeps its project");
        let again = open_thread(&mut agent, Some("darkmux-acp-1"), &a).await;
        assert!(again.get("result").is_some(), "the same project reloads: {again}");

        let close = serde_json::json!({
            "jsonrpc": "2.0", "id": 9, "method": "session/close", "params": {"sessionId": "darkmux-acp-1"}
        });
        send_json(&mut agent.0, close).await;
        recv_json(&mut agent.1).await;
        open_thread(&mut agent, Some("darkmux-acp-1"), &b).await;
        assert_eq!(project_of(&mut agent, "darkmux-acp-1").await, b, "then it opens in its own project");
    }

    /// A deleted worktree's thread cannot run, so it holds its id against no one, and leaves nothing to the next.
    #[test]
    fn an_old_id_open_in_a_directory_that_is_gone_is_taken_over_clean() {
        let (_tmp, a, b) = two_projects();
        let sessions: Sessions = Default::default();
        let load = |cwd: &Path| attach_loaded_session(&sessions, &LoadSessionRequest::new("darkmux-acp-1", cwd));
        load(&a).unwrap();
        let shelved = crate::radio_answer::shelf_entry("where", "", "from project a");
        session_shelf_push(&sessions, &SessionId::new("darkmux-acp-1"), shelved);
        load(&b).unwrap_err();
        std::fs::remove_dir(&a).unwrap();
        load(&b).expect("nothing else can use the id");
        let state = sessions.lock().unwrap()[&SessionId::new("darkmux-acp-1")].clone();
        assert_eq!((state.cwd, state.shelf.entries().count()), (b, 0));
    }

    /// An unmounted drive or a refused look says nothing about the thread, which goes on when the directory is back.
    #[test]
    fn an_old_id_open_in_a_directory_that_cannot_be_seen_keeps_it() {
        use std::os::unix::fs::PermissionsExt;
        let refused_while = |linked: bool, hide: &dyn Fn(&Path), back: &dyn Fn(&Path)| {
            let (tmp, a, b) = two_projects();
            let drive = tmp.path().join("drive");
            let mut there = drive.join("project");
            std::fs::create_dir_all(&there).unwrap();
            if linked {
                std::os::unix::fs::symlink(&there, a.join("link")).unwrap();
                there = a.join("link");
            }
            let sessions: Sessions = Default::default();
            let load = |cwd: &Path| attach_loaded_session(&sessions, &LoadSessionRequest::new("darkmux-acp-1", cwd));
            load(&there).unwrap();
            hide(&drive);
            let seen = there.is_dir();
            let second = load(&b);
            back(&drive);
            assert!(!seen, "the directory was still visible");
            let cwd = sessions.lock().unwrap()[&SessionId::new("darkmux-acp-1")].cwd.clone();
            (second.is_err(), cwd == there)
        };
        let mode = |bits: u32| move |p: &Path| std::fs::set_permissions(p, std::fs::Permissions::from_mode(bits)).unwrap();
        let unmount = |p: &Path| std::fs::rename(p, p.with_extension("away")).unwrap();
        assert_eq!(refused_while(false, &unmount, &|_| ()), (true, true), "its parent is gone too");
        assert_eq!(refused_while(true, &unmount, &|_| ()), (true, true), "a link whose target is gone");
        assert_eq!(refused_while(false, &mode(0o000), &mode(0o755)), (true, true), "permission denied");
    }

    /// A unique id names one thread, so its new directory is a move, not a second thread.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_unique_id_reloaded_from_another_directory_follows_it() {
        let home = tempfile::TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", home.path());
        let (_tmp, a, b) = two_projects();
        let mut agent = agent_that_prints_its_project(home.path()).await;
        let id = new_id(&open_thread(&mut agent, None, &a).await);
        open_thread(&mut agent, Some(&id), &b).await;
        assert_eq!(project_of(&mut agent, &id).await, b);
    }

    /// Why: #1777.
    #[tokio::test]
    #[serial_test::serial]
    async fn session_close_aborts_an_in_flight_command_before_pruning_the_session() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");

        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let started_tx = std::sync::Mutex::new(Some(started_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let router = move |_msg: &str| -> Result<String> {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv_timeout(std::time::Duration::from_secs(10));
            Ok("```json\n{\"command\": \"echo-fixture\", \"args\": \"\"}\n```".to_string())
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "please give me the fixture").await;

        tokio::task::spawn_blocking(move || started_rx.recv_timeout(std::time::Duration::from_secs(5)))
            .await
            .expect("joining the started-signal wait")
            .expect("the router must start running before the test can close its session");

        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 99, "method": "session/close",
                "params": {"sessionId": session_id}
            }),
        )
        .await;

        // The close response arrives without waiting on the blocked router.
        let close_response = recv_json(&mut reader).await;
        assert_eq!(close_response["id"], 99, "expected the session/close response first: {close_response}");
        assert!(close_response.get("result").is_some(), "session/close must succeed: {close_response}");

        // The aborted command's own deferred reporting still lands.
        let cancelled_chunk = recv_json(&mut reader).await;
        assert!(
            chunk_text(&cancelled_chunk).contains("cancelled"),
            "{}",
            chunk_text(&cancelled_chunk)
        );
        let final_response = recv_json(&mut reader).await;
        assert_eq!(
            final_response["result"]["stopReason"], "cancelled",
            "session/close must abort the in-flight command, reporting StopReason::Cancelled: {final_response}"
        );

        drop(release_tx); // let the detached router closure unblock and exit cleanly
    }

    /// The seat's call runs on a thread no abort reaches, holding its model until it returns.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_canceled_answer_is_told_to_stop_and_another_threads_answer_is_not() {
        let home = tempfile::TempDir::new().unwrap();
        let _home = EnvGuard::set("DARKMUX_HOME", home.path());
        let (events, told) = std::sync::mpsc::channel::<String>();
        let events = std::sync::Mutex::new(events);
        let answerer = move |message: &str, _: &crate::radio_answer::AnswererOverrides, _: Option<crate::fleet::Boundary>| {
            let who = if message.contains("PIN-CANCELED") { "canceled" } else { "wanted" };
            let say = |what: &str| events.lock().unwrap().send(format!("{who} {what}")).unwrap();
            say("started");
            let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while std::time::Instant::now() < until {
                if darkmux_crew::step_stop::is_stopped() {
                    say("stopped");
                    anyhow::bail!("stopped");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            say("finished");
            Ok("an answer".to_string())
        };
        let refuse = |_: &str| -> Result<String> { Ok("no command".to_string()) };
        let (mut writer, mut reader) = spawn_test_agent(refuse, answerer);
        let cwd = std::env::temp_dir();
        let canceled = handshake(&mut writer, &mut reader, &cwd).await;
        let mut agent = (writer, reader);
        let wanted = new_id(&open_thread(&mut agent, None, &cwd).await);
        send_prompt(&mut agent.0, &canceled, "PIN-CANCELED what is loaded").await;
        send_prompt(&mut agent.0, &wanted, "what is loaded").await;

        let told = Arc::new(std::sync::Mutex::new(told));
        let next = || {
            let told = told.clone();
            async move {
                let wait = move || told.lock().unwrap().recv_timeout(std::time::Duration::from_secs(10));
                tokio::task::spawn_blocking(wait).await.unwrap().expect("the seat says what it did")
            }
        };
        let mut started = [next().await, next().await];
        started.sort();
        assert_eq!(started, ["canceled started", "wanted started"]);
        let cancel = serde_json::json!({
            "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": canceled}
        });
        send_json(&mut agent.0, cancel).await;
        assert_eq!([next().await, next().await], ["canceled stopped", "wanted finished"]);
    }

    /// Why: #1777. The shell touches a marker on start, so the cancel hits real in-flight work.
    #[tokio::test]
    #[serial_test::serial]
    async fn ephemeral_command_cancellation_still_reports_the_shells_eventual_result() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let _flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());

        let marker = crew_tmp.path().join("shell-started.marker");
        write_slow_shell_fixture(crew_tmp.path(), "slow-echo", &marker, 1, "slow-output-marker");

        let router = |_msg: &str| -> Result<String> {
            panic!("the slash-command path must never invoke the router");
        };
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let cwd = std::env::temp_dir();
        let session_id = handshake(&mut writer, &mut reader, &cwd).await;

        send_prompt(&mut writer, &session_id, "/mission launch slow-echo").await;

        // Wait for the REAL shell subprocess to actually start (the
        // marker file appears) before cancelling.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !marker.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the shell step must start running before the test can cancel it");

        send_json(
            &mut writer,
            serde_json::json!({
                "jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session_id}
            }),
        )
        .await;

        let cancelled_chunk = recv_json(&mut reader).await;
        assert!(chunk_text(&cancelled_chunk).contains("cancelled"), "{}", chunk_text(&cancelled_chunk));

        let final_response = recv_json(&mut reader).await;
        assert_eq!(
            final_response["result"]["stopReason"], "cancelled",
            "a cancelled ephemeral command must still report StopReason::Cancelled promptly: {final_response}"
        );

        // The shell cannot be preempted; its result must still land as a chunk.
        let completed_after_cancel =
            tokio::time::timeout(std::time::Duration::from_secs(5), recv_json(&mut reader))
                .await
                .expect(
                    "the detached watcher must still post the shell step's eventual result — \
                     MUST FIX 1 tier 2 regressed if this times out",
                );
        let text = chunk_text(&completed_after_cancel);
        assert!(text.contains("completed after cancellation"), "{text}");
        assert!(text.contains("slow-output-marker"), "{text}");
    }

    fn process_is_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    async fn send_prompt_with_id(writer: &mut DuplexStream, session_id: &str, id: u32, text: &str) {
        send_json(
            writer,
            serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "session/prompt",
                "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}
            }),
        )
        .await;
    }

    async fn send_cancel(writer: &mut DuplexStream, session_id: &str) {
        send_json(
            writer,
            serde_json::json!({
                "jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session_id}
            }),
        )
        .await;
    }

    async fn recv_stop_reasons(reader: &mut BufReader<DuplexStream>, count: usize) -> Vec<String> {
        let mut reasons = Vec::new();
        while reasons.len() < count {
            let line = recv_json(reader).await;
            if let Some(reason) = line["result"]["stopReason"].as_str() {
                reasons.push(reason.to_string());
            }
        }
        reasons
    }

    /// The first `blocking` calls announce themselves and park until the sender drops; later calls answer at once.
    fn blocking_router(
        blocking: usize,
    ) -> (
        impl Fn(&str) -> Result<String> + Send + Sync + 'static,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let started_tx = std::sync::Mutex::new(started_tx);
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let router = move |_msg: &str| -> Result<String> {
            if calls.fetch_add(1, AtomicOrdering::SeqCst) < blocking {
                let _ = started_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv_timeout(std::time::Duration::from_secs(10));
            }
            Ok("```json\n{\"command\": \"echo-fixture\", \"args\": \"\"}\n```".to_string())
        };
        (router, started_rx, release_tx)
    }

    async fn wait_for_started(started_rx: std::sync::mpsc::Receiver<()>, count: usize) -> std::sync::mpsc::Receiver<()> {
        tokio::task::spawn_blocking(move || {
            for _ in 0..count {
                started_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("the router must start running before the test can cancel it");
            }
            started_rx
        })
        .await
        .expect("joining the started-signal wait")
    }

    async fn assert_next_slash_prompt_runs(
        writer: &mut DuplexStream,
        reader: &mut BufReader<DuplexStream>,
        session_id: &str,
    ) {
        send_prompt_with_id(writer, session_id, 90, "/mission launch echo-fixture").await;
        let output = recv_json(reader).await;
        assert_eq!(chunk_text(&output), "fixture output", "the next prompt must run, not be aborted");
        assert_end_turn(&recv_json(reader).await);
    }

    /// Why: #3074.
    #[tokio::test]
    #[serial_test::serial]
    async fn cancel_with_nothing_in_flight_does_not_abort_the_next_prompt() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let (mut writer, mut reader) = spawn_test_agent(|_: &str| panic!("no routing"), never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_cancel(&mut writer, &session_id).await;
        assert_next_slash_prompt_runs(&mut writer, &mut reader, &session_id).await;
    }

    /// Why: #3074.
    #[tokio::test]
    #[serial_test::serial]
    async fn cancel_aborts_both_concurrent_prompts_and_the_next_prompt_runs() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let (router, started_rx, release_tx) = blocking_router(2);
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_prompt_with_id(&mut writer, &session_id, 10, "first").await;
        send_prompt_with_id(&mut writer, &session_id, 11, "second").await;
        let _started_rx = wait_for_started(started_rx, 2).await;

        send_cancel(&mut writer, &session_id).await;
        assert_eq!(recv_stop_reasons(&mut reader, 2).await, vec!["cancelled", "cancelled"]);

        assert_next_slash_prompt_runs(&mut writer, &mut reader, &session_id).await;
        drop(release_tx);
    }

    /// Why: #3074.
    #[tokio::test]
    #[serial_test::serial]
    async fn double_cancel_does_not_abort_the_next_prompt() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let (router, started_rx, release_tx) = blocking_router(1);
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_prompt_with_id(&mut writer, &session_id, 10, "first").await;
        let _started_rx = wait_for_started(started_rx, 1).await;

        send_cancel(&mut writer, &session_id).await;
        send_cancel(&mut writer, &session_id).await;
        assert_eq!(recv_stop_reasons(&mut reader, 1).await, vec!["cancelled"]);

        assert_next_slash_prompt_runs(&mut writer, &mut reader, &session_id).await;
        drop(release_tx);
    }

    /// One `write_all`, so the cancel is handled before the prompt's task is polled. Why: #3074.
    async fn send_prompt_and_cancel_in_one_write(writer: &mut DuplexStream, session_id: &str, text: &str) {
        let mut bytes = Vec::new();
        for frame in [
            serde_json::json!({
                "jsonrpc": "2.0", "id": 20, "method": "session/prompt",
                "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}
            }),
            serde_json::json!({
                "jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session_id}
            }),
        ] {
            bytes.extend(serde_json::to_vec(&frame).expect("test value serializes"));
            bytes.push(b'\n');
        }
        writer.write_all(&bytes).await.expect("writing to the test duplex");
        writer.flush().await.expect("flushing the test duplex");
    }

    async fn assert_cancelled_within_3s(reader: &mut BufReader<DuplexStream>) {
        let reasons = tokio::time::timeout(std::time::Duration::from_secs(3), recv_stop_reasons(reader, 1))
            .await
            .expect("a prompt cancelled in the same write must report cancelled within 3s");
        assert_eq!(reasons, vec!["cancelled"]);
    }

    /// Why: #3074.
    #[tokio::test]
    #[serial_test::serial]
    async fn cancel_in_the_same_write_as_a_no_slash_prompt_cancels_it() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        write_echo_fixture(crew_tmp.path(), "echo-fixture", "fixture output");
        let (router, _started_rx, release_tx) = blocking_router(1);
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_prompt_and_cancel_in_one_write(&mut writer, &session_id, "please give me the fixture").await;
        assert_cancelled_within_3s(&mut reader).await;
        drop(release_tx);
    }

    /// Why: #3074.
    #[tokio::test]
    #[serial_test::serial]
    async fn cancel_in_the_same_write_as_a_slash_prompt_cancels_it() {
        let crew_tmp = tempfile::TempDir::new().unwrap();
        let _crew_guard = EnvGuard::set("DARKMUX_HOME", crew_tmp.path());
        let flows_tmp = tempfile::TempDir::new().unwrap();
        let _flows_guard = EnvGuard::set("DARKMUX_FLOWS_DIR", flows_tmp.path());
        let marker = crew_tmp.path().join("shell-started.marker");
        write_slow_shell_fixture(crew_tmp.path(), "slow-echo", &marker, 5, "slow-output-marker");
        let (router, _started_rx, release_tx) = blocking_router(1);
        let (mut writer, mut reader) = spawn_test_agent(router, never_answer);
        let session_id = handshake(&mut writer, &mut reader, &std::env::temp_dir()).await;

        send_prompt_and_cancel_in_one_write(&mut writer, &session_id, "/mission launch slow-echo").await;
        assert_cancelled_within_3s(&mut reader).await;
        drop(release_tx);
    }

    /// Why: #1777, #3074.
    #[tokio::test]
    async fn a_cancel_between_reserve_and_attach_aborts_on_attach() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-race-test");
        let ticket = reserve_prompt(&in_flight, &session_id);

        assert_eq!(abort_session_prompts(&in_flight, &session_id), 1);

        let placeholder = tokio::spawn(async {});
        assert!(attach_abort_handle(&ticket, placeholder.abort_handle()), "the early cancel must be reported");
        placeholder.abort();
    }

    /// Why: #3074.
    #[tokio::test]
    async fn reservation_cancelled_reports_only_a_cancelled_reservation() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-precheck-test");
        let ticket = reserve_prompt(&in_flight, &session_id);
        assert!(!reservation_cancelled(&ticket), "no cancel yet");

        abort_session_prompts(&in_flight, &session_id);
        assert!(reservation_cancelled(&ticket), "the cancel reached this reservation");
    }

    #[tokio::test]
    async fn attach_without_a_cancel_registers_the_handle_as_running() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-attach-test");
        let ticket = reserve_prompt(&in_flight, &session_id);

        let placeholder = tokio::spawn(async {});
        assert!(!attach_abort_handle(&ticket, placeholder.abort_handle()));
        placeholder.abort();
        assert!(matches!(
            in_flight.lock().unwrap().get(&session_id).map(|t| &t[0].state),
            Some(TaskState::Running(_))
        ));
    }

    #[tokio::test]
    async fn a_repeated_cancel_counts_nothing_it_already_reached() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-recount-test");

        let reserved = reserve_prompt(&in_flight, &session_id);
        assert_eq!(abort_session_prompts(&in_flight, &session_id), 1, "the first cancel reaches the reservation");
        assert_eq!(abort_session_prompts(&in_flight, &session_id), 0, "a marked reservation is not counted again");
        assert!(reservation_cancelled(&reserved), "the repeated cancel keeps the reservation marked");
        drop(reserved);

        let running = tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(10)).await });
        let ticket = reserve_prompt(&in_flight, &session_id);
        assert!(!attach_abort_handle(&ticket, running.abort_handle()));
        assert_eq!(abort_session_prompts(&in_flight, &session_id), 1, "the first cancel reaches the running prompt");
        assert_eq!(abort_session_prompts(&in_flight, &session_id), 0, "an aborted prompt is not counted again");
        assert!(running.await.unwrap_err().is_cancelled());
        drop(ticket);
    }

    /// Why: #3074.
    #[tokio::test]
    async fn a_cancel_with_nothing_reserved_leaves_no_marker() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-stale-test");

        assert_eq!(abort_session_prompts(&in_flight, &session_id), 0);
        assert!(in_flight.lock().unwrap().is_empty(), "a no-op cancel must not insert an entry");

        let ticket = reserve_prompt(&in_flight, &session_id);
        let placeholder = tokio::spawn(async {});
        assert!(!attach_abort_handle(&ticket, placeholder.abort_handle()), "a later prompt must not be aborted");
        placeholder.abort();
    }

    /// Why: #3074.
    #[tokio::test]
    async fn the_cancel_handler_aborts_every_prompt_on_the_session() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-concurrent-test");
        let idle = Arc::new(IdleState::new());

        let p1 = tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(10)).await });
        let p2 = tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(10)).await });
        let t1 = reserve_prompt(&in_flight, &session_id);
        let t2 = reserve_prompt(&in_flight, &session_id);
        assert!(!attach_abort_handle(&t1, p1.abort_handle()));
        assert!(!attach_abort_handle(&t2, p2.abort_handle()));

        let cancel = CancelNotification::new(session_id.clone());
        handle_cancel_notification(&in_flight, &idle, &cancel);
        handle_cancel_notification(&in_flight, &idle, &cancel);

        assert!(p1.await.unwrap_err().is_cancelled(), "first prompt must be aborted by the cancel");
        assert!(p2.await.unwrap_err().is_cancelled(), "second prompt must be aborted by the cancel");
        drop(t1);
        assert_eq!(in_flight.lock().unwrap().get(&session_id).map(Vec::len), Some(1));
        drop(t2);
        assert!(in_flight.lock().unwrap().is_empty(), "the last ticket drop prunes the session");
    }

    /// Why: #3074.
    #[tokio::test]
    async fn the_close_handler_aborts_every_prompt_on_the_session() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-close-test");
        let idle = Arc::new(IdleState::new());

        let p1 = tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(10)).await });
        let p2 = tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(10)).await });
        let t1 = reserve_prompt(&in_flight, &session_id);
        let t2 = reserve_prompt(&in_flight, &session_id);
        attach_abort_handle(&t1, p1.abort_handle());
        attach_abort_handle(&t2, p2.abort_handle());

        handle_close_session_request(&in_flight, &sessions, &idle, &session_id);

        assert!(p1.await.unwrap_err().is_cancelled());
        assert!(p2.await.unwrap_err().is_cancelled());
        drop((t1, t2));
    }

    /// Why: #3091.
    #[tokio::test]
    async fn dropping_one_ticket_leaves_the_other_prompt_cancellable() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-drop-one-test");
        let t1 = reserve_prompt(&in_flight, &session_id);
        let t2 = reserve_prompt(&in_flight, &session_id);

        drop(t1);
        assert_eq!(abort_session_prompts(&in_flight, &session_id), 1);
        assert!(reservation_cancelled(&t2), "the surviving prompt must still be reached by the cancel");
    }

    /// Why: #3091.
    #[tokio::test]
    async fn a_cancel_counts_every_prompt_it_reaches() {
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        let session_id = SessionId::new("darkmux-acp-count-test");

        let running = tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(10)).await });
        let t_running = reserve_prompt(&in_flight, &session_id);
        assert!(!attach_abort_handle(&t_running, running.abort_handle()));
        assert_eq!(abort_session_prompts(&in_flight, &session_id), 1, "one running prompt reached");
        assert!(running.await.unwrap_err().is_cancelled());
        drop(t_running);

        let t_reserved = reserve_prompt(&in_flight, &session_id);
        assert_eq!(abort_session_prompts(&in_flight, &session_id), 1, "one reservation reached");

        let second = tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(10)).await });
        let t_second = reserve_prompt(&in_flight, &session_id);
        assert!(!attach_abort_handle(&t_second, second.abort_handle()));
        assert_eq!(
            abort_session_prompts(&in_flight, &session_id),
            1,
            "only the running prompt is newly reached; the reservation was already marked"
        );
        assert!(second.await.unwrap_err().is_cancelled());
        assert_eq!(
            abort_session_prompts(&in_flight, &session_id),
            0,
            "nothing new: the aborted prompt and the marked reservation are not counted again"
        );
        drop((t_reserved, t_second));
    }

    fn command_that_panics() -> Result<()> {
        panic!("the command task blew up");
    }

    fn spawn_panicking_prompt_agent() -> (DuplexStream, BufReader<DuplexStream>) {
        let (test_writer, agent_reader) = tokio::io::duplex(64 * 1024);
        let (agent_writer, test_reader) = tokio::io::duplex(64 * 1024);
        let transport = ByteStreams::new(agent_writer.compat_write(), agent_reader.compat());
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(async move {
            let _ = Agent
                .builder()
                .on_receive_request(
                    async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                        let ticket = reserve_prompt(&in_flight, &request.session_id);
                        let cx_task = cx.clone();
                        cx.spawn(async move {
                            let stop_reason =
                                run_cancellable(ticket, request.session_id.clone(), cx_task, async { command_that_panics() })
                                    .await;
                            responder.respond(PromptResponse::new(stop_reason))
                        })
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(transport)
                .await;
        });
        (test_writer, BufReader::new(test_reader))
    }

    /// Why: #3091.
    #[tokio::test]
    async fn a_panicking_prompt_task_is_reported_as_an_internal_error_not_a_cancel() {
        let (mut writer, mut reader) = spawn_panicking_prompt_agent();
        send_prompt(&mut writer, "darkmux-acp-panic-test", "anything").await;

        let chunk = recv_json(&mut reader).await;
        assert!(
            chunk_text(&chunk).contains("internal error — the command task panicked"),
            "a panic must be reported as one, not as a cancel: {chunk}"
        );
        assert_end_turn(&recv_json(&mut reader).await);
    }

    /// Why: #2476.
    #[tokio::test]
    #[serial_test::serial]
    async fn spawn_registered_pid_is_reachable_via_child_registry_kill_all() {
        darkmux_types::child_registry::reset_for_test();

        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30");

        let handle = tokio::spawn(spawn_registered(cmd));
        // Let the task reach `cmd.spawn()` and register first, or `kill_all` proves nothing.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        darkmux_types::child_registry::kill_all(darkmux_types::child_registry::SIGKILL);

        let output = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("spawn_registered's task did not resolve within 5s of kill_all")
            .expect("joining spawn_registered's task")
            .expect("sleep 30 should spawn cleanly");
        assert!(
            !output.status.success(),
            "a child reached through child_registry::kill_all must not report success: {:?}",
            output.status
        );

        darkmux_types::child_registry::reset_for_test();
    }

    /// Why: #2627, #3117.
    #[tokio::test]
    #[serial_test::serial]
    async fn spawn_registered_deregisters_on_cancel_abort_not_just_on_completion() {
        darkmux_types::child_registry::reset_for_test();
        LAUNCH_CHILDREN.lock().unwrap().clear();

        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30");

        let handle = tokio::spawn(spawn_registered(cmd));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let pid = *LAUNCH_CHILDREN
            .lock()
            .unwrap()
            .iter()
            .next()
            .expect("the spawned child must have registered before this test aborts its task");

        handle.abort();
        let _ = handle.await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process_is_alive(pid) || !LAUNCH_CHILDREN.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "5s after the cancel: alive={} registered={:?}",
                process_is_alive(pid),
                LAUNCH_CHILDREN.lock().unwrap()
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        darkmux_types::child_registry::reset_for_test();
    }

    #[test]
    fn a_launchs_text_is_what_it_said_or_how_it_ended() {
        use std::os::unix::process::ExitStatusExt as _;
        let text = |code: i32, stdout: &str, stderr: &str| {
            let status = std::process::ExitStatus::from_raw(code << 8);
            launch_text("review", &std::process::Output { status, stdout: stdout.into(), stderr: stderr.into() })
        };
        assert_eq!(text(0, " \n", "noise"), "darkmux: `review` completed.");
        assert_eq!(text(0, "done\n", "noise"), "done");
        assert_eq!(text(1, "out\n", "why\n"), "darkmux: `review` failed (exit status: 1).\n\nwhy");
        assert_eq!(text(1, "out\n", ""), "darkmux: `review` failed (exit status: 1).\n\nout");
    }

    /// The editor names the session's directory. Why: #3457.
    #[test]
    #[serial_test::serial]
    fn a_panel_launch_works_in_the_sessions_repository_not_in_another_one_a_hook_named() {
        darkmux_types::run_in_own_process!();
        use darkmux_types::host_git::fixture::{enter_a_hook_of, repository_at};
        let dir = tempfile::TempDir::new().unwrap();
        let (user, session) = (dir.path().join("user"), dir.path().join("session"));
        repository_at(&user);
        repository_at(&session);
        enter_a_hook_of(&user);
        let index_in = |cwd: &Path| {
            let cmd = launch_command(Path::new("darkmux"), "review", &[], cwd).unwrap();
            let set = cmd.as_std().get_envs().find(|(k, _)| *k == "GIT_INDEX_FILE").expect("decided").1;
            set.map(PathBuf::from)
        };
        assert_eq!((index_in(&session), index_in(&user)), (None, Some(user.join(".git/index"))));
    }

    /// Why: #3117. The stand-in prints before its marker, so closed pipes would kill it with SIGPIPE first.
    #[tokio::test]
    #[serial_test::serial]
    async fn cancelling_a_panel_launch_sends_sigterm_so_the_launch_can_finalize() {
        darkmux_types::child_registry::reset_for_test();
        LAUNCH_CHILDREN.lock().unwrap().clear();

        let dir = tempfile::TempDir::new().unwrap();
        let marker = dir.path().join("finalized");
        let exe = dir.path().join("fake-darkmux");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\ntrap 'sleep 0.2; echo run aborted; echo closing >&2; echo \"$@\" > {0}; exit 143' TERM\necho > {0}.ready\nwhile :; do sleep 0.05; done\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

        let cmd = launch_command(&exe, "review", &["base=main".to_string()], dir.path()).unwrap();
        let handle = tokio::spawn(spawn_registered(cmd));
        // Cancel only once the child has installed its trap: the first exec
        // of a freshly written script can take seconds on macOS.
        let ready = dir.path().join("finalized.ready");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !ready.exists() {
            assert!(std::time::Instant::now() < deadline, "the stand-in launch never started");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!LAUNCH_CHILDREN.lock().unwrap().is_empty(), "the launch child must be running before the cancel");

        handle.abort();
        let _ = handle.await;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "a cancelled launch got no SIGTERM it could finalize on (SIGKILLed, or never signaled)"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let argv = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(argv.trim(), "mission launch review --param base=main", "the builder's argv");

        darkmux_types::child_registry::reset_for_test();
    }

    /// Why: #3117.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_launch_child_is_deregistered_once_reaped_even_while_a_grandchild_holds_its_pipes() {
        darkmux_types::child_registry::reset_for_test();
        LAUNCH_CHILDREN.lock().unwrap().clear();

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 3 & exit 0"])
            .stdin(ProcStdio::null())
            .stdout(ProcStdio::piped())
            .stderr(ProcStdio::piped());
        let handle = tokio::spawn(spawn_registered(cmd));

        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2000);
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if LAUNCH_CHILDREN.lock().unwrap().is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the exited launch is still registered while its grandchild holds the pipes"
            );
        }
        assert!(!handle.is_finished(), "the wait is still reading the grandchild-held pipes");
        let output = handle.await.unwrap().unwrap();
        assert!(output.status.success());

        darkmux_types::child_registry::reset_for_test();
    }

    /// Why: #2627. The readiness latch replaces a sleep: an unregistered SIGTERM kills the whole test binary.
    #[tokio::test]
    #[serial_test::serial]
    async fn wait_for_host_shutdown_signal_resolves_on_a_real_sigterm() {
        let pid = std::process::id().to_string();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let wait = tokio::spawn(wait_for_host_shutdown_signal_ready(Some(ready_tx)));
        tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx)
            .await
            .expect("the SIGTERM listener did not report ready within 5s")
            .expect("the ready sender was dropped without firing");

        assert!(
            std::process::Command::new("kill").args(["-TERM", &pid]).status().expect("running kill -TERM").success(),
            "kill -TERM itself must succeed sending a real signal to this process"
        );

        let signo = tokio::time::timeout(std::time::Duration::from_secs(5), wait)
            .await
            .expect("wait_for_host_shutdown_signal_ready did not resolve within 5s of a real SIGTERM")
            .expect("joining the wait task");
        assert_eq!(signo, libc::SIGTERM, "the wait must report WHICH signal landed (#3087)");
        assert_eq!(shutdown_exit_code(signo), 143, "exit is 128 + signo, like launch, dispatch and lab");
    }

    #[test]
    fn shutdown_exit_code_is_128_plus_the_signal() {
        assert_eq!(shutdown_exit_code(libc::SIGINT), 130);
        assert_eq!(shutdown_exit_code(libc::SIGTERM), 143);
    }

    /// Why: #3794.
    #[test]
    #[serial_test::serial]
    fn a_child_a_run_starts_during_the_shutdown_is_killed_too() {
        darkmux_types::run_in_own_process!();
        let running = InProcessRun::begin();
        let run = std::thread::spawn(move || {
            let _running = running;
            std::thread::sleep(std::time::Duration::from_millis(300));
            let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
            darkmux_types::child_registry::register(child.id());
            child.wait().unwrap().code()
        });
        let soon = |seconds| std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        assert!(own_runs_end_by(soon(10), &Default::default()));
        assert_eq!(run.join().unwrap(), None, "killed, not finished");

        let _stuck = InProcessRun::begin();
        assert!(!own_runs_end_by(soon(0), &Default::default()), "a run that never ends is not waited for forever");
    }

    /// Why: #2476.
    #[tokio::test]
    #[serial_test::serial]
    async fn host_shutdown_reap_loop_calls_on_signal_only_after_a_real_signal() {
        let called = Arc::new(AtomicBool::new(false));
        let called_for_closure = called.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(host_shutdown_reap_loop_ready(
            move |_signo| {
                called_for_closure.store(true, AtomicOrdering::SeqCst);
            },
            Some(ready_tx),
        ));

        // A latch, not a sleep. Why: #2627.
        tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx)
            .await
            .expect("the SIGTERM listener did not report ready within 5s")
            .expect("the ready sender was dropped without firing");
        assert!(!called.load(AtomicOrdering::SeqCst), "on_signal must not fire before any signal arrives");

        let pid = std::process::id().to_string();
        assert!(
            std::process::Command::new("kill").args(["-TERM", &pid]).status().expect("running kill -TERM").success(),
            "kill -TERM itself must succeed sending a real signal to this process"
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("host_shutdown_reap_loop did not resolve within 5s of a real SIGTERM")
            .expect("joining the loop task");

        assert!(called.load(AtomicOrdering::SeqCst), "on_signal must fire once the real signal is observed");
    }
}
