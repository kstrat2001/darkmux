//! (#3448) A dispatch to a model on an engine darkmux starts servers for (Tensorfold, rec's Flint):
//! [`prepare`] makes the model resident. The rules: DESIGN.md, "Engine servers darkmux starts".

use std::cell::Cell;
use std::time::Duration;

use crate::budget::{BudgetCaller, BudgetEnv};
use darkmux_flow::payload::DispatchModelPayload;
use darkmux_types::client_code::ClientCode;
use darkmux_types::config::BusyPolicy;
use darkmux_profiles::engine::flint::{self, Rec};
use darkmux_profiles::engine::model_folder::ServedModel;
use darkmux_profiles::engine::server::{self, Dirs, Progress, ServerSpec};
use darkmux_profiles::engine::tensorfold::{self, Tensorfold};
use darkmux_types::engine_record::{self, EngineRecord};
use darkmux_types::residency_lease::LeaseGuard;
use darkmux_types::residency_reservation::{self, Reserved};
use darkmux_types::{EndpointKind, ManagedBackend};

/// Which `dispatch.model.*` (or, #3504, `dispatch.queue.*`) record a note is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    Start,
    Loading,
    Ready,
    /// `dispatch.queue.wait`: waiting for a busy endpoint or memory.
    Queued,
    Resumed,
}

/// The stable `code` an app branches on is `dispatch.error`'s `payload.code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineRefusal {
    pub code: &'static str,
    pub message: String,
    /// (#3504) For `busy`: what the dispatch would wait on, without the
    /// advice the message ends with.
    pub waiting_on: Option<String>,
}

impl std::fmt::Display for EngineRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "darkmux dispatch: {} [{}]", self.message, self.code)
    }
}

impl std::error::Error for EngineRefusal {}

/// A refusal with `code`, spelled by [`ClientCode`] (#3574): the one
/// vocabulary a listing's `availability` carries too.
pub(crate) fn refuse(code: ClientCode, message: impl Into<String>) -> EngineRefusal {
    EngineRefusal { code: code.as_str(), message: message.into(), waiting_on: None }
}

fn busy(waiting_on: String, advice: &str) -> EngineRefusal {
    EngineRefusal { code: ClientCode::Busy.as_str(), message: format!("{waiting_on}; {advice}"), waiting_on: Some(waiting_on) }
}

fn server_refusal(e: server::ServerError) -> EngineRefusal {
    match e {
        server::ServerError::Busy { endpoint, model } => {
            busy(format!("endpoint `{endpoint}` is serving `{model}` for a running dispatch"), "retry when it finishes")
        }
        other => refuse(other.client_code(), other.to_string()),
    }
}

/// (#3504) A refusal with its code, or a queued wait its run's stop ended: a stop is not a refusal, so no code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotResident {
    Refused(EngineRefusal),
    Stopped(String),
}

impl From<EngineRefusal> for NotResident {
    fn from(refusal: EngineRefusal) -> Self {
        NotResident::Refused(refusal)
    }
}

impl NotResident {
    /// The code `dispatch.error` carries; `None` for a stopped wait.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            NotResident::Refused(r) => Some(r.code),
            NotResident::Stopped(_) => None,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            NotResident::Refused(r) => &r.message,
            NotResident::Stopped(why) => why,
        }
    }

    /// As the dispatch's error: a refusal stays readable by [`refusal_code`].
    pub fn into_error(self) -> anyhow::Error {
        match self {
            NotResident::Refused(r) => anyhow::Error::from(r),
            NotResident::Stopped(why) => anyhow::anyhow!(why),
        }
    }
}

/// (#3504) This machine's `fleet.busy_policy`, bounded by the dispatch's timeout; `caller`'s stop ends the wait.
pub struct BusyWait<'a> {
    pub policy: BusyPolicy,
    /// `None` for a timeout of `0`: unbounded on a darkmux bound.
    pub bound: Option<Duration>,
    pub caller: BudgetCaller<'a>,
}

impl<'a> BusyWait<'a> {
    /// An unknown policy value never reaches here: every dispatching preflight refuses it (contract 9).
    pub fn configured(timeout_secs: u64, caller: BudgetCaller<'a>) -> Self {
        BusyWait {
            policy: darkmux_types::config_access::fleet_busy_policy().unwrap_or(BusyPolicy::Refuse),
            bound: (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs)),
            caller,
        }
    }
}

/// Every wait [`prepare`] makes goes through one, so none is unbounded or deaf to a stop, and together
/// they never outlast the timeout.
pub(crate) struct Patience<'a> {
    /// Sleep up to the span, ending early at a stop; the milliseconds slept.
    sleep: &'a dyn Fn(Duration) -> u64,
    stop: &'a dyn Fn() -> Option<String>,
    bound_ms: Option<u64>,
    waited_ms: Cell<u64>,
}

impl<'a> Patience<'a> {
    pub(crate) fn new(sleep: &'a dyn Fn(Duration) -> u64, stop: &'a dyn Fn() -> Option<String>, bound: Option<Duration>) -> Self {
        Patience { sleep, stop, bound_ms: bound.map(|b| b.as_millis() as u64), waited_ms: Cell::new(0) }
    }

    fn waited(&self) -> u64 {
        self.waited_ms.get()
    }

    fn sleep(&self, span: Duration) -> u64 {
        let left = self.bound_ms.map_or(u64::MAX, |b| b.saturating_sub(self.waited()));
        if left == 0 {
            return 0;
        }
        let slept = (self.sleep)(span.min(Duration::from_millis(left)));
        self.waited_ms.set(self.waited().saturating_add(slept));
        slept
    }

    fn spent(&self) -> Option<u64> {
        self.bound_ms.filter(|b| self.waited() >= *b)
    }

    /// The wait's end, when it has one: the run's stop, or `busy` on
    /// `waiting_on` once the dispatch has waited its timeout.
    fn ended(&self, model: &str, waiting_on: &str) -> Option<NotResident> {
        if let Some(why) = (self.stop)() {
            return Some(stopped_waiting(model, &why));
        }
        self.spent().map(|bound| NotResident::Refused(still_busy(waiting_on, bound)))
    }
}

fn stopped_waiting(model: &str, why: &str) -> NotResident {
    NotResident::Stopped(format!("darkmux dispatch: stopped waiting for `{model}` ({why}); nothing was started or evicted"))
}

fn still_busy(waiting_on: &str, bound_ms: u64) -> EngineRefusal {
    busy(
        waiting_on.to_string(),
        &format!(
            "still busy after waiting {}, this dispatch's timeout, so retry when it finishes",
            crate::budget::human_duration(bound_ms / 1000)
        ),
    )
}

/// After the first, at a start's own cadence (`server::ensure`'s `Progress::Waiting`).
const LOADING_EVERY: Duration = Duration::from_secs(10);

/// (#3504) How often a queued dispatch says it still waits: a CLI line and
/// a `dispatch.queue.wait` record, so the wait never looks like a stall.
pub const QUEUED_EVERY: Duration = Duration::from_secs(20);
/// Each try re-reads the leases and records, so it is not a tight loop.
const QUEUE_RETRY: Duration = Duration::from_secs(5);

/// (#3574) Decided once by [`decide_own`] before `dispatch.start`, so records, request and refusal
/// all name the same server.
#[derive(Debug, Default)]
pub enum OwnRoute {
    /// rec's own server has no bearing: darkmux's own server serves.
    #[default]
    Free,
    /// rec's own server serves the model: an external engine, with no
    /// engine record, lease or reservation, and no memory budget.
    Reuse(RecsOwnServer),
    /// The dispatch is refused, after its `dispatch.start`.
    Refused(EngineRefusal),
}

/// (#3574) rec's own server's chat URL and local key; `Debug` leaves the key out.
pub struct RecsOwnServer {
    pub chat_url: String,
    key: String,
}

impl std::fmt::Debug for RecsOwnServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecsOwnServer").field("chat_url", &self.chat_url).finish_non_exhaustive()
    }
}

impl RecsOwnServer {
    pub(crate) fn new(chat_url: String, key: String) -> Self {
        Self { chat_url, key }
    }

    pub fn auth_header(&self) -> (String, String) {
        ("Authorization".to_string(), format!("Bearer {}", self.key))
    }
}

impl OwnRoute {
    /// rec's own server's `chat_url` when reused, so the request and every route label name that server.
    pub fn routed(&self, target: &crate::target::Target) -> crate::target::Target {
        let mut routed = target.clone();
        if let OwnRoute::Reuse(own) = self {
            routed.chat_url = own.chat_url.clone();
        }
        routed
    }

    /// The auth headers the dispatch sends: rec's key when its server is
    /// reused, else `theirs` (the endpoint's own).
    pub fn auth(&self, theirs: Vec<(String, String)>) -> Vec<(String, String)> {
        match self {
            OwnRoute::Reuse(own) => vec![own.auth_header()],
            _ => theirs,
        }
    }

    /// How [`prepare`] ends when this decided it: nothing to make resident
    /// for a reuse, the refusal for a refusal; `None` to go on.
    fn settled(&self) -> Option<Result<(), NotResident>> {
        match self {
            OwnRoute::Free => None,
            OwnRoute::Reuse(_) => Some(Ok(())),
            OwnRoute::Refused(r) => Some(Err(NotResident::Refused(r.clone()))),
        }
    }

    fn announced(self) -> Self {
        if let OwnRoute::Reuse(own) = &self {
            darkmux_types::diag_eprintln!(
                "darkmux dispatch: rec's own server already serves this model; sending to {} (darkmux does not manage it)",
                own.chat_url
            );
        }
        self
    }
}

/// (#3574) `Free` for any model not on Flint; a lab session never reuses.
pub fn decide_own(target: &crate::target::Target, session: &darkmux_types::session_id::SessionId) -> OwnRoute {
    if target.kind != EndpointKind::Managed(ManagedBackend::Flint) {
        return OwnRoute::Free;
    }
    let lab = darkmux_flow::is_lab_session(Some(&session.wire()));
    decide_own_with(target, &Dirs::under_home(), &Rec::installed(), lab).announced()
}

/// An engine darkmux cannot plan for stays `Free`, for [`prepare`] to refuse after `dispatch.start`.
pub(crate) fn decide_own_with(target: &crate::target::Target, dirs: &Dirs, engine: &dyn ServerEngine, lab: bool) -> OwnRoute {
    let endpoint = target.endpoint.named_id().unwrap_or_default().to_string();
    if engine.plan(&endpoint, target.endpoint.port.unwrap_or_default(), &target.model).is_err() {
        return OwnRoute::Free;
    }
    let own = match engine.own_server() {
        Ok(own) => own,
        Err(refusal) => return OwnRoute::Refused(refusal),
    };
    let decided = flint::own_server_use(own.as_ref(), &target.model, server::running(dirs, &endpoint).as_ref());
    own_route(if lab { decided.for_lab() } else { decided }, engine)
}

/// The route a decision gives, rec's key read for a reuse
/// (`engine_unavailable` when it cannot be).
fn own_route(decided: flint::OwnServerUse, engine: &dyn ServerEngine) -> OwnRoute {
    match decided {
        flint::OwnServerUse::Free => OwnRoute::Free,
        flint::OwnServerUse::Reuse { chat_url } => match engine.own_server_key() {
            Ok(key) => OwnRoute::Reuse(RecsOwnServer::new(chat_url, key)),
            Err(refusal) => OwnRoute::Refused(refusal),
        },
        flint::OwnServerUse::Refuse { address, why, remedy } => {
            OwnRoute::Refused(refuse(ClientCode::EngineInUse, flint::own_server_refusal(&address, &why, remedy)))
        }
    }
}

/// The model resident and answering; holds the dispatch's lease on it.
pub struct EngineReady {
    pub record: EngineRecord,
    pub started: bool,
    _lease: LeaseGuard,
}

impl EngineReady {
    /// Read now, as the dispatch starts.
    pub fn served(&self) -> ServedModel {
        ServedModel::of(&self.record)
    }
}

pub fn is_engine_server(target: &crate::target::Target) -> bool {
    target.kind.starts_servers()
}

pub(crate) trait ServerEngine {
    /// The command for `model` on `endpoint`, refused with the code an app
    /// branches on (`engine_unavailable` for an engine darkmux cannot run).
    fn plan(&self, endpoint: &str, port: u16, model: &darkmux_types::ProfileModel) -> Result<ServerSpec, EngineRefusal>;
    /// Never less than the start commits; `None` when the install gives nothing to price it from.
    fn memory_need(&self, model: &darkmux_types::ProfileModel) -> Option<u64>;
    /// What the engine says of a server it started itself (not darkmux),
    /// when one is up and it allows only one.
    fn own_server(&self) -> Result<Option<flint::OwnServer>, EngineRefusal>;
    /// (#3574) The key that server asks of a request, read only when a
    /// dispatch reuses it, and never logged.
    fn own_server_key(&self) -> Result<String, EngineRefusal>;
}

fn unavailable(e: anyhow::Error) -> EngineRefusal {
    refuse(ClientCode::EngineUnavailable, format!("{e:#}"))
}

impl ServerEngine for Tensorfold {
    fn plan(&self, endpoint: &str, port: u16, model: &darkmux_types::ProfileModel) -> Result<ServerSpec, EngineRefusal> {
        let version = self.verified_version().map_err(unavailable)?;
        // A flag the installed engine does not take would only fail the start later.
        if !model.engine_args.is_empty() {
            let flags = self.serve_flags().map_err(|e| unavailable(e.context("reading the flags its `serve` takes")))?;
            flags.check(&model.engine_args).map_err(|why| refuse(ClientCode::ModelStartFailed, format!("engine_args: {why}")))?;
        }
        self.serve_spec(endpoint, port, model, version).map_err(|e| refuse(ClientCode::ModelStartFailed, format!("{e:#}")))
    }
    /// Weights and floor, priced with the KV cache Tensorfold reserves for the context, and its drafter.
    fn memory_need(&self, model: &darkmux_types::ProfileModel) -> Option<u64> {
        let (info, n_ctx) = (self.info(&model.id).ok()?, model.require_n_ctx().ok()?);
        Some(tensorfold::conservative_commitment(info, n_ctx, tensorfold::has_drafter(&model.engine_args)))
    }
    /// Tensorfold runs as many servers as it is asked for.
    fn own_server(&self) -> Result<Option<flint::OwnServer>, EngineRefusal> {
        Ok(None)
    }
    /// Never asked: Tensorfold has no server of its own to reuse.
    fn own_server_key(&self) -> Result<String, EngineRefusal> {
        Err(refuse(ClientCode::EngineUnavailable, "Tensorfold has no server of its own"))
    }
}

/// (#3453) rec's Flint: paths from rec's own install, verified release only.
impl ServerEngine for Rec {
    /// (#1135) A profile asking more context than the manifest states is refused before a server starts.
    fn plan(&self, endpoint: &str, port: u16, model: &darkmux_types::ProfileModel) -> Result<ServerSpec, EngineRefusal> {
        let version = self.verified_version().map_err(unavailable)?;
        let n_ctx = model.require_n_ctx().map_err(unavailable)?;
        darkmux_gestalt::refuse_beyond_limit(&model.id, n_ctx, self.context_limit(&model.id))
            .map_err(|e| refuse(ClientCode::ModelStartFailed, e.to_string()))?;
        self.serve_spec(endpoint, port, model, &version).map_err(unavailable)
    }
    /// rec says nothing of a model's memory, so the weights on disk are priced with a margin and the cache.
    fn memory_need(&self, model: &darkmux_types::ProfileModel) -> Option<u64> {
        let weights = self.model_dir(&model.id).ok().and_then(|d| flint::weights_bytes(&d))?;
        Some(flint::conservative_commitment(weights, model.require_n_ctx().ok()?))
    }
    fn own_server(&self) -> Result<Option<flint::OwnServer>, EngineRefusal> {
        Rec::own_server(self).map_err(unavailable)
    }
    /// `rec auth token`; a failure names the command, never what it printed.
    fn own_server_key(&self) -> Result<String, EngineRefusal> {
        self.auth_token().map_err(unavailable)
    }
}

/// Read off the error's chain, or off a crew-of-one run's error ([`RefusedRun`]).
pub fn refusal_code(err: &anyhow::Error) -> Option<&'static str> {
    err.chain().find_map(|e| {
        e.downcast_ref::<EngineRefusal>().map(|r| r.code).or_else(|| e.downcast_ref::<RefusedRun>().map(|r| r.code))
    })
}

/// (#3505) The step graph hands a crew-of-one error back as text, so the code rides beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedRun {
    pub code: &'static str,
    pub text: String,
}

impl std::fmt::Display for RefusedRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for RefusedRun {}

/// Refusal codes of crew-of-one dispatches between their step and the run,
/// by session.
fn stashed() -> &'static std::sync::Mutex<std::collections::HashMap<String, &'static str>> {
    static STASH: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, &'static str>>> =
        std::sync::OnceLock::new();
    STASH.get_or_init(Default::default)
}

/// (#3505) Keep `err`'s refusal code for `session`'s run to read back
/// ([`take_refusal`]); nothing when `err` carries none.
pub(crate) fn stash_refusal(session: &darkmux_types::session_id::SessionId, err: &anyhow::Error) {
    if let Some(code) = refusal_code(err) {
        stashed().lock().unwrap_or_else(|p| p.into_inner()).insert(session.wire(), code);
    }
}

/// (#3505) The refusal code stashed for `session`, removed.
pub(crate) fn take_refusal(session: &darkmux_types::session_id::SessionId) -> Option<&'static str> {
    stashed().lock().unwrap_or_else(|p| p.into_inner()).remove(&session.wire())
}

/// `None` when rec's own server serves it, as `own` says. See DESIGN.md, "Engine servers darkmux starts".
pub fn prepare(
    target: &crate::target::Target,
    own: &OwnRoute,
    wait: &BusyWait<'_>,
    note: &mut dyn FnMut(Note, DispatchModelPayload),
) -> Result<Option<EngineReady>, NotResident> {
    if let Some(settled) = own.settled() {
        return settled.map(|()| None);
    }
    let (dirs, bounds) = (Dirs::under_home(), server::Bounds::default());
    let engine: Box<dyn ServerEngine> = match target.kind {
        EndpointKind::Managed(ManagedBackend::Tensorfold) => Box::new(Tensorfold::installed()),
        EndpointKind::Managed(ManagedBackend::Flint) => Box::new(Rec::installed()),
        EndpointKind::Managed(_) | EndpointKind::Unmanaged => {
            return Err(NotResident::Refused(refuse(ClientCode::ModelStartFailed, "darkmux starts no server for this model's endpoint")))
        }
    };
    let base = queue_payload(target);
    with_machine(wait.caller.profiles_file, |machine| {
        crate::budget::with_env(|env| {
            let mut attempt =
                |patience: &Patience<'_>, note: &mut dyn FnMut(Note, DispatchModelPayload)| prepare_with(target, &dirs, engine.as_ref(), bounds, machine, patience, note);
            wait_while_busy(wait, env, &base, &mut attempt, note)
        })
    })
    .map(Some)
}

#[cfg(test)]
thread_local! {
    /// A test's stand-in for this machine in [`prepare`], never priced against the host. Thread-local:
    /// [`prepare`] runs on the dispatching thread.
    static TEST_MACHINE: std::cell::RefCell<Option<std::rc::Rc<dyn Machine>>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` with `machine` standing in for [`ThisMachine`] in [`prepare`] on
/// this thread.
#[cfg(test)]
pub(crate) fn with_test_machine<T>(machine: std::rc::Rc<dyn Machine>, f: impl FnOnce() -> T) -> T {
    TEST_MACHINE.with(|m| *m.borrow_mut() = Some(machine));
    let out = f();
    TEST_MACHINE.with(|m| *m.borrow_mut() = None);
    out
}

/// Run `f` with the machine [`prepare`] decides against: this one, or a
/// test's stand-in ([`with_test_machine`]).
fn with_machine<T>(profiles_file: Option<&str>, f: impl FnOnce(&dyn Machine) -> T) -> T {
    #[cfg(test)]
    if let Some(machine) = TEST_MACHINE.with(|m| m.borrow().clone()) {
        return f(&*machine);
    }
    f(&ThisMachine { profiles_file })
}

fn queue_payload(target: &crate::target::Target) -> DispatchModelPayload {
    use darkmux_types::config_enum::ConfigEnum;
    DispatchModelPayload {
        engine: match target.kind {
            EndpointKind::Managed(b) => b.token().to_string(),
            EndpointKind::Unmanaged => String::new(),
        },
        endpoint: target.endpoint.named_id().unwrap_or_default().to_string(),
        model: target.model.id.clone(),
        ..Default::default()
    }
}

/// One try at making the model resident, waiting only as its [`Patience`]
/// allows and reporting through the note it is given.
type Attempt<'a, T> = dyn FnMut(&Patience<'_>, &mut dyn FnMut(Note, DispatchModelPayload)) -> Result<T, NotResident> + 'a;

/// (#3504) Retries while `busy` under `queue`, until not busy, the bound passes, or the run is stopped.
fn wait_while_busy<T>(
    wait: &BusyWait<'_>,
    env: &dyn BudgetEnv,
    base: &DispatchModelPayload,
    attempt: &mut Attempt<'_, T>,
    note: &mut dyn FnMut(Note, DispatchModelPayload),
) -> Result<T, NotResident> {
    let sleep = |span: Duration| crate::budget::sleep_sliced(env, span, &wait.caller);
    let stop = || env.stop_reason(&wait.caller);
    let patience = Patience::new(&sleep, &stop, wait.bound);
    let mut q = Waiting { wait, env, base, patience: &patience, said_at: None };
    loop {
        if let Some(stopped) = q.stopped() {
            return Err(stopped);
        }
        let refusal = match q.try_once(attempt, note) {
            Ok(done) => return done,
            Err(busy) => busy,
        };
        let waiting_on = refusal.waiting_on.unwrap_or(refusal.message);
        if let Some(timed_out) = q.timed_out(&waiting_on) {
            return Err(timed_out);
        }
        q.say_if_due(waiting_on, note);
        q.sleep();
    }
}

struct Waiting<'a> {
    wait: &'a BusyWait<'a>,
    env: &'a dyn BudgetEnv,
    base: &'a DispatchModelPayload,
    /// The dispatch's whole wait: this queue's, and its tries' own.
    patience: &'a Patience<'a>,
    /// When it last said it waits (milliseconds waited); `None` before the
    /// first.
    said_at: Option<u64>,
}

impl Waiting<'_> {
    /// Its run's stop, seen after it has waited: nothing is tried after it.
    fn stopped(&self) -> Option<NotResident> {
        let why = self.env.stop_reason(&self.wait.caller).filter(|_| self.patience.waited() > 0)?;
        Some(stopped_waiting(&self.base.model, &why))
    }

    /// `Err` with the busy refusal when the try should be waited out. A wait that ends says so before
    /// the try's own records.
    fn try_once<T>(
        &self,
        attempt: &mut Attempt<'_, T>,
        note: &mut dyn FnMut(Note, DispatchModelPayload),
    ) -> Result<Result<T, NotResident>, EngineRefusal> {
        let mut resumed = self.said_at.is_none();
        let tried = attempt(self.patience, &mut |n, p| {
            if !resumed {
                resumed = true;
                self.resume(note);
            }
            note(n, p)
        });
        match tried {
            Err(NotResident::Refused(r)) if r.code == "busy" && self.wait.policy == BusyPolicy::Queue => Err(r),
            done => {
                if !resumed {
                    self.resume(note);
                }
                Ok(done)
            }
        }
    }

    fn resume(&self, note: &mut dyn FnMut(Note, DispatchModelPayload)) {
        self.env.say(&format!(
            "darkmux dispatch: `{}` is no longer waiting after {}; going on",
            self.base.model,
            crate::budget::human_duration(self.patience.waited() / 1000)
        ));
        note(Note::Resumed, DispatchModelPayload { elapsed_ms: Some(self.patience.waited()), ..self.base.clone() });
    }

    fn timed_out(&self, waiting_on: &str) -> Option<NotResident> {
        self.patience.spent().map(|bound| NotResident::Refused(still_busy(waiting_on, bound)))
    }

    /// The `queued` line and a `dispatch.queue.wait` record, when the wait
    /// starts and every [`QUEUED_EVERY`] after.
    fn say_if_due(&mut self, waiting_on: String, note: &mut dyn FnMut(Note, DispatchModelPayload)) {
        let (every, waited) = (QUEUED_EVERY.as_millis() as u64, self.patience.waited());
        if self.said_at.is_some_and(|at| waited < at + every) {
            return;
        }
        self.env.say(&queued_line(&waiting_on, waited, self.patience.bound_ms, &self.wait.caller));
        note(
            Note::Queued,
            DispatchModelPayload {
                elapsed_ms: Some(waited),
                waiting_on: Some(waiting_on),
                wait_bound_ms: self.patience.bound_ms,
                ..self.base.clone()
            },
        );
        self.said_at = Some(waited);
    }

    /// Sleep to the next try, the next line or the bound, whichever is
    /// first, recording the pause.
    fn sleep(&mut self) {
        let every = QUEUED_EVERY.as_millis() as u64;
        let next_line = self.said_at.map_or(every, |at| at + every).saturating_sub(self.patience.waited());
        let span = (QUEUE_RETRY.as_millis() as u64).min(next_line).max(1);
        let slept = self.patience.sleep(Duration::from_millis(span));
        self.env.paused(slept);
    }
}

/// The `queued` line: what the dispatch waits on, for how long so far and
/// at most, and how to end the wait.
fn queued_line(waiting_on: &str, waited_ms: u64, bound_ms: Option<u64>, caller: &BudgetCaller<'_>) -> String {
    let human = |ms: u64| crate::budget::human_duration(ms / 1000);
    let most = match bound_ms {
        Some(b) => format!("waiting up to {} (its timeout)", human(b)),
        None => "waiting with no bound (its timeout is 0)".to_string(),
    };
    let stop = match caller.session.mission_id() {
        Some(mid) => format!("Ctrl-C or `darkmux mission abort {mid}` ends the wait"),
        None => "Ctrl-C ends the wait".to_string(),
    };
    format!(
        "darkmux dispatch: queued: {waiting_on}. fleet.busy_policy is `queue`, so the dispatch is {most}, {} so far; \
         nothing it needs is evicted while another dispatch holds it. {stop}, starting nothing.",
        human(waited_ms)
    )
}

/// So a test never reads the real memory or touches the real LM Studio.
pub(crate) trait Machine {
    /// Bytes the OS could hand out now, reclaimable cache included.
    fn reclaimable(&self) -> Option<u64>;
    /// (#3450) The memory darkmux's server `pid` holds: its whole group's
    /// footprint ([`server::memory`]), the figure the ledger shows.
    fn footprint(&self, pid: u32) -> Option<u64>;
    /// darkmux's own (`darkmux:`) LM Studio residents.
    fn lmstudio_residents(&self) -> Vec<String>;
    fn lmstudio_unload(&self, identifier: &str) -> anyhow::Result<()>;
    /// Served model names every OTHER darkmux dispatch is using: other
    /// processes', and other dispatches' in this one (#2663), never `own`'s.
    fn leased(&self, own: &LeaseGuard) -> Vec<String>;
    /// The machine's memory, for a model that could never fit.
    fn capacity(&self) -> Option<u64>;
    /// (#3509) Memory starts still paging in reserve; not `replacing`'s, a server this decision stops.
    fn reserved(&self, replacing: Option<u32>) -> u64 {
        let servers = residency_reservation::Servers { alive: &server::process_alive, footprint: &|pid| self.footprint(pid) };
        residency_reservation::reserved_except(replacing, &servers)
    }
    /// (#3507) The standing utility binding's LM Studio identifier, held like
    /// a leased model: never evicted to make room.
    fn utility(&self) -> Option<String> {
        None
    }
    /// The machine's memory pressure now
    /// ([`darkmux_types::memory_pressure`]); `None` when it reads none.
    fn pressure(&self) -> Option<darkmux_platform::MemoryPressure> {
        None
    }
    /// `runtime.memory.pressure_gate`: the pressure at which a start or
    /// load is refused.
    fn pressure_gate(&self) -> darkmux_types::config::PressureGate {
        darkmux_types::config::PressureGate::Warning
    }
}

/// (#3509) A server answers before its weights page in, so its reservation lasts until the footprint
/// reaches the need, at most this long; an LM Studio load has the same bound.
pub(crate) const SETTLE_BOUND: Duration = Duration::from_secs(120);
pub(crate) struct ThisMachine<'a> {
    /// The registry the dispatch resolved from, for its utility binding.
    pub(crate) profiles_file: Option<&'a str>,
}

impl Machine for ThisMachine<'_> {
    fn utility(&self) -> Option<String> {
        crate::concurrent_dispatch::standing_utility_binding(self.profiles_file)
    }
    fn reclaimable(&self) -> Option<u64> {
        darkmux_types::residency_lock::reclaimable_bytes()
    }
    fn footprint(&self, pid: u32) -> Option<u64> {
        server::memory(pid)
    }
    fn lmstudio_residents(&self) -> Vec<String> {
        darkmux_profiles::engine::lmstudio()
            .loaded()
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.identifier)
            .filter(|id| darkmux_gestalt::is_darkmux_owned(id))
            .collect()
    }
    fn lmstudio_unload(&self, identifier: &str) -> anyhow::Result<()> {
        darkmux_profiles::engine::lmstudio()
            .unload(identifier)
            .or_else(|e| if darkmux_profiles::engine::is_not_resident(&e) { Ok(()) } else { Err(e) })
    }
    fn leased(&self, own: &LeaseGuard) -> Vec<String> {
        own.all_live_leased_models()
    }
    fn capacity(&self) -> Option<u64> {
        darkmux_platform::current().ram_installed_bytes()
    }
    fn pressure(&self) -> Option<darkmux_platform::MemoryPressure> {
        darkmux_types::memory_pressure::read()
    }
    fn pressure_gate(&self) -> darkmux_types::config::PressureGate {
        darkmux_types::memory_pressure::configured_gate()
    }
}

/// Asked under the residency lock before any memory arithmetic or eviction, so a wrong price ends as a
/// refusal that frees nothing.
pub(crate) fn refuse_under_pressure(machine: &dyn Machine) -> Result<(), EngineRefusal> {
    match darkmux_types::memory_pressure::refuses_start(machine.pressure_gate(), machine.pressure().as_ref()) {
        Some(why) => Err(refuse(ClientCode::MemoryInUse, format!("{why}; retry once memory is free"))),
        None => Ok(()),
    }
}

/// [`prepare`]'s one try, against the directories, engine, bounds and
/// machine it is given.
pub(crate) fn prepare_with(
    target: &crate::target::Target,
    dirs: &Dirs,
    engine: &dyn ServerEngine,
    bounds: server::Bounds,
    machine: &dyn Machine,
    patience: &Patience<'_>,
    note: &mut dyn FnMut(Note, DispatchModelPayload),
) -> Result<EngineReady, NotResident> {
    let endpoint = target.endpoint.named_id().unwrap_or_default().to_string();
    let port = target.endpoint.port.unwrap_or_default();
    let spec = engine.plan(&endpoint, port, &target.model)?;
    refuse_engines_own_server(engine, dirs, &endpoint, &target.model)?;
    // (#3504) No lease until this dispatch decides to run: every Flint server answers `flint`, so a
    // waiter's lease would pin them all.
    let lease = LeaseGuard::acquire();
    let start = Start { spec: &spec, need: engine.memory_need(&target.model), dirs, bounds, machine, lease: &lease, patience };
    let (record, started) = start.darkmuxs(&endpoint, note)?;
    Ok(EngineReady { record, started, _lease: lease })
}

struct Start<'a> {
    spec: &'a ServerSpec,
    need: Option<u64>,
    dirs: &'a Dirs,
    bounds: server::Bounds,
    machine: &'a dyn Machine,
    lease: &'a LeaseGuard,
    patience: &'a Patience<'a>,
}

impl Start<'_> {
    /// A reuse decides nothing about memory and takes no residency lock. (#3511) A server lost after being
    /// judged reusable is started below, through the memory decision.
    fn darkmuxs(&self, endpoint: &str, note: &mut dyn FnMut(Note, DispatchModelPayload)) -> Result<(EngineRecord, bool), NotResident> {
        let served = std::slice::from_ref(&self.spec.served_name);
        if server::running(self.dirs, endpoint).is_some_and(|r| r.argv == self.spec.argv) {
            write_lease(self.lease, &self.spec.served_name)?;
            let endpoint_lock = self.endpoint_lock(note)?;
            if let Some(record) = self.reuse(&endpoint_lock)? {
                drop(endpoint_lock);
                let _ = self.lease.mark_loaded(served);
                return Ok((record, false));
            }
        }
        let (record, started) = self.server(note)?;
        let _ = self.lease.mark_loaded(served);
        Ok((record, started))
    }

    /// (#3509) Decided under the residency lock then the endpoint's ([`Self::locks`]), so a start made in
    /// between is reused or refused `busy`. The residency lock is never held across a wait or past the spawn.
    fn server(&self, note: &mut dyn FnMut(Note, DispatchModelPayload)) -> Result<(EngineRecord, bool), NotResident> {
        self.refuse_another_commands_held_server()?;
        let files = server::files_to_load(self.spec);
        loop {
            let (machine_lock, endpoint_lock) = self.locks(note)?;
            match self.under(machine_lock, &endpoint_lock, note)? {
                Some((record, true)) => return Ok((server::with_loaded_files(self.dirs, record, files), true)),
                Some(reused) => return Ok(reused),
                None => {}
            }
        }
    }

    /// While another holds the endpoint's lock, the residency lock is let go before waiting for it.
    fn locks(
        &self,
        note: &mut dyn FnMut(Note, DispatchModelPayload),
    ) -> Result<(darkmux_types::residency_lock::ResidencyLock, darkmux_types::flock::FlockGuard), NotResident> {
        loop {
            self.refuse_another_commands_held_server()?;
            let machine_lock = residency_lock()?;
            if let Some(endpoint_lock) = server::try_endpoint_lock(self.dirs, &self.spec.endpoint).map_err(server_refusal)? {
                return Ok((machine_lock, endpoint_lock));
            }
            drop(machine_lock);
            drop(self.endpoint_lock(note)?);
        }
    }

    /// Never waited for blind: asked again every poll until free, `busy`, the timeout, or the run's stop (#3522).
    fn endpoint_lock(&self, note: &mut dyn FnMut(Note, DispatchModelPayload)) -> Result<darkmux_types::flock::FlockGuard, NotResident> {
        let (spec, began) = (self.spec, self.patience.waited());
        let mut said_at: Option<u64> = None;
        loop {
            if let Some(lock) = server::try_endpoint_lock(self.dirs, &spec.endpoint).map_err(server_refusal)? {
                return Ok(lock);
            }
            let current = server::running_now(self.dirs, &spec.endpoint);
            self.refuse_held(current.as_ref())?;
            let starting = current.is_some_and(|r| r.argv == spec.argv);
            let waiting_on = if starting {
                format!("endpoint `{}` is starting `{}` for another dispatch", spec.endpoint, spec.model)
            } else {
                format!("another dispatch is deciding what endpoint `{}` serves", spec.endpoint)
            };
            if let Some(ended) = self.patience.ended(&spec.model, &waiting_on) {
                return Err(ended);
            }
            let waited = self.patience.waited() - began;
            if starting && waited > 0 && said_at.is_none_or(|at| waited >= at + LOADING_EVERY.as_millis() as u64) {
                said_at = Some(waited);
                note(Note::Loading, DispatchModelPayload { elapsed_ms: Some(waited), ..self.payload() })
            }
            self.patience.sleep(self.bounds.poll);
        }
    }

    /// Read without any lock, so it answers at once however long a start in flight holds the endpoint.
    fn refuse_another_commands_held_server(&self) -> Result<(), EngineRefusal> {
        self.refuse_held(server::running_now(self.dirs, &self.spec.endpoint).as_ref())
    }

    /// [`Self::refuse_another_commands_held_server`], given the server.
    fn refuse_held(&self, current: Option<&EngineRecord>) -> Result<(), EngineRefusal> {
        let Some(other) = current.filter(|r| r.argv != self.spec.argv) else { return Ok(()) };
        refuse_a_held_server(Some(other), &held_now(self.machine, self.lease), &self.spec.endpoint)
    }

    /// What no room could help: a held server on the endpoint, or a port something else has: #3731.
    fn refuse_before_evicting(&self, current: Option<&EngineRecord>, leased: &[String]) -> Result<(), EngineRefusal> {
        refuse_a_held_server(current, leased, &self.spec.endpoint)?;
        server::refuse_taken_port(self.spec, self.dirs, current).map_err(server_refusal)
    }

    /// What every `dispatch.model.*` record of this start names.
    fn payload(&self) -> DispatchModelPayload {
        DispatchModelPayload {
            engine: self.spec.engine.clone(),
            endpoint: self.spec.endpoint.clone(),
            model: self.spec.model.clone(),
            ..Default::default()
        }
    }

    /// `None` to take the locks and decide again: a same-command server was found unhealthy and stopped.
    fn under(
        &self,
        machine_lock: darkmux_types::residency_lock::ResidencyLock,
        endpoint_lock: &darkmux_types::flock::FlockGuard,
        note: &mut dyn FnMut(Note, DispatchModelPayload),
    ) -> Result<Option<(EngineRecord, bool)>, EngineRefusal> {
        let (spec, dirs, bounds, machine, lease) = (self.spec, self.dirs, self.bounds, self.machine, self.lease);
        let endpoint = spec.endpoint.as_str();
        let held = |r: &EngineRecord| held_now(machine, lease).contains(&server::served_name(r));
        let current = server::running(dirs, endpoint);
        if current.as_ref().is_some_and(|r| r.argv == spec.argv) {
            // Started by another dispatch since this one looked: reuse it.
            drop(machine_lock);
            write_lease(lease, &spec.served_name)?;
            return self.reuse(endpoint_lock).map(|reused| reused.map(|record| (record, false)));
        }
        let leased = held_now(machine, lease);
        self.refuse_before_evicting(current.as_ref(), &leased)?;
        let room = Room { need: self.need, replacing: current.as_ref(), endpoint, leased: &leased, lease };
        let (need, evicted) = room_unless_pressed(&room, dirs, bounds, machine)?;
        // Decided: the lease, and what the start needs, reserved apart from it.
        write_lease(lease, &spec.served_name)?;
        let mut reserved = Some(reserve(need, &spec.served_name)?);
        let base = self.payload();
        let replacing = current.as_ref().map(|r| r.model.clone());
        let mut machine_lock = Some(machine_lock);
        let mut progress = |p: Progress| {
            if matches!(p, Progress::Spawned) {
                // The memory is the server's from here: bound to it before
                // the lock goes, so no decision reads the start uncounted.
                reserved = reserved.take().map(|r| bound_to_server(r, dirs, endpoint, bounds));
                machine_lock.take();
            }
            report(p, &base, &replacing, &evicted, note)
        };
        // While the server starts, the machine's pressure is read at every
        // poll: critical stops this start's own server and refuses.
        let gate = machine.pressure_gate();
        let watch = || darkmux_types::memory_pressure::stops_start(gate, machine.pressure().as_ref());
        // A start that fails ends its reservation with `reserved`.
        let ensured = server::ensure_watched(spec, dirs, bounds, &held, &mut progress, endpoint_lock, &watch).map_err(server_refusal)?;
        let started = matches!(ensured, server::Ensured::Started(_));
        if let Some(reserved) = reserved.filter(|_| started) {
            leave_settling(reserved);
        }
        Ok(Some((ensured.record().clone(), started)))
    }

    /// `None`, the lease withdrawn, when the server was found unhealthy and stopped.
    fn reuse(&self, endpoint_lock: &darkmux_types::flock::FlockGuard) -> Result<Option<EngineRecord>, EngineRefusal> {
        let (spec, machine, lease) = (self.spec, self.machine, self.lease);
        let held = |r: &EngineRecord| held_now(machine, lease).contains(&server::served_name(r));
        let reused = server::reuse_locked(spec, self.dirs, self.bounds, &held, &mut |_| {}, endpoint_lock).map_err(server_refusal)?;
        if reused.is_none() {
            let _ = lease.write(&[]);
        }
        Ok(reused)
    }
}

/// A start no other decision counts would be admitted beside one it does not fit with.
fn reserve(need: u64, served_name: &str) -> Result<Reserved, EngineRefusal> {
    Reserved::begin(need).map_err(|e| {
        refuse(
            ClientCode::ModelStartFailed,
            format!(
                "could not record the memory `{served_name}` is about to take ({e:#}), so another start could be \
                 admitted beside it; check that darkmux's home is writable"
            ),
        )
    })
}

/// Lasts while that server's memory pages in, [`SETTLE_BOUND`] at the longest, whatever becomes of this dispatch.
fn bound_to_server(mut reserved: Reserved, dirs: &Dirs, endpoint: &str, bounds: server::Bounds) -> Reserved {
    if let Ok(Some(rec)) = engine_record::read_in(&dirs.records, endpoint) {
        let longest = (bounds.start + SETTLE_BOUND).as_millis() as u64;
        let _ = reserved.bind_server(rec.pid, rec.start_stamp, residency_reservation::now_ms().saturating_add(longest));
    }
    reserved
}

/// What has not paged in stays reserved for [`SETTLE_BOUND`] at the longest, left to the server.
fn leave_settling(mut reserved: Reserved) {
    let _ = reserved.settle_by(residency_reservation::now_ms().saturating_add(SETTLE_BOUND.as_millis() as u64));
    reserved.leave_to_server();
}

fn residency_lock() -> Result<darkmux_types::residency_lock::ResidencyLock, EngineRefusal> {
    darkmux_types::residency_lock::acquire().map_err(|e| {
        refuse(ClientCode::ModelStartFailed, format!("could not take darkmux's residency lock ({e:#}); check that darkmux's home is writable"))
    })
}

/// One a running dispatch uses is never replaced under it; refused before anything is evicted.
fn refuse_a_held_server(current: Option<&EngineRecord>, leased: &[String], endpoint: &str) -> Result<(), EngineRefusal> {
    match current.filter(|r| leased.contains(&server::served_name(r))) {
        Some(cur) => Err(busy(
            format!("endpoint `{endpoint}` is serving `{}` for a running dispatch", cur.model),
            "retry when it finishes",
        )),
        None => Ok(()),
    }
}

/// Without the lease another process reads the server as idle and may stop it: refuse rather than run unguarded.
fn write_lease(lease: &LeaseGuard, served_name: &str) -> Result<(), EngineRefusal> {
    lease.write(&[served_name.to_string()]).map_err(|e| {
        refuse(
            ClientCode::ModelStartFailed,
            format!(
                "could not record this dispatch's lease on `{served_name}` ({e:#}), so another darkmux process could \
                 stop its server mid-run; check that darkmux's home is writable"
            ),
        )
    })
}

/// (#3507) Plus the standing utility binding: it holds no lease, and evicting it fails the next compaction.
fn held_now(machine: &dyn Machine, lease: &LeaseGuard) -> Vec<String> {
    let mut held = machine.leased(lease);
    held.extend(machine.utility());
    held
}

/// (#3453, #3574) rec holds a single-instance lock, and darkmux never stops or takes over its server.
/// One that came up while the dispatch waited is refused, to dispatch again.
fn refuse_engines_own_server(
    engine: &dyn ServerEngine,
    dirs: &Dirs,
    endpoint: &str,
    model: &darkmux_types::ProfileModel,
) -> Result<(), EngineRefusal> {
    let own = engine.own_server()?;
    let (address, why, remedy) = match flint::own_server_use(own.as_ref(), model, server::running(dirs, endpoint).as_ref()) {
        flint::OwnServerUse::Free => return Ok(()),
        flint::OwnServerUse::Reuse { chat_url } => {
            (chat_url, "came up serving this model after this dispatch began".to_string(), flint::Remedy::DispatchAgain)
        }
        flint::OwnServerUse::Refuse { address, why, remedy } => (address, why, remedy),
    };
    Err(refuse(ClientCode::EngineInUse, flint::own_server_refusal(&address, &why, remedy)))
}


/// One of darkmux's own residents that could be evicted to make room.
pub(crate) enum Resident {
    Server(Box<EngineRecord>),
    Load(String),
}

impl Resident {
    pub(crate) fn name(&self) -> String {
        match self {
            Resident::Server(r) => format!("{} ({})", r.model, r.endpoint),
            Resident::Load(id) => id.clone(),
        }
    }
}

/// One lifecycle step as the `dispatch.model.*` note it is: the start names
/// the model it replaces and what was evicted; loading and ready say how long.
fn report(
    p: Progress,
    base: &DispatchModelPayload,
    replacing: &Option<String>,
    evicted: &[String],
    note: &mut dyn FnMut(Note, DispatchModelPayload),
) {
    let mut payload = base.clone();
    let kind = match p {
        Progress::Starting => {
            payload.replacing = replacing.clone();
            payload.evicted = evicted.to_vec();
            Note::Start
        }
        Progress::Waiting { elapsed } => {
            payload.elapsed_ms = Some(elapsed.as_millis() as u64);
            Note::Loading
        }
        Progress::Ready { elapsed } => {
            payload.elapsed_ms = Some(elapsed.as_millis() as u64);
            Note::Ready
        }
        Progress::Replacing { .. } | Progress::Spawned => return,
    };
    note(kind, payload);
}

struct Room<'a> {
    /// What the start is priced at; `None` when the engine gave nothing to
    /// price it from.
    need: Option<u64>,
    /// darkmux's own server on this endpoint, which the start replaces.
    replacing: Option<&'a EngineRecord>,
    endpoint: &'a str,
    /// What other dispatches held when the dispatch looked; read again
    /// (through `lease`) before each eviction.
    leased: &'a [String],
    lease: &'a LeaseGuard,
}

/// The pressure gate first: a start refused under pressure evicts nothing.
fn room_unless_pressed(room: &Room<'_>, dirs: &Dirs, bounds: server::Bounds, machine: &dyn Machine) -> Result<(u64, Vec<String>), EngineRefusal> {
    refuse_under_pressure(machine)?;
    make_room(room, dirs, bounds, machine)
}

/// Evict darkmux's idle residents until the need is reclaimable, less what starts reserve. A model larger
/// than the machine is `wont_fit`; a missing figure refuses rather than starting blind.
fn make_room(room: &Room<'_>, dirs: &Dirs, bounds: server::Bounds, machine: &dyn Machine) -> Result<(u64, Vec<String>), EngineRefusal> {
    let gib = |b: u64| b as f64 / f64::from(1u32 << 30);
    // (#3510) A figure darkmux cannot read never lets a start through blind.
    let Some(need) = room.need else {
        return Err(refuse(
            ClientCode::ModelStartFailed,
            "the engine gave no memory figure for this model, so darkmux cannot tell whether it fits; it starts \
             nothing it cannot account for",
        ));
    };
    // Larger than the machine: evicting or waiting can never help. Asked
    // first, so it holds whatever free memory reads.
    if let Some(total) = machine.capacity().filter(|t| need > *t) {
        return Err(refuse(
            ClientCode::WontFit,
            format!("the model needs {:.1} GiB and this machine has {:.1} GiB in all. {ESTIMATED}", gib(need), gib(total)),
        ));
    }
    // The server this start replaces frees its memory, and reserves none.
    let freed_by_replacing = room.replacing.and_then(|r| machine.footprint(r.pid)).unwrap_or(0);
    // (#3509) Starts still paging in count, though the OS does not show
    // their memory as used yet.
    let reserved = || machine.reserved(room.replacing.map(|r| r.pid));
    let usable = |free: u64| free.saturating_add(freed_by_replacing).saturating_sub(reserved());
    let fits = |free: u64| usable(free) >= need;
    let unread = || {
        refuse(
            ClientCode::ModelStartFailed,
            format!(
                "darkmux could not read this machine's free memory, so it cannot tell whether the model's {:.1} GiB \
                 fits; it starts nothing it cannot account for",
                gib(need)
            ),
        )
    };
    // Room already: nothing is listed, LM Studio is not asked.
    if fits(machine.reclaimable().ok_or_else(unread)?) {
        return Ok((need, Vec::new()));
    }
    let (mut idle, mut held) = darkmux_residents(dirs, room.endpoint, room.leased, machine.lmstudio_residents());
    let mut evicted = Vec::new();
    loop {
        let free = machine.reclaimable().ok_or_else(unread)?;
        if fits(free) {
            return Ok((need, evicted));
        }
        let Some(next) = idle.pop() else {
            let mut short = short_of_memory(need, usable(free), &held, reserved());
            short.message = format!("{}. {ESTIMATED}", short.message);
            return Err(short);
        };
        if evict(&next, dirs, bounds, machine, room.lease)? {
            evicted.push(next.name());
        } else {
            // A dispatch took it up since the list was read.
            held.push(next.name());
        }
    }
}

/// Said with an engine server's price when it refuses a start: where the
/// figure comes from, and what lowers it.
const ESTIMATED: &str = "The figure is darkmux's estimate of what the start commits (the engine reports none before it \
                         starts); a smaller `n_ctx` needs less";

/// (#3510) `busy` when running dispatches hold or reserve memory, else `memory_in_use`; both retryable.
/// `wont_fit` is only for a model larger than the machine.
pub(crate) fn short_of_memory(need: u64, free: u64, held: &[String], reserved: u64) -> EngineRefusal {
    let gib = |b: u64| b as f64 / f64::from(1u32 << 30);
    let short = format!(
        "the model needs {:.1} GiB and {:.1} GiB is free after evicting every idle darkmux resident",
        gib(need),
        gib(free)
    );
    let mut holders = Vec::new();
    if !held.is_empty() {
        holders.push(format!("running dispatches hold {}", held.join(", ")));
    }
    if reserved > 0 {
        holders.push(format!("starts in flight reserve {:.1} GiB", gib(reserved)));
    }
    if holders.is_empty() {
        return refuse(
            ClientCode::MemoryInUse,
            format!("{short}; programs darkmux did not start hold the rest, so retry once they free it"),
        );
    }
    busy(format!("{short}; {}", holders.join(" and ")), "retry when they finish")
}

/// The idle ones in eviction order (last first), and the names of those a running dispatch holds.
pub(crate) fn darkmux_residents(dirs: &Dirs, endpoint: &str, leased: &[String], lms: Vec<String>) -> (Vec<Resident>, Vec<String>) {
    let (mut idle, mut held) = (Vec::new(), Vec::new());
    let mut servers: Vec<EngineRecord> = engine_record::list_in(&dirs.records)
        .0
        .into_iter()
        .filter(|r| r.endpoint != endpoint && server::alive(r))
        .collect();
    // Newest first, so the oldest server is popped first.
    servers.sort_by_key(|r| std::cmp::Reverse(r.started_at_ms));
    for id in lms {
        if leased.contains(&id) {
            held.push(id);
        } else {
            idle.push(Resident::Load(id));
        }
    }
    for r in servers {
        if leased.contains(&server::served_name(&r)) {
            held.push(format!("{} ({})", r.model, r.endpoint));
        } else {
            idle.push(Resident::Server(Box::new(r)));
        }
    }
    (idle, held)
}

/// `Ok(false)` when held. A server's lease is read under its endpoint's lock; a load's right before its unload.
pub(crate) fn evict(resident: &Resident, dirs: &Dirs, bounds: server::Bounds, machine: &dyn Machine, lease: &LeaseGuard) -> Result<bool, EngineRefusal> {
    match resident {
        Resident::Server(r) => {
            let held = |r: &EngineRecord| held_now(machine, lease).contains(&server::served_name(r));
            // (#3509) Never waits on that endpoint's lock under the machine's:
            // one taken (a start or a reuse there) is left running.
            server::try_stop_unless_held(dirs, r, bounds, &held).map_err(server_refusal)
        }
        Resident::Load(id) => {
            if held_now(machine, lease).contains(id) {
                return Ok(false);
            }
            machine
                .lmstudio_unload(id)
                .map_err(|e| refuse(ClientCode::ModelStartFailed, format!("could not unload `{id}` to make room: {e:#}")))?;
            Ok(true)
        }
    }
}

#[cfg(test)]
#[path = "engine_dispatch_tests.rs"]
pub(crate) mod tests;
