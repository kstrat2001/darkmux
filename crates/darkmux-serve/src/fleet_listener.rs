//! Bound only to this machine's overlay address, never behind `tailscale serve` (it would make every peer
//! 127.0.0.1); every request is authenticated, and a job is then authorized. Why: #2916, #3004.

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
    Extension, Json, Router,
};
use darkmux_crew::dispatch::DispatchResult;
use darkmux_fleet::{
    Admitted, CheckReport, EndpointClass, IdentityProvider, NodeIdentity, Occupied, ProfileResolution, Refusal,
    ReplyStatus, ScopedJob, SeatBook, SeatGuard, SeatOutlook, SubmissionMode, SubmissionReply, TokenCheck, Waited,
    WorkJob, WorkSeat, WorkSubmission,
};
use darkmux_types::config::{AcceptWorkEntry, BusyPolicy};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

type AllowList = BTreeMap<String, AcceptWorkEntry>;
type ResolveProfile = dyn Fn(&str, Option<&str>) -> ProfileResolution + Send + Sync;
type ExecuteJob = dyn Fn(WorkJob, String, String) -> anyhow::Result<DispatchResult> + Send + Sync;

/// Injectable, so tests drive the real router over a real socket with a fake provider and executor.
#[derive(Clone)]
pub(crate) struct FleetListenerState {
    pub receiver: String,
    /// A job that carries its target's uid is checked against this, not the name. Why: #3028.
    pub receiver_uid: Option<String>,
    pub provider: Arc<dyn IdentityProvider>,
    /// A request from it is refused.
    pub local_node_id: Option<String>,
    /// Read per request (`None` = not configured).
    pub token: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Read per request; an error refuses everything.
    pub allow_list: Arc<dyn Fn() -> Result<AllowList, String> + Send + Sync>,
    pub resolve_profile: Arc<ResolveProfile>,
    /// Blocking.
    pub execute: Arc<ExecuteJob>,
    /// One seat per local model; one endpoint's jobs up to its `limits.concurrent_calls`. Why: #2916.
    pub seats: Arc<SeatBook>,
    /// Read once at start. Why: #2916.
    pub busy_policy: BusyPolicy,
    /// Capped like requests in flight, so a queue cannot grow without bound.
    pub queue_slots: Arc<KeySlots<String>>,
    pub queue_heartbeat: std::time::Duration,
    pub queue_limits: QueueLimits,
    pub body_read_timeout: std::time::Duration,
    pub refusal_log: Arc<RefusalLog>,
    /// So a node spreading connections over several addresses (a subnet router) is still capped. Why: #2916.
    pub node_slots: Arc<KeySlots<String>>,
    /// A slot of its own, so a sender whose jobs fill its slots still gets its card. Why: #3004.
    pub card_slots: Arc<KeySlots<String>>,
    /// `Err` carries the refusal text. Why: #2947.
    pub config_preflight: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    /// Why: #3004.
    pub card_cache: Arc<crate::machine_card::CardCache>,
    /// A job's admission never reads it. Why: #3004.
    pub identity_cache: Arc<IdentityCache>,
}

/// Why: #2947.
pub(crate) fn dispatch_config_preflight() -> Result<(), String> {
    darkmux_crew::user_files::preflight(darkmux_types::config_enum::Scope::Dispatch).map_err(|e| e.to_string())
}

impl FleetListenerState {
    pub(crate) fn admission(&self) -> Admission {
        let local = self.local_node_id.clone();
        Admission {
            provider: self.provider.clone(),
            local_node_id: Arc::new(move || local.clone()),
            token: self.token.clone(),
            allow_list: self.allow_list.clone(),
            identity_cache: self.identity_cache.clone(),
        }
    }

    pub(crate) fn production(
        receiver: String,
        provider: Arc<dyn IdentityProvider>,
        local_node_id: Option<String>,
        busy_policy: BusyPolicy,
    ) -> Self {
        let resolve_receiver = receiver.clone();
        Self {
            receiver,
            receiver_uid: darkmux_hardware::machine_uid().map(str::to_string),
            provider,
            local_node_id,
            token: Arc::new(|| darkmux_flow::serve_token().map(|t| t.expose_for_compare().to_string())),
            allow_list: Arc::new(darkmux_fleet::read_user_allow_list),
            resolve_profile: Arc::new(move |role, requested| {
                darkmux_fleet::resolve_work_profile(role, requested, &resolve_receiver)
            }),
            execute: Arc::new(darkmux_fleet::execute_job),
            seats: Arc::new(SeatBook::new()),
            busy_policy,
            queue_slots: Arc::new(KeySlots::new(NODE_CAP)),
            queue_heartbeat: QUEUE_HEARTBEAT,
            queue_limits: QueueLimits::PRODUCTION,
            body_read_timeout: BODY_READ_TIMEOUT,
            refusal_log: Arc::new(RefusalLog::new()),
            node_slots: Arc::new(KeySlots::new(NODE_CAP)),
            card_slots: Arc::new(KeySlots::new(CARD_NODE_CAP)),
            config_preflight: Arc::new(dispatch_config_preflight),
            card_cache: crate::machine_card::process_card_cache(),
            identity_cache: Arc::new(IdentityCache::new()),
        }
    }
}

pub(crate) fn router(state: FleetListenerState) -> Router {
    Router::new()
        .route(darkmux_fleet::SUBMISSION_PATH, axum::routing::post(submit_route))
        .route(darkmux_fleet::CARD_PATH, axum::routing::get(card_handler))
        .layer(axum::middleware::from_fn_with_state(state.clone(), gate))
        .with_state(state)
}

/// A peer hammering the listener could otherwise grow the daemon's (unrotated) log without bound. Why: #2916.
pub(crate) struct RefusalLog {
    peers: Mutex<std::collections::HashMap<std::net::IpAddr, (std::time::Instant, u32, u64)>>,
    /// Counted, never dropped silently. Why: #2916.
    overflow: std::sync::atomic::AtomicU64,
    pub written: std::sync::atomic::AtomicU64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LogDecision {
    /// `Some(k)`: first say `k` lines were suppressed last window.
    Write(Option<u64>),
    Suppress,
}

impl RefusalLog {
    pub(crate) const PER_WINDOW: u32 = 5;
    pub(crate) const WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
    pub(crate) const MAX_PEERS: usize = 4096;

    pub(crate) fn new() -> Self {
        Self {
            peers: Mutex::new(Default::default()),
            overflow: std::sync::atomic::AtomicU64::new(0),
            written: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub(crate) fn decide(&self, ip: std::net::IpAddr, now: std::time::Instant) -> LogDecision {
        let mut peers = self.peers.lock().unwrap_or_else(|p| p.into_inner());
        if peers.len() >= Self::MAX_PEERS && !peers.contains_key(&ip) {
            peers.retain(|_, (start, _, sup)| now.duration_since(*start) < Self::WINDOW || *sup > 0);
            if peers.len() >= Self::MAX_PEERS {
                self.overflow.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return LogDecision::Suppress;
            }
        }
        let e = peers.entry(ip).or_insert((now, 0, 0));
        if now.duration_since(e.0) >= Self::WINDOW {
            let suppressed = e.2;
            *e = (now, 1, 0);
            return LogDecision::Write((suppressed > 0).then_some(suppressed));
        }
        if e.1 < Self::PER_WINDOW {
            e.1 += 1;
            LogDecision::Write(None)
        } else {
            e.2 += 1;
            LogDecision::Suppress
        }
    }

    /// On a timer, not only on the next refusal. Why: #2916.
    pub(crate) fn flush(&self, now: std::time::Instant) -> Vec<String> {
        let mut lines = Vec::new();
        {
            let mut peers = self.peers.lock().unwrap_or_else(|p| p.into_inner());
            peers.retain(|ip, (start, _, sup)| {
                if now.duration_since(*start) >= Self::WINDOW {
                    if *sup > 0 {
                        lines.push(format!("darkmux serve: fleet listener: suppressed {sup} refusal log line(s) from {ip} in the last minute"));
                    }
                    false
                } else {
                    true
                }
            });
        }
        let over = self.overflow.swap(0, std::sync::atomic::Ordering::SeqCst);
        if over > 0 {
            lines.push(format!(
                "darkmux serve: fleet listener: suppressed {over} refusal log line(s) from addresses beyond the {} tracked",
                Self::MAX_PEERS
            ));
        }
        for l in &lines {
            eprintln!("{l}");
        }
        lines
    }

    fn log(&self, ip: Option<std::net::IpAddr>, line: &str) {
        let decision = match ip {
            Some(ip) => self.decide(ip, std::time::Instant::now()),
            None => LogDecision::Write(None),
        };
        if let LogDecision::Write(prev) = decision {
            if let (Some(k), Some(ip)) = (prev, ip) {
                eprintln!("darkmux serve: fleet listener: suppressed {k} refusal log line(s) from {ip} in the last minute");
            }
            eprintln!("{line}");
            self.written.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

fn refuse(state: &FleetListenerState, peer: Option<std::net::IpAddr>, r: &Refusal) -> Response {
    let receiver = &state.receiver;
    let code = StatusCode::from_u16(r.http_status()).unwrap_or(StatusCode::FORBIDDEN);
    state.refusal_log.log(peer, &format!("darkmux serve: fleet listener: refused: {}", r.reason(receiver)));
    (code, Json(r.reply(receiver))).into_response()
}

/// Kept with a queued job so the token is checked again when its seat frees, without keeping it. Why: #2916.
#[derive(Clone, Copy)]
pub(crate) struct TokenFingerprint([u8; 32]);

impl TokenFingerprint {
    pub(crate) fn of(token: &str) -> Self {
        Self(*blake3::hash(token.as_bytes()).as_bytes())
    }

    /// The same token, a different one (rotated), or none.
    fn check_now(&self, now: Option<String>) -> TokenCheck {
        match now.filter(|t| !t.is_empty()) {
            None => TokenCheck::NotConfigured,
            Some(t) if tokens_match(&Self::of(&t).0, &self.0) => TokenCheck::Match,
            Some(_) => TokenCheck::Mismatch,
        }
    }
}

/// The same shape as the viewer's `tokens_match`.
fn tokens_match(presented: &[u8], expected: &[u8]) -> bool {
    if presented.len() != expected.len() {
        return false;
    }
    presented.iter().zip(expected).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
}

fn check_token(headers: &axum::http::HeaderMap, expected: Option<String>) -> TokenCheck {
    let Some(expected) = expected.filter(|t| !t.is_empty()) else {
        return TokenCheck::NotConfigured;
    };
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(char::is_whitespace))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim().to_string());
    match presented {
        Some(p) if tokens_match(p.as_bytes(), expected.as_bytes()) => TokenCheck::Match,
        _ => TokenCheck::Mismatch,
    }
}

/// A card read may be served from a recent identity lookup, a job may not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Card,
    Work,
}

/// Only a lookup that named a node is kept, so a recovered provider is seen at once. Why: #3004, #3560.
pub(crate) struct IdentityCache {
    slots: Mutex<std::collections::HashMap<std::net::IpAddr, (std::time::Instant, NodeIdentity)>>,
}

impl IdentityCache {
    /// A job never reads this cache; a tailnet address's device changes only if Tailscale reassigns it.
    /// Why: #3004, #3560.
    pub(crate) const TTL: std::time::Duration = std::time::Duration::from_secs(10);
    /// A full table stops caching, it does not evict.
    const MAX: usize = 256;

    pub(crate) fn new() -> Self {
        Self { slots: Mutex::new(Default::default()) }
    }

    pub(crate) fn get(&self, ip: std::net::IpAddr, now: std::time::Instant) -> Option<NodeIdentity> {
        let slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        slots.get(&ip).filter(|(at, _)| now.duration_since(*at) < Self::TTL).map(|(_, n)| n.clone())
    }

    pub(crate) fn put(&self, ip: std::net::IpAddr, node: NodeIdentity, now: std::time::Instant) {
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        if slots.len() >= Self::MAX && !slots.contains_key(&ip) {
            slots.retain(|_, (at, _)| now.duration_since(*at) < Self::TTL);
            if slots.len() >= Self::MAX {
                return;
            }
        }
        slots.insert(ip, (now, node));
    }
}

/// The gate authenticates every request; a job also authorizes, a card read reports the result as data.
#[derive(Clone)]
pub(crate) struct Admission {
    pub provider: Arc<dyn IdentityProvider>,
    /// Read per request: a request from it is refused.
    pub local_node_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Read per request (`None` = not configured).
    pub token: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Read per request; an error refuses everything.
    pub allow_list: Arc<dyn Fn() -> Result<AllowList, String> + Send + Sync>,
    pub identity_cache: Arc<IdentityCache>,
}

impl Admission {
    fn identify(&self, peer: std::net::IpAddr, purpose: Purpose) -> Result<Option<NodeIdentity>, String> {
        let now = std::time::Instant::now();
        if purpose == Purpose::Card {
            if let Some(node) = self.identity_cache.get(peer, now) {
                return Ok(Some(node));
            }
        }
        let answer = self.provider.identify(peer).map_err(|e| format!("{e:#}"));
        if let (Purpose::Card, Ok(Some(node))) = (purpose, &answer) {
            self.identity_cache.put(peer, node.clone(), now);
        }
        answer
    }

    /// A caller without the token is answered before this machine runs the provider's tool. Why: #2916.
    pub(crate) async fn authenticate(
        &self,
        peer: std::net::IpAddr,
        headers: &axum::http::HeaderMap,
        purpose: Purpose,
    ) -> Result<(NodeIdentity, TokenFingerprint), Refusal> {
        let expected = (self.token)();
        let token = check_token(headers, expected.clone());
        let fingerprint = match (token, expected.as_deref()) {
            (TokenCheck::Match, Some(t)) => TokenFingerprint::of(t),
            (TokenCheck::Mismatch, _) => return Err(Refusal::Token),
            (TokenCheck::Match, None) | (TokenCheck::NotConfigured, _) => return Err(Refusal::NoTokenConfigured),
        };
        // Blocking (a subprocess), and runs only after the token matched.
        let this = self.clone();
        let provider_name = self.provider.provider_name().to_string();
        let decision = tokio::task::spawn_blocking(move || {
            let local_id = (this.local_node_id)();
            let name = this.provider.provider_name().to_string();
            darkmux_fleet::authenticate(token, || this.identify(peer, purpose), &name, peer, local_id.as_deref())
        })
        .await;
        match decision {
            Ok(Ok(node)) => Ok((node, fingerprint)),
            Ok(Err(refusal)) => Err(refusal),
            Err(e) => Err(Refusal::IdentityUnavailable {
                provider: provider_name,
                detail: format!("the identity check did not finish: {e}"),
            }),
        }
    }

    /// Read after the identity lookup, so an `untrust` during it is seen.
    pub(crate) async fn authorize(&self, node: NodeIdentity) -> Result<Admitted, Refusal> {
        let allow = self.allow_list.clone();
        match tokio::task::spawn_blocking(move || darkmux_fleet::authorize(&node, || allow())).await {
            Ok(result) => result,
            Err(e) => Err(Refusal::BadRequest(format!("the allow-list check did not finish: {e}"))),
        }
    }
}

/// It carries no grant; a handler that needs one authorizes.
#[derive(Clone)]
pub(crate) struct Authenticated {
    pub node: NodeIdentity,
}

fn slots_for<'a>(state: &'a FleetListenerState, req: &Request) -> &'a Arc<KeySlots<String>> {
    if req.method() == axum::http::Method::GET && req.uri().path() == darkmux_fleet::CARD_PATH {
        &state.card_slots
    } else {
        &state.node_slots
    }
}

/// A request with no peer address is refused: absence of evidence is not a peer.
async fn gate(State(state): State<FleetListenerState>, mut req: Request, next: Next) -> Response {
    let Some(peer) = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()) else {
        return refuse(
            &state,
            None,
            &Refusal::IdentityUnavailable {
                provider: state.provider.provider_name().to_string(),
                detail: "the connection carried no peer address".into(),
            },
        );
    };
    let is_card = req.method() == axum::http::Method::GET && req.uri().path() == darkmux_fleet::CARD_PATH;
    let purpose = if is_card { Purpose::Card } else { Purpose::Work };
    match state.admission().authenticate(peer, req.headers(), purpose).await {
        Ok((node, fingerprint)) => {
            let Some(_node_slot) = slots_for(&state, &req).try_take(node.node_id.clone()) else {
                return refuse(&state, Some(peer), &Refusal::TooManyAtOnce { peer: node.name.clone() });
            };
            // A fingerprint, never the token, so a queued job is checked against the token in force later.
            // Why: #2916.
            req.extensions_mut().insert(fingerprint);
            req.extensions_mut().insert(Authenticated { node });
            next.run(req).await
        }
        Err(refusal) => refuse(&state, Some(peer), &refusal),
    }
}

enum Start {
    Now(SeatGuard),
    /// It holds one of its sender's queue slots while it waits.
    Queued { what: String, queue_slot: KeySlot<String>, deadline: std::time::Instant },
}

/// Newline-delimited JSON: a waited-on queued job's body repeats `queued` every heartbeat.
fn reply_line(reply: &SubmissionReply) -> String {
    let mut s = serde_json::to_string(reply).unwrap_or_else(|_| "{\"status\":\"error\"}".into());
    s.push('\n');
    s
}

fn finished_reply(
    base: &SubmissionReply,
    result: Option<anyhow::Result<DispatchResult>>,
) -> (StatusCode, SubmissionReply) {
    match result {
        Some(Ok(r)) => (
            StatusCode::OK,
            SubmissionReply {
                exit_code: Some(r.exit_code),
                stdout: Some(r.stdout),
                stderr: Some(r.stderr),
                ..with_status(base, ReplyStatus::Completed)
            },
        ),
        // Why: #3505.
        Some(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            SubmissionReply {
                reason: Some(format!("{e:#}")),
                code: darkmux_crew::engine_dispatch::refusal_code(&e).map(str::to_string),
                ..with_status(base, ReplyStatus::Error)
            },
        ),
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            SubmissionReply {
                reason: Some("the job's worker ended without a result".into()),
                ..with_status(base, ReplyStatus::Error)
            },
        ),
    }
}

fn with_status(base: &SubmissionReply, status: ReplyStatus) -> SubmissionReply {
    SubmissionReply { status, ..base.clone() }
}

fn queued_reply(base: &SubmissionReply, receiver: &str, what: &str) -> SubmissionReply {
    SubmissionReply {
        reason: Some(format!("{receiver} is busy ({what}); the job is queued and runs when its seat frees")),
        ..with_status(base, ReplyStatus::Queued)
    }
}

/// What the connection has left after the run's needs; an agentic run can outlast its timeout and the
/// connection, and keeps running here. Why: #2916, #3647.
fn queue_deadline(limits: &QueueLimits, wait: bool, job: &WorkJob) -> Option<std::time::Instant> {
    let window = if wait { limits.budget.queue_room(job) } else { limits.no_wait_max_age };
    (!window.is_zero()).then(|| std::time::Instant::now() + window)
}

/// The one reading of `fleet.busy_policy`, shared by a real start and a check.
fn wait_or_refuse(
    state: &FleetListenerState,
    sub: &WorkSubmission,
    occupied: &Occupied,
) -> Result<std::time::Instant, Refusal> {
    match state.busy_policy {
        BusyPolicy::Refuse => Err(Refusal::Busy { what: occupied.what.clone() }),
        BusyPolicy::Queue => queue_deadline(&state.queue_limits, sub.wait, &sub.job).ok_or_else(|| {
            Refusal::Busy {
                what: format!(
                    "{}; a job with a {}s timeout has no time left to wait inside one connection",
                    occupied.what, sub.job.timeout_seconds
                ),
            }
        }),
    }
}

/// Refused before it starts: the connection would end before its answer is sent. Why: #3647.
fn fits_its_connection(limits: &QueueLimits, sub: &WorkSubmission) -> Result<(), Refusal> {
    if !sub.wait {
        return Ok(());
    }
    limits.budget.fits(&sub.job).map_err(|detail| Refusal::TooLongToWait { detail })
}

fn start_or_refuse(
    state: &FleetListenerState,
    admitted: &Admitted,
    scoped: &ScopedJob,
    session_id: &darkmux_types::session_id::SessionId,
    sub: &WorkSubmission,
) -> Result<Start, Refusal> {
    fits_its_connection(&state.queue_limits, sub)?;
    let occupied = match state.seats.try_claim(&scoped.seat, &session_id.wire()) {
        Ok(guard) => return Ok(Start::Now(guard)),
        Err(occupied) => occupied,
    };
    let deadline = wait_or_refuse(state, sub, &occupied)?;
    match state.queue_slots.try_take(admitted.peer_name.clone()) {
        Some(queue_slot) => Ok(Start::Queued { what: occupied.what, queue_slot, deadline }),
        None => Err(Refusal::QueueFull { peer: admitted.peer_name.clone(), what: occupied.what }),
    }
}

/// Without taking a seat or a queue slot.
fn seat_outlook(
    state: &FleetListenerState,
    admitted: &Admitted,
    scoped: &ScopedJob,
    sub: &WorkSubmission,
) -> Result<SeatOutlook, Refusal> {
    let Some(occupied) = state.seats.peek(&scoped.seat) else { return Ok(SeatOutlook::Free) };
    wait_or_refuse(state, sub, &occupied)?;
    if state.queue_slots.has_room(&admitted.peer_name) {
        Ok(SeatOutlook::WouldQueue)
    } else {
        Err(Refusal::QueueFull { peer: admitted.peer_name.clone(), what: occupied.what })
    }
}

/// Nothing ran, and no seat or queue slot was held.
fn checked_reply(
    state: &FleetListenerState,
    admitted: &Admitted,
    scoped: &ScopedJob,
    sub: &WorkSubmission,
) -> Result<SubmissionReply, Refusal> {
    let seat = seat_outlook(state, admitted, scoped, sub)?;
    let endpoint = match scoped.seat {
        WorkSeat::Local { .. } => EndpointClass::Managed,
        WorkSeat::Unmanaged { .. } => EndpointClass::Unmanaged,
    };
    let receiver = &state.receiver;
    Ok(SubmissionReply {
        machine: Some(receiver.clone()),
        profile: Some(scoped.profile.clone()),
        reason: Some(format!(
            "{receiver} would take this job on profile {}; {}",
            scoped.profile,
            match seat {
                SeatOutlook::Free => "its seat is free",
                SeatOutlook::WouldQueue => "its seat is busy, so the job would queue",
                SeatOutlook::Unknown => "its seat is unknown",
            }
        )),
        check: Some(CheckReport { endpoint, seat }),
        ..SubmissionReply::of(ReplyStatus::Checked)
    })
}

struct Worker {
    state: FleetListenerState,
    admitted: Admitted,
    token: TokenFingerprint,
    peer: std::net::IpAddr,
    job: WorkJob,
    scoped: ScopedJob,
    base: SubmissionReply,
    /// Closed = the sender hung up; one that vanishes unclosed is noticed only when TCP gives up.
    progress: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    result_tx: tokio::sync::oneshot::Sender<anyhow::Result<DispatchResult>>,
}

impl Worker {
    fn sender_gone(&self) -> bool {
        self.progress.as_ref().is_some_and(|p| p.is_closed())
    }

    fn refuse_late(&self, r: &Refusal) {
        let receiver = &self.state.receiver;
        self.state.refusal_log.log(
            Some(self.peer),
            &format!("darkmux serve: fleet listener: refused queued {}: {}", self.job.session_id, r.reason(receiver)),
        );
        if let Some(p) = &self.progress {
            let reply = SubmissionReply { session_id: self.base.session_id.clone(), ..r.reply(receiver) };
            let _ = p.send(reply_line(&reply));
        }
    }

    /// Every gate is passed again in the gate's order, through the one `darkmux_fleet::admit`; the per-node cap
    /// is not a trust gate. Why: #2916.
    fn recheck(&self) -> Result<(Admitted, String), Refusal> {
        let state = &self.state;
        let token = self.token.check_now((state.token)());
        let provider = &state.provider;
        // The allow-list is read after the identity lookup, so an `untrust` during it is seen. Why: #2916.
        let admitted = darkmux_fleet::admit(
            token,
            || provider.identify(self.peer).map_err(|e| format!("{e:#}")),
            provider.provider_name(),
            self.peer,
            state.local_node_id.as_deref(),
            || (state.allow_list)(),
        )?;
        // The address now belongs to another node: not the machine that queued this job.
        if admitted.node_id != self.admitted.node_id {
            return Err(Refusal::NotOnOverlay {
                provider: provider.provider_name().to_string(),
                addr: self.peer.to_canonical().to_string(),
            });
        }
        (state.config_preflight)().map_err(|detail| Refusal::BadConfig { detail })?;
        let now = scope_job(state, &admitted, &self.job)?;
        if now.seat != self.scoped.seat {
            return Err(Refusal::SeatChanged { profile: now.profile });
        }
        Ok((admitted, now.profile))
    }

    /// `None` when the job ends here, its end already reported.
    fn wait_for_seat(
        &self,
        queue_slot: KeySlot<String>,
        deadline: std::time::Instant,
    ) -> Option<(SeatGuard, Admitted, String)> {
        let state = &self.state;
        let receiver = &state.receiver;
        let sid = self.job.session_id.wire();
        let waited = state.seats.claim_waiting(&self.scoped.seat, &sid, state.queue_heartbeat, deadline, &|| self.sender_gone(), |o| {
            if let Some(p) = &self.progress {
                let _ = p.send(reply_line(&queued_reply(&self.base, receiver, &o.what)));
            }
        });
        drop(queue_slot);
        match waited {
            Waited::Cancelled => {
                eprintln!("darkmux serve: fleet listener: dropped queued {sid}: its sender stopped waiting");
                None
            }
            Waited::TimedOut(o) => {
                self.refuse_late(&Refusal::Busy { what: format!("{}; the job waited as long as it may", o.what) });
                None
            }
            Waited::Seat(guard) => match self.recheck() {
                Ok((admitted, profile)) => Some((guard, admitted, profile)),
                Err(r) => {
                    drop(guard);
                    self.refuse_late(&r);
                    None
                }
            },
        }
    }

    fn run(self, start: Start) {
        let (seat, admitted, profile) = match start {
            Start::Now(guard) => (guard, self.admitted.clone(), self.scoped.profile.clone()),
            Start::Queued { queue_slot, deadline, .. } => match self.wait_for_seat(queue_slot, deadline) {
                Some(got) => got,
                None => return,
            },
        };
        // A sender that hung up between its seat freeing and now: nothing ran.
        if self.sender_gone() {
            return;
        }
        // Attributed to the entry as it stands now, so a renamed entry is named correctly. Why: #2916.
        let result = (self.state.execute)(self.job.clone(), profile, admitted.peer_name);
        drop(seat);
        match &self.progress {
            Some(p) => {
                let _ = p.send(reply_line(&finished_reply(&self.base, Some(result)).1));
            }
            None => {
                let _ = self.result_tx.send(result);
            }
        }
    }
}

/// A caller with no entry still gets the card: visibility is not an execution grant. Why: #3004.
async fn card_handler(State(state): State<FleetListenerState>, Extension(auth): Extension<Authenticated>) -> Response {
    let grant = crate::machine_card::CardGrant::from_authorization(&state.admission().authorize(auth.node).await);
    let cache = state.card_cache.clone();
    match tokio::task::spawn_blocking(move || cache.get(crate::machine_card::gather_local_card)).await {
        Ok(card) => Json(crate::machine_card::ListenerCard { card, grant }).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "darkmux serve: machine card gather panicked\n").into_response(),
    }
}

/// The refusal is left to the handler, which has the body, so it names the trust command for the job.
struct Authorization {
    node: NodeIdentity,
    result: Result<Admitted, Refusal>,
}

#[axum::async_trait]
impl axum::extract::FromRequestParts<FleetListenerState> for Authorization {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &FleetListenerState,
    ) -> Result<Self, Self::Rejection> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
        let Some(auth) = parts.extensions.get::<Authenticated>().cloned() else {
            let detail = "the request did not pass the gate".to_string();
            let provider = state.provider.provider_name().to_string();
            return Err(refuse(state, peer, &Refusal::IdentityUnavailable { provider, detail }));
        };
        let result = state.admission().authorize(auth.node.clone()).await;
        Ok(Self { node: auth.node, result })
    }
}

impl Authorization {
    fn admitted(self, body: &[u8]) -> Result<Admitted, Refusal> {
        self.result.map_err(|r| match r {
            Refusal::NotAllowed { .. } => {
                let roster = darkmux_fleet::load_roster().unwrap_or_default();
                r.with_trust_ask(darkmux_fleet::TrustAsk::for_sender(&self.node, &roster, body))
            }
            other => other,
        })
    }
}

/// The one path a job (or a check) takes to a [`ScopedJob`].
async fn scope_submission(
    state: &FleetListenerState,
    admitted: &Admitted,
    body: &[u8],
) -> Result<(WorkSubmission, ScopedJob), Refusal> {
    let sub = WorkSubmission::parse(body)?;
    let (st, adm, job) = (state.clone(), admitted.clone(), sub.job.clone());
    let scoped = tokio::task::spawn_blocking(move || scope_job(&st, &adm, &job))
        .await
        .unwrap_or_else(|e| Err(Refusal::ResolutionFailed { detail: format!("profile resolution did not finish: {e}") }))?;
    Ok((sub, scoped))
}

/// The one owner of the scoped-job rule: a new submission and a queued job's recheck both go through it.
fn scope_job(state: &FleetListenerState, admitted: &Admitted, job: &WorkJob) -> Result<ScopedJob, Refusal> {
    let resolution = (state.resolve_profile)(&job.role_id, job.profile.as_deref());
    darkmux_fleet::check_scope(&state.receiver, state.receiver_uid.as_deref(), admitted, job, resolution)
}

/// A peer that drips its body in is cut off then, never held to its connection's lifetime. Why: #3647.
pub(crate) const BODY_READ_TIMEOUT: std::time::Duration = darkmux_fleet::SUBMISSION_WRITE_TIMEOUT.saturating_mul(2);

/// axum's own extractor, so its size limit and 413 are unchanged.
async fn read_body(deadline: std::time::Duration, request: Request) -> Result<Bytes, Refusal> {
    use axum::extract::FromRequest;
    match tokio::time::timeout(deadline, Bytes::from_request(request, &())).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(rejection)) => Err(body_refusal(rejection.status(), rejection.body_text())),
        Err(_) => Err(Refusal::BadRequest(format!("the body did not arrive within {deadline:?}"))),
    }
}

fn body_refusal(status: StatusCode, detail: String) -> Refusal {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        Refusal::BodyTooLarge { detail }
    } else {
        Refusal::BadRequest(format!("the body could not be read: {detail}"))
    }
}

async fn submit_route(
    State(state): State<FleetListenerState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    authorization: Authorization,
    Extension(token): Extension<TokenFingerprint>,
    request: Request,
) -> Response {
    let body = match read_body(state.body_read_timeout, request).await {
        Ok(bytes) => bytes,
        Err(r) => return refuse(&state, Some(peer_addr.ip()), &r),
    };
    match authorization.admitted(&body) {
        Ok(admitted) => submit_handler(state, peer_addr, admitted, token, body).await,
        Err(refusal) => refuse(&state, Some(peer_addr.ip()), &refusal),
    }
}

async fn submit_handler(
    state: FleetListenerState,
    peer_addr: SocketAddr,
    admitted: Admitted,
    token: TokenFingerprint,
    body: Bytes,
) -> Response {
    // Refused here, synchronously, before a seat is taken or the job accepted. Why: #2947.
    if let Err(detail) = (state.config_preflight)() {
        return refuse(&state, Some(peer_addr.ip()), &Refusal::BadConfig { detail });
    }
    let receiver = state.receiver.clone();
    let (mut sub, scoped) = match scope_submission(&state, &admitted, &body).await {
        Ok(got) => got,
        Err(r) => return refuse(&state, Some(peer_addr.ip()), &r),
    };

    // A check answers here: every gate has run, and nothing below is started for it.
    if sub.job.mode == SubmissionMode::Check {
        return match checked_reply(&state, &admitted, &scoped, &sub) {
            Ok(reply) => (StatusCode::OK, Json(reply)).into_response(),
            Err(r) => refuse(&state, Some(peer_addr.ip()), &r),
        };
    }

    // The receiver's own relay session, never the sender's verbatim. Why: #2916.
    sub.job.session_id = darkmux_types::session_id::SessionId::relay(sub.job.session_id.clone(), &admitted.peer_name);
    let session_id = sub.job.session_id.clone();

    // Why: #2916, #3035.
    let start = match start_or_refuse(&state, &admitted, &scoped, &session_id, &sub) {
        Ok(s) => s,
        Err(r) => return refuse(&state, Some(peer_addr.ip()), &r),
    };
    let queued_what = match &start {
        Start::Queued { what, .. } => Some(what.clone()),
        Start::Now(_) => None,
    };
    eprintln!(
        "darkmux serve: fleet listener: {} {session_id} from {} (role {}, profile {})",
        if queued_what.is_some() { "queued" } else { "accepted" },
        admitted.peer_name,
        sub.job.role_id,
        scoped.profile
    );

    let base = SubmissionReply {
        machine: Some(receiver.clone()),
        session_id: Some(session_id.clone()),
        profile: Some(scoped.profile.clone()),
        ..SubmissionReply::of(ReplyStatus::Accepted)
    };
    let (progress, progress_rx) = if queued_what.is_some() && sub.wait {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let worker = Worker {
        state: state.clone(),
        admitted,
        token,
        peer: peer_addr.ip(),
        job: sub.job,
        scoped,
        base: base.clone(),
        progress,
        result_tx,
    };
    // A dedicated OS thread: a dispatch blocks for minutes. The seat guard lives here, so the seat frees
    // when the work ends. Why: #2916.
    let spawned = std::thread::Builder::new().name("darkmux-fleet-job".into()).spawn(move || worker.run(start));
    if let Err(e) = spawned {
        return refuse(&state, Some(peer_addr.ip()), &Refusal::BadRequest(format!("could not start the job: {e}")));
    }

    if let Some(what) = queued_what {
        if let Some(rx) = progress_rx {
            use futures::StreamExt;
            let lines = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).map(Ok::<_, std::convert::Infallible>);
            return (StatusCode::OK, axum::body::Body::from_stream(lines)).into_response();
        }
        return (StatusCode::ACCEPTED, Json(queued_reply(&base, &receiver, &what))).into_response();
    }
    if !sub.wait {
        return (StatusCode::ACCEPTED, Json(base)).into_response();
    }
    let (code, reply) = finished_reply(&base, result_rx.await.ok());
    (code, Json(reply)).into_response()
}

/// Never `0.0.0.0` or loopback, where every caller looks like this machine. Why: #2916.
pub(crate) fn listen_addr(local: &darkmux_fleet::NodeIdentity, port: u16) -> Result<SocketAddr, String> {
    let ip = local
        .addresses
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| local.addresses.first())
        .copied()
        .ok_or_else(|| "the identity provider reports no overlay address for this machine".to_string())?;
    if ip.is_unspecified() || (ip.to_canonical().is_loopback() && !LOOPBACK_FOR_E2E) || ip.is_multicast() {
        return Err(format!("refusing to bind the fleet listener to {ip}: not a specific overlay address"));
    }
    Ok(SocketAddr::new(ip, port))
}

/// A compile-time switch for one two-daemon test; no config or env var reaches it. Why: #2916.
pub(crate) const LOOPBACK_FOR_E2E: bool = cfg!(feature = "e2e-fleet-loopback");

// Why: #2916.
#[cfg(all(feature = "e2e-fleet-loopback", not(debug_assertions)))]
compile_error!("the `e2e-fleet-loopback` feature is for the debug-build two-daemon test only; never build it with optimizations");

/// A daemon started by launchd can fail where a shell succeeds. Coarse phrases only: no provider output.
/// Why: #2916.
pub(crate) static LISTENER_STATE: std::sync::Mutex<Option<(&'static str, String)>> = std::sync::Mutex::new(None);

/// Read once at start, so doctor reports what is in force. Why: #2916.
pub(crate) static LISTENER_BUSY: std::sync::Mutex<Option<BusyPolicy>> = std::sync::Mutex::new(None);

/// `None` until the listener has started.
pub(crate) static LISTENER_SEATS: std::sync::Mutex<Option<Arc<SeatBook>>> = std::sync::Mutex::new(None);

pub(crate) fn listener_seats() -> Option<(BusyPolicy, darkmux_fleet::SeatSnapshot)> {
    let policy = (*LISTENER_BUSY.lock().ok()?)?;
    let book = LISTENER_SEATS.lock().ok()?.clone()?;
    Some((policy, book.snapshot()))
}

/// `local` is `is_local_request`'s answer.
pub(crate) fn listener_busy(local: bool) -> Option<crate::wire::FleetBusy> {
    if !local {
        return None;
    }
    let policy = (*LISTENER_BUSY.lock().ok()?)?;
    Some(crate::wire::FleetBusy { policy })
}

fn set_state(coarse: &'static str, detail: impl Into<String>) {
    if let Ok(mut g) = LISTENER_STATE.lock() {
        *g = Some((coarse, detail.into()));
    }
}

/// A peer learns neither the address nor why the listener is down. Why: #2916.
pub(crate) fn listener_state(loopback_caller: bool) -> Option<String> {
    let g = LISTENER_STATE.lock().ok()?;
    let (coarse, detail) = g.as_ref()?;
    Some(if loopback_caller { detail.clone() } else { (*coarse).to_string() })
}

/// A tokenless peer could otherwise exhaust the daemon's file descriptors, taking the viewer down.
/// Why: #2916.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnLimits {
    pub max_conns: usize,
    /// One node cannot take every slot, nor run more identity lookups than this at once. Why: #2916.
    pub per_ip: usize,
    pub header_read_timeout: std::time::Duration,
    /// `darkmux_fleet::WaitBudget`'s connection lifetime, the one bound the queue and read deadline are cut from.
    /// Why: #3647.
    pub conn_deadline: std::time::Duration,
    /// So the close never resets a connection whose answer is unread; the slots are kept meanwhile. Why: #3190.
    pub linger: std::time::Duration,
    /// Why: #3190.
    pub linger_bytes: usize,
}

impl ConnLimits {
    pub(crate) const PRODUCTION: ConnLimits = ConnLimits {
        max_conns: 32,
        per_ip: PER_IP_CONNECTIONS,
        header_read_timeout: std::time::Duration::from_secs(3),
        conn_deadline: darkmux_fleet::WaitBudget::PRODUCTION.connection_lifetime,
        linger: std::time::Duration::from_secs(2),
        linger_bytes: 1024 * 1024,
    };
}

/// Why: #2916.
pub(crate) const NODE_CAP: usize = 4;

/// Enforced at accept, before the path is known, so it is the sum of the two per-node caps. Why: #3004.
pub(crate) const PER_IP_CONNECTIONS: usize = NODE_CAP + CARD_NODE_CAP;

/// A card is one gather, so a couple at a time is generous for one poller.
pub(crate) const CARD_NODE_CAP: usize = 2;

/// Well inside the shortest sender read deadline (60 s), so the connection never looks dead. Why: #2916.
pub(crate) const QUEUE_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(20);

/// Why: #2916.
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueLimits {
    pub budget: darkmux_fleet::WaitBudget,
    /// Nobody is listening for it, and work sent half an hour ago is rarely still wanted. Why: #2916.
    pub no_wait_max_age: std::time::Duration,
}

impl QueueLimits {
    pub(crate) const PRODUCTION: QueueLimits = QueueLimits {
        budget: darkmux_fleet::WaitBudget::PRODUCTION,
        no_wait_max_age: std::time::Duration::from_secs(30 * 60),
    };
}

pub(crate) struct KeySlots<K: std::hash::Hash + Eq + Clone> {
    max: usize,
    counts: Mutex<std::collections::HashMap<K, usize>>,
}

pub(crate) struct KeySlot<K: std::hash::Hash + Eq + Clone> {
    owner: Arc<KeySlots<K>>,
    key: K,
}

impl<K: std::hash::Hash + Eq + Clone> Drop for KeySlot<K> {
    fn drop(&mut self) {
        let mut c = self.owner.counts.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = c.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                c.remove(&self.key);
            }
        }
    }
}

impl<K: std::hash::Hash + Eq + Clone> KeySlots<K> {
    pub(crate) fn new(max: usize) -> Self {
        Self { max, counts: Mutex::new(Default::default()) }
    }

    pub(crate) fn has_room(&self, key: &K) -> bool {
        let c = self.counts.lock().unwrap_or_else(|p| p.into_inner());
        c.get(key).copied().unwrap_or(0) < self.max
    }

    pub(crate) fn try_take(self: &Arc<Self>, key: K) -> Option<KeySlot<K>> {
        self.try_take_counted(key).map(|(slot, _)| slot)
    }

    pub(crate) fn try_take_counted(self: &Arc<Self>, key: K) -> Option<(KeySlot<K>, usize)> {
        let mut c = self.counts.lock().unwrap_or_else(|p| p.into_inner());
        let n = c.entry(key.clone()).or_insert(0);
        if *n >= self.max {
            return None;
        }
        let held = *n;
        *n += 1;
        Some((KeySlot { owner: Arc::clone(self), key }, held))
    }
}

/// One request per connection, the cap enforced at accept (shared with the viewer and client listener).
/// Why: #2916, #3658.
pub(crate) async fn serve_bounded(
    listener: tokio::net::TcpListener,
    app: Router,
    limits: ConnLimits,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let admission =
        crate::bounded_serve::Admission::new("darkmux serve: fleet listener", limits.max_conns, limits.per_ip);
    while let Some(conn) = admission.next(&listener, &mut shutdown).await {
        tokio::spawn(one_request(conn, app.clone(), limits));
    }
}

async fn one_request(conn: crate::bounded_serve::Admitted, app: Router, limits: ConnLimits) {
    use hyper_util::rt::{TokioIo, TokioTimer};
    let crate::bounded_serve::Admitted { stream, peer, slots: _slots, .. } = conn;
    let svc = crate::bounded_serve::connection_service(app, ConnectInfo(peer));
    let conn = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout)
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), svc)
        .without_shutdown();
    if let Ok(Ok(parts)) = tokio::time::timeout(limits.conn_deadline, conn).await {
        close_after_answer(parts.io.into_inner(), limits.linger, limits.linger_bytes).await;
    }
}

/// FIN, then drain for at most `linger` and `max_bytes`: a reset sender loses the unread answer.
/// Why: #3190.
async fn close_after_answer(mut stream: tokio::net::TcpStream, linger: std::time::Duration, max_bytes: usize) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if stream.shutdown().await.is_err() {
        return;
    }
    let mut sink = [0u8; 4096];
    let mut left = max_bytes;
    let drain = async {
        while let Ok(n @ 1..) = stream.read(&mut sink).await {
            let Some(rest) = left.checked_sub(n) else { return };
            left = rest;
        }
    };
    let _ = tokio::time::timeout(linger, drain).await;
}

/// Never fails the daemon: each reason it cannot start is logged and reported by doctor.
pub(crate) fn spawn_if_enabled(shutdown: tokio::sync::watch::Receiver<bool>) {
    if !darkmux_types::config_access::fleet_listener_enabled() {
        set_state("off", "off (fleet.listener.enabled is false)");
        return;
    }
    set_state("starting", "starting");
    tokio::spawn(async move {
        if let Err(e) = run(shutdown).await {
            set_state("not started", format!("not started: {e}"));
            eprintln!("{}", darkmux_types::style::warn(&format!("darkmux serve: fleet listener: listener not started: {e}")));
        }
    });
}

async fn run(mut shutdown: tokio::sync::watch::Receiver<bool>) -> Result<(), String> {
    if !darkmux_flow::serve_token_present() {
        return Err("no fleet token (the serve token: Keychain item `darkmux-serve-token`, read only \
                    when `serve.token_keychain` is on, or DARKMUX_SERVE_TOKEN); a listener that cannot \
                    check a token takes no work"
            .into());
    }
    let provider: Arc<dyn IdentityProvider> =
        Arc::from(darkmux_fleet::configured_provider().map_err(|e| format!("{e:#}"))?);
    let receiver = darkmux_flow::resolve_machine_id()
        .ok_or_else(|| "this machine has no machine_id, so it cannot tell a misaddressed job".to_string())?;
    // Why: #2916.
    let busy_policy = darkmux_types::config_access::fleet_busy_policy().map_err(|e| e.to_string())?;
    let port = darkmux_types::config_access::fleet_listener_port();
    let (addr, local_id) = loop {
        let p = provider.clone();
        match tokio::task::spawn_blocking(move || p.local_node()).await {
            Ok(Ok(local)) => break (listen_addr(&local, port)?, local.node_id.clone()),
            Ok(Err(e)) => {
                set_state("waiting", format!("waiting for the {} network to answer (retrying every 30s)", provider.provider_name()));
                eprintln!(
                    "darkmux serve: fleet listener: the {} network is not answering ({e:#}); retrying in 30s",
                    provider.provider_name()
                )
            }
            Err(e) => eprintln!("darkmux serve: fleet listener: identity check failed ({e}); retrying in 30s"),
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
            _ = async { let _ = shutdown.wait_for(|v| *v).await; } => return Ok(()),
        }
    };
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("binding {addr}: {e} (another process on `fleet.listener.port`?)"))?;
    if LOOPBACK_FOR_E2E {
        eprintln!(
            "{}",
            darkmux_types::style::warn(
                "darkmux serve: fleet listener: this binary was built with the test-only \
                 `e2e-fleet-loopback` feature and may bind loopback; never run it as a real fleet member"
            )
        );
    }
    set_state("listening", format!("listening on {addr}"));
    println!("  fleet listener: {addr} (work submission; identity: {})", provider.provider_name());
    let state = FleetListenerState::production(receiver, provider, Some(local_id), busy_policy);
    if let Ok(mut g) = LISTENER_BUSY.lock() {
        *g = Some(busy_policy);
    }
    if let Ok(mut g) = LISTENER_SEATS.lock() {
        *g = Some(state.seats.clone());
    }
    // Why: #2916.
    let log = state.refusal_log.clone();
    let mut flush_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RefusalLog::WINDOW);
        loop {
            tokio::select! {
                _ = tick.tick() => { log.flush(std::time::Instant::now()); }
                _ = async { let _ = flush_shutdown.wait_for(|v| *v).await; } => return,
            }
        }
    });
    let app = router(state);
    serve_bounded(listener, app, ConnLimits::PRODUCTION, shutdown).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_fleet::{test_node, StaticIdentityProvider};
    use std::time::Duration;

    /// Why: #3505.
    #[test]
    fn a_refused_dispatchs_reply_carries_its_code() {
        let base = SubmissionReply::of(ReplyStatus::Accepted);
        let refused = darkmux_crew::engine_dispatch::EngineRefusal {
            code: "busy",
            message: "endpoint `tf` is serving `a` for a running dispatch; retry when it finishes".into(),
            waiting_on: None,
        };
        let err = anyhow::Error::from(refused).context("step `s` dispatch.internal");
        let (status, reply) = finished_reply(&base, Some(Err(err)));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!((reply.status, reply.code.as_deref()), (ReplyStatus::Error, Some("busy")));
        assert!(reply.reason.as_deref().is_some_and(|r| r.contains("retry when it finishes")), "{reply:?}");
        let (_, plain) = finished_reply(&base, Some(Err(anyhow::anyhow!("docker exited 125"))));
        assert_eq!(plain.code, None);
        assert!(!serde_json::to_string(&plain).unwrap().contains("\"code\""), "absent, not null");
    }

    const TOKEN: &str = "fleet-test-token";

    const CARD_TTL: Duration = Duration::from_secs(600);

    fn allow() -> AllowList {
        let mut m = AllowList::new();
        m.insert(
            "macbook-pro".into(),
            AcceptWorkEntry {
                node_id: Some("nLAPTOP".into()),
                profiles: Some(vec!["host".into(), "small".into(), "cloud".into()]),
                roles: Some(vec!["radio-host".into()]),
                images: None,
                workspace: Some(false),
                repos: None,
                extras: Default::default(),
            },
        );
        m
    }

    fn allow_profiles(_h: &Harness, profiles: &[&str]) {
        let listed = allow()["macbook-pro"].profiles.clone().unwrap();
        assert!(profiles.iter().all(|p| listed.iter().any(|l| l == p)), "{profiles:?} not in {listed:?}");
    }

    struct Harness {
        refusal_log: Arc<RefusalLog>,
        url: String,
        ran: Arc<Mutex<Vec<(String, String)>>>,
        seats: Arc<SeatBook>,
        allow: Arc<Mutex<AllowList>>,
        queue_slots: Arc<KeySlots<String>>,
        model_moved: Arc<std::sync::atomic::AtomicBool>,
        went_hosted: Arc<std::sync::atomic::AtomicBool>,
        token: Arc<Mutex<Option<String>>>,
        network: Arc<Switchable>,
        origins: Arc<Mutex<Vec<String>>>,
    }

    impl Harness {
        fn origins(&self) -> Vec<String> {
            self.origins.lock().unwrap().clone()
        }
    }

    /// The fields: the provider, each lookup's delay, lookups begun, and the first lookup held until release.
    struct Switchable(
        Mutex<StaticIdentityProvider>,
        Mutex<Duration>,
        std::sync::atomic::AtomicUsize,
        Mutex<Option<usize>>,
        std::sync::atomic::AtomicBool,
    );

    impl Switchable {
        fn slow(&self, d: Duration) {
            *self.1.lock().unwrap() = d;
        }

        /// Set before any request, so which lookup is held does not depend on when the test thread runs.
        /// Why: #3218.
        fn hold_from(&self, n: usize) {
            *self.3.lock().unwrap() = Some(n);
        }

        fn release(&self) {
            self.4.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn lookups(&self) -> usize {
            self.2.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn set(&self, peers: Vec<darkmux_fleet::NodeIdentity>, down: Option<&str>) {
            let mut g = self.0.lock().unwrap();
            g.peers = peers;
            g.down = down.map(str::to_string);
        }
    }

    impl IdentityProvider for Switchable {
        fn provider_name(&self) -> &str {
            "static"
        }
        fn identify(&self, peer: std::net::IpAddr) -> anyhow::Result<Option<darkmux_fleet::NodeIdentity>> {
            let n = self.2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.3.lock().unwrap().is_some_and(|from| n >= from) {
                while !self.4.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let delay = *self.1.lock().unwrap();
            std::thread::sleep(delay);
            self.0.lock().unwrap().identify(peer)
        }
        fn local_node(&self) -> anyhow::Result<darkmux_fleet::NodeIdentity> {
            self.0.lock().unwrap().local_node()
        }
        fn nodes(&self) -> anyhow::Result<Vec<darkmux_fleet::NodeIdentity>> {
            self.0.lock().unwrap().nodes()
        }
    }

    const TEST_BODY_READ_TIMEOUT: Duration = Duration::from_secs(2);

    const WIDE: QueueLimits = QueueLimits {
        budget: darkmux_fleet::WaitBudget { connection_lifetime: Duration::from_secs(3600), ..darkmux_fleet::WaitBudget::PRODUCTION },
        no_wait_max_age: Duration::from_secs(3600),
    };

    fn start(peer: Option<darkmux_fleet::NodeIdentity>, down: bool, job_ms: u64) -> Harness {
        start_with_preflight(peer, down, job_ms, Arc::new(|| Ok(())))
    }

    fn start_with_preflight(
        peer: Option<darkmux_fleet::NodeIdentity>,
        down: bool,
        job_ms: u64,
        config_preflight: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> Harness {
        start_full(peer, down, job_ms, config_preflight, BusyPolicy::Refuse, None, WIDE)
    }

    fn cloud_seat(concurrent_calls: Option<u32>) -> darkmux_fleet::WorkSeat {
        darkmux_fleet::WorkSeat::Unmanaged { endpoint: "cloud-endpoint".into(), label: "cloud-endpoint".into(), model: "gpt-x".into(), concurrent_calls }
    }

    fn test_resolution(requested: Option<&str>) -> ProfileResolution {
        use darkmux_fleet::WorkSeat;
        match requested {
            Some("utility") => ProfileResolution::UtilityOnly("utility".into()),
            Some("cloud") => ProfileResolution::Work { profile: "cloud".into(), seat: cloud_seat(None) },
            Some("small") => ProfileResolution::Work { profile: "small".into(), seat: WorkSeat::Local { model: "small".into() } },
            Some(p) => ProfileResolution::Work { profile: p.to_string(), seat: WorkSeat::Local { model: "big".into() } },
            None => ProfileResolution::Work { profile: "host".into(), seat: WorkSeat::Local { model: "big".into() } },
        }
    }

    fn start_full(
        peer: Option<darkmux_fleet::NodeIdentity>,
        down: bool,
        job_ms: u64,
        config_preflight: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
        busy_policy: BusyPolicy,
        cloud_calls: Option<u32>,
        queue_limits: QueueLimits,
    ) -> Harness {
        start_full_as(peer, down, job_ms, config_preflight, busy_policy, cloud_calls, queue_limits, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_full_as(
        peer: Option<darkmux_fleet::NodeIdentity>,
        down: bool,
        job_ms: u64,
        config_preflight: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
        busy_policy: BusyPolicy,
        cloud_calls: Option<u32>,
        queue_limits: QueueLimits,
        receiver_uid: Option<&str>,
    ) -> Harness {
        let allow_now = Arc::new(Mutex::new(allow()));
        let allow_read = allow_now.clone();
        let queue_slots = Arc::new(KeySlots::new(NODE_CAP));
        let model_moved = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let moved = model_moved.clone();
        let went_hosted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hosted_now = went_hosted.clone();
        let local = test_node("nSTUDIO", "studio", "100.64.0.2");
        let network = Arc::new(Switchable(
            Mutex::new(StaticIdentityProvider {
                local,
                peers: peer.into_iter().collect(),
                down: down.then(|| "daemon not running".to_string()),
            }),
            Mutex::new(Duration::ZERO),
            Default::default(),
            Mutex::new(None),
            Default::default(),
        ));
        let token_now = Arc::new(Mutex::new(Some(TOKEN.to_string())));
        let token_read = token_now.clone();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let ran_c = ran.clone();
        let origins = Arc::new(Mutex::new(Vec::new()));
        let origins_c = origins.clone();
        let seats = Arc::new(SeatBook::new());
        let refusal_log = Arc::new(RefusalLog::new());
        // Ended at the test budget's own lifetime, as production does at its own.
        let conn_limits = ConnLimits { conn_deadline: queue_limits.budget.connection_lifetime, ..ConnLimits::PRODUCTION };
        let state = FleetListenerState {
            receiver: "studio".into(),
            receiver_uid: receiver_uid.map(str::to_string),
            provider: network.clone(),
            local_node_id: Some("nSTUDIO".into()),
            token: Arc::new(move || token_read.lock().unwrap().clone()),
            allow_list: Arc::new(move || Ok(allow_read.lock().unwrap().clone())),
            resolve_profile: Arc::new(move |_role, requested| {
                if requested == Some("boom") {
                    panic!("the test resolver panics on purpose");
                }
                if requested.is_none() && hosted_now.load(std::sync::atomic::Ordering::SeqCst) {
                    return ProfileResolution::Work {
                        profile: "host".into(),
                        seat: cloud_seat(cloud_calls),
                    };
                }
                if requested.is_none() && moved.load(std::sync::atomic::Ordering::SeqCst) {
                    return ProfileResolution::Work {
                        profile: "host".into(),
                        seat: darkmux_fleet::WorkSeat::Local { model: "moved".into() },
                    };
                }
                match test_resolution(requested) {
                    ProfileResolution::Work { profile, seat: darkmux_fleet::WorkSeat::Unmanaged { .. } } => {
                        ProfileResolution::Work { profile, seat: cloud_seat(cloud_calls) }
                    }
                    other => other,
                }
            }),
            execute: Arc::new(move |job: WorkJob, profile: String, origin: String| {
                origins_c.lock().unwrap().push(origin);
                // "slow" runs ten times as long; "ms:<n>" runs n milliseconds.
                let ms = match job.message.strip_prefix("ms:") {
                    Some(n) => n.parse().expect("a test's ms:<n> message"),
                    None if job.message == "slow" => job_ms * 10,
                    None => job_ms,
                };
                std::thread::sleep(Duration::from_millis(ms));
                ran_c.lock().unwrap().push((job.session_id.wire(), profile.clone()));
                Ok(DispatchResult {
                    exit_code: 0,
                    stdout: format!("ran {} on {profile}", job.role_id),
                    stderr: String::new(),
                    session_id: job.session_id,
                    runtimes: Default::default(),
                    execution: None,
                    out_dir: None,
                    trajectory: None,
                    recorded: None,
                })
            }),
            seats: seats.clone(),
            busy_policy,
            queue_slots: queue_slots.clone(),
            queue_heartbeat: Duration::from_millis(100),
            queue_limits,
            body_read_timeout: TEST_BODY_READ_TIMEOUT,
            refusal_log: refusal_log.clone(),
            node_slots: Arc::new(KeySlots::new(NODE_CAP)),
            card_slots: Arc::new(KeySlots::new(CARD_NODE_CAP)),
            card_cache: Arc::new(crate::machine_card::CardCache::new(CARD_TTL)),
            identity_cache: Arc::new(IdentityCache::new()),
            config_preflight,
        };
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let port = std_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_listener).unwrap();
                let (_tx, rx) = tokio::sync::watch::channel(false);
                serve_bounded(l, router(state), conn_limits, rx).await;
            });
        });
        Harness { refusal_log, url: format!("http://127.0.0.1:{port}{}", darkmux_fleet::SUBMISSION_PATH), ran, seats, allow: allow_now, queue_slots, model_moved, went_hosted, token: token_now, network, origins }
    }

    fn laptop() -> darkmux_fleet::NodeIdentity {
        test_node("nLAPTOP", "macbook-pro", "127.0.0.1")
    }

    fn sender(nonce: &str) -> darkmux_types::session_id::SessionId {
        darkmux_types::session_id::SessionId::adhoc(
            darkmux_types::session_id::RunId::mission("m-1").unwrap(),
            "radio-host",
            nonce,
        )
    }

    fn relay(nonce: &str) -> String {
        darkmux_types::session_id::SessionId::relay(sender(nonce), "macbook-pro").wire()
    }

    fn job(session: &str, profile: Option<&str>) -> WorkJob {
        darkmux_fleet::build_work_job(
            "studio".into(),
            "radio-host".into(),
            "hello".into(),
            sender(session),
            profile.map(str::to_string),
            None,
            None,
            60,
            Some("macbook-pro".into()),
        )
    }

    fn post(h: &Harness, token: &str, j: WorkJob, wait: bool) -> (u16, SubmissionReply) {
        darkmux_fleet::post_submission(&h.url, token, &WorkSubmission::new(j, wait), Duration::from_secs(10)).unwrap()
    }

    #[test]
    fn an_allowed_peer_with_the_token_runs_in_scope_work_and_gets_the_result() {
        let h = start(Some(laptop()), false, 0);
        let (code, reply) = post(&h, TOKEN, job("s-ok", None), true);
        assert_eq!(code, 200, "{reply:?}");
        assert_eq!(reply.status, ReplyStatus::Completed);
        assert_eq!(reply.exit_code, Some(0));
        assert_eq!(reply.stdout.as_deref(), Some("ran radio-host on host"));
        assert_eq!(reply.profile.as_deref(), Some("host"));
        assert_eq!(reply.session_id.map(|s| s.wire()), Some(relay("s-ok")), "the receiver's own session id");
        assert_eq!(h.ran.lock().unwrap().as_slice(), &[(relay("s-ok"), "host".to_string())]);
    }

    #[test]
    fn refusals_come_back_at_once_with_the_reason() {
        let h = start(Some(laptop()), false, 0);
        let cases: Vec<(&str, WorkJob, u16, &str)> = vec![
            ("wrong-token", job("s1", None), 401, "fleet token is missing or does not match"),
            (TOKEN, job("s2", Some("coder-big")), 403, "not in the allow-list scope: profile coder-big"),
            (TOKEN, job("s3", Some("utility")), 403, "utility model"),
            (TOKEN, { let mut j = job("s4", None); j.workdir = Some("/x".into()); j }, 403, "working directory"),
            (TOKEN, { let mut j = job("s5", None); j.target_machine = "mini".into(); j }, 421, "this is studio, not mini"),
            (TOKEN, { let mut j = job("s6", None); j.role_id = "coder".into(); j }, 403, "not in the allow-list scope: role coder"),
            (TOKEN, { let mut j = job("s7", None); j.image = Some("evil.example/x".into()); j }, 403, "not in the allow-list scope: image"),
        ];
        for (token, j, want_code, want_reason) in cases {
            let (code, reply) = post(&h, token, j, true);
            assert_eq!(code, want_code, "{reply:?}");
            assert_eq!(reply.status, ReplyStatus::Refused);
            assert!(reply.reason.as_deref().unwrap_or("").contains(want_reason), "{reply:?}");
        }
        assert!(h.ran.lock().unwrap().is_empty(), "a refused request must never run");
    }

    #[test]
    fn a_node_not_on_the_allow_list_is_refused_by_name() {
        let h = start(Some(test_node("nPHONE", "phone", "127.0.0.1")), false, 0);
        let (code, reply) = post(&h, TOKEN, job("s", None), true);
        assert_eq!(code, 403);
        let said = reply.reason.unwrap();
        assert!(said.starts_with("studio does not accept work from phone"), "{said}");
        // The remedy carries the role, read from the body the extractor could not see.
        assert!(said.contains("--roles radio-host"), "{said}");
        assert!(h.ran.lock().unwrap().is_empty());
    }

    #[test]
    fn a_connection_the_provider_cannot_place_is_refused() {
        let h = start(None, false, 0);
        let (code, reply) = post(&h, TOKEN, job("s", None), true);
        assert_eq!(code, 403);
        assert!(reply.reason.unwrap().contains("did not come from a node"), "not on the overlay");
        let h = start(Some(laptop()), true, 0);
        let (code, reply) = post(&h, TOKEN, job("s", None), true);
        assert_eq!(code, 503);
        assert!(reply.reason.unwrap().contains("cannot tell which machine sent this request"));
        assert!(h.ran.lock().unwrap().is_empty());
    }

    /// Why: #2916.
    #[test]
    fn a_request_from_this_machines_own_node_is_refused() {
        let h = start(Some(test_node("nSTUDIO", "studio", "127.0.0.1")), false, 0);
        let (code, reply) = post(&h, TOKEN, job("s", None), true);
        // A hand-edited list might name nSTUDIO, so the refusal must name self regardless.
        assert_eq!(code, 403, "{reply:?}");
        assert!(reply.reason.unwrap().contains("does not take fleet work from itself"));
    }

    #[test]
    fn the_gate_covers_every_path() {
        let h = start(None, false, 0);
        let other = h.url.replace(darkmux_fleet::SUBMISSION_PATH, "/health");
        let resp = ureq::get(&other).set("Authorization", &format!("Bearer {TOKEN}")).call();
        match resp {
            Err(ureq::Error::Status(code, _)) => assert_eq!(code, 403),
            other => panic!("an ungated path answered: {other:?}"),
        }
    }

    fn get_card(url: &str, token: &str) -> (u16, serde_json::Value) {
        let resp = ureq::get(url).set("Authorization", &format!("Bearer {token}")).call();
        let (code, resp) = match resp {
            Ok(r) => (r.status(), r),
            Err(ureq::Error::Status(code, r)) => (code, r),
            Err(e) => panic!("no answer: {e}"),
        };
        (code, serde_json::from_reader(resp.into_reader()).unwrap_or(serde_json::Value::Null))
    }

    fn card_url(h: &Harness) -> String {
        h.url.replace(darkmux_fleet::SUBMISSION_PATH, darkmux_fleet::CARD_PATH)
    }

    #[test]
    fn a_card_read_states_the_verified_callers_entry_and_no_ones_elses() {
        let h = start(Some(laptop()), false, 0);
        h.allow.lock().unwrap().insert(
            "mini-1".into(),
            AcceptWorkEntry {
                node_id: Some("nMINI".into()),
                profiles: Some(vec!["secret-profile".into()]),
                roles: Some(vec!["radio-host".into()]),
                images: None,
                workspace: Some(true),
                repos: None,
                extras: Default::default(),
            },
        );
        let (code, body) = get_card(&card_url(&h), TOKEN);
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["grant"]["state"], "listed");
        assert_eq!(body["grant"]["accepts"]["peer_name"], "macbook-pro");
        assert_eq!(body["grant"]["accepts"]["profiles"], serde_json::json!(["host", "small", "cloud"]));
        assert_eq!(body["grant"]["accepts"]["roles"], serde_json::json!(["radio-host"]));
        assert_eq!(body["grant"]["accepts"]["workspace"], false);
        assert_eq!(body["card"]["card_schema_version"], crate::machine_card::CARD_SCHEMA_VERSION);
        assert!(body["card"].get("grant").is_none() && body["card"].get("accepts").is_none(), "the card itself states no grant: {body}");
        let text = body.to_string();
        assert!(!text.contains("mini-1") && !text.contains("secret-profile"), "another sender's grant leaked: {text}");
    }

    #[test]
    fn a_verified_node_with_no_allow_list_entry_still_gets_the_card_and_the_grant_says_not_listed() {
        let h = start(Some(test_node("nPHONE", "phone", "127.0.0.1")), false, 0);
        let (code, body) = get_card(&card_url(&h), TOKEN);
        assert_eq!(code, 200, "a machine that grants nothing is still visible: {body}");
        assert_eq!(body["grant"], serde_json::json!({"state": "not_listed"}));
        assert_eq!(body["card"]["card_schema_version"], crate::machine_card::CARD_SCHEMA_VERSION);
        assert_eq!(h.refusal_log.written.load(std::sync::atomic::Ordering::SeqCst), 0, "a read is not a refusal");
        let (code, reply) = post(&h, TOKEN, job("s-phone", None), true);
        assert_eq!(code, 403, "{reply:?}");
        assert!(reply.reason.unwrap().starts_with("studio does not accept work from phone"));
    }

    #[test]
    fn an_allow_list_that_cannot_say_states_an_unknown_grant_and_still_serves_the_card() {
        let h = start(Some(laptop()), false, 0);
        h.allow.lock().unwrap().insert(
            "macbook-pro-again".into(),
            AcceptWorkEntry {
                node_id: Some("nLAPTOP".into()),
                profiles: Some(vec!["host".into()]),
                roles: None,
                images: None,
                workspace: None,
                repos: None,
                extras: Default::default(),
            },
        );
        let (code, body) = get_card(&card_url(&h), TOKEN);
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["grant"], serde_json::json!({"state": "unknown"}));
        assert!(body["card"]["profiles"].is_array(), "the card is intact: {body}");
    }

    /// Refused with the listener's own sentence, so a refused machine reads apart from one with it off.
    #[test]
    fn a_card_read_is_refused_at_the_gate_when_the_caller_cannot_be_authenticated() {
        let h = start(Some(laptop()), false, 0);
        let (code, body) = get_card(&card_url(&h), "wrong-token");
        assert_eq!(code, 401, "{body}");
        assert!(body["reason"].as_str().unwrap().contains("fleet token is missing or does not match"), "{body}");
        let h = start(None, false, 0);
        let (code, body) = get_card(&card_url(&h), TOKEN);
        assert_eq!(code, 403, "{body}");
        assert!(body["reason"].as_str().unwrap().contains("did not come from a node"), "{body}");
        assert!(body.get("card").is_none() && body.get("grant").is_none());
        let h = start(Some(laptop()), true, 0);
        let (code, body) = get_card(&card_url(&h), TOKEN);
        assert_eq!(code, 503, "{body}");
        assert!(body["reason"].as_str().unwrap().contains("cannot tell which machine sent this request"), "{body}");
    }

    #[test]
    fn refused_card_reads_share_the_per_address_log_budget() {
        let h = start(None, false, 0);
        for _ in 0..30 {
            assert_eq!(get_card(&card_url(&h), TOKEN).0, 403);
        }
        assert_eq!(h.refusal_log.written.load(std::sync::atomic::Ordering::SeqCst), u64::from(RefusalLog::PER_WINDOW));
    }

    #[test]
    fn card_reads_are_served_from_the_card_cache_and_the_card_says_so() {
        let h = start(Some(laptop()), false, 0);
        let (_, first) = get_card(&card_url(&h), TOKEN);
        std::thread::sleep(Duration::from_millis(30));
        let (_, second) = get_card(&card_url(&h), TOKEN);
        assert_eq!(first["card"]["generated_at_ms"], second["card"]["generated_at_ms"], "the second read gathered again");
        assert_eq!(second["card"]["cache_ttl_ms"], CARD_TTL.as_millis() as u64);
    }

    #[test]
    fn card_reads_reuse_an_identity_lookup_and_jobs_never_do() {
        let lookups = |h: &Harness| h.network.2.load(std::sync::atomic::Ordering::SeqCst);
        let h = start(Some(laptop()), false, 0);
        assert_eq!(get_card(&card_url(&h), TOKEN).0, 200);
        assert_eq!(get_card(&card_url(&h), TOKEN).0, 200);
        assert_eq!(lookups(&h), 1, "the second card read reused the first's lookup");
        let h = start(Some(laptop()), false, 0);
        assert_eq!(post(&h, TOKEN, job("s-a", None), true).0, 200);
        assert_eq!(post(&h, TOKEN, job("s-b", None), true).0, 200);
        assert_eq!(lookups(&h), 2, "every job is placed by the provider, so untrust and a node leaving take effect at once");
    }

    /// Why: #3004.
    #[test]
    fn a_peer_whose_jobs_hold_every_job_connection_can_still_read_the_card() {
        use std::io::Write;
        const { assert!(PER_IP_CONNECTIONS >= NODE_CAP + CARD_NODE_CAP) };
        let h = start(Some(laptop()), false, 0);
        let addr = h.url.trim_start_matches("http://").split('/').next().unwrap().to_string();
        let mut held = Vec::new();
        for _ in 0..NODE_CAP {
            let mut s = std::net::TcpStream::connect(&addr).unwrap();
            s.write_all(b"POST /fleet/work HTTP/1.1\r\nHost: x\r\n").unwrap();
            held.push(s);
        }
        std::thread::sleep(Duration::from_millis(150));
        let (code, body) = get_card(&card_url(&h), TOKEN);
        assert_eq!(code, 200, "{NODE_CAP} connections held for jobs starved the card read: {body}");
    }

    /// Why: #2947.
    #[test]
    fn a_bad_config_receiver_refuses_the_submission_synchronously() {
        let h = start_with_preflight(
            Some(laptop()),
            false,
            0,
            Arc::new(|| Err("dispatch: refusing to start: bad config (#2947) `seroius`".to_string())),
        );
        let (code, reply) = post(&h, TOKEN, job("s-bad", None), false);
        assert_eq!(code, 503, "{reply:?}");
        assert_eq!(reply.status, ReplyStatus::Refused);
        let reason = reply.reason.unwrap_or_default();
        assert!(reason.contains("`seroius`") && reason.contains("darkmux doctor"), "{reason}");
        // Why: #2947.
        assert!(reason.contains("restart `darkmux serve`"), "{reason}");
        assert!(h.seats.running().is_empty(), "a seat was taken");
        assert!(h.ran.lock().unwrap().is_empty(), "the job ran");
    }

    /// Why: #2947.
    #[serial_test::serial]
    #[test]
    fn the_production_submission_preflight_is_the_dispatch_scope_preflight() {
        let prev = std::env::var("DARKMUX_THERMAL_PAUSE_AT").ok();
        unsafe { std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", "seroius") };
        let state = FleetListenerState::production(
            "studio".into(),
            Arc::new(StaticIdentityProvider { local: test_node("nS", "studio", "100.64.0.2"), peers: vec![], down: None }),
            None,
            BusyPolicy::Refuse,
        );
        let r = (state.config_preflight)();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_THERMAL_PAUSE_AT", v),
                None => std::env::remove_var("DARKMUX_THERMAL_PAUSE_AT"),
            }
        }
        let err = r.unwrap_err();
        assert!(err.contains("dispatch: refusing to start") && err.contains("`seroius`"), "{err}");
    }

    #[test]
    fn a_busy_local_model_says_so_at_once_and_frees_the_seat_when_done() {
        let h = start(Some(laptop()), false, 600);
        let (code, reply) = post(&h, TOKEN, job("s-long", None), false);
        assert_eq!(code, 202, "{reply:?}");
        assert_eq!(reply.status, ReplyStatus::Accepted);
        let started = std::time::Instant::now();
        let (code, reply) = post(&h, TOKEN, job("s-second", None), true);
        assert_eq!(code, 503);
        let reason = reply.reason.unwrap();
        assert!(reason.starts_with("busy: studio"), "{reason}");
        assert!(reason.contains(&format!("{} is running on big", relay("s-long"))), "names what is running: {reason}");
        assert!(started.elapsed() < Duration::from_millis(500), "busy is answered at once, not queued");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !h.seats.running().is_empty() {
            assert!(std::time::Instant::now() < deadline, "the seat never freed");
            std::thread::sleep(Duration::from_millis(20));
        }
        let (code, _) = post(&h, TOKEN, job("s-third", None), true);
        assert_eq!(code, 200);
    }

    /// Why: #2916.
    #[test]
    fn a_job_on_another_local_model_is_not_busy() {
        let h = start(Some(laptop()), false, 600);
        allow_profiles(&h, &["host", "small", "cloud"]);
        let (code, _) = post(&h, TOKEN, job("s-big", None), false);
        assert_eq!(code, 202);
        let (code, reply) = post(&h, TOKEN, job("s-small", Some("small")), true);
        assert_eq!(code, 200, "a different local model is a different seat: {reply:?}");
        assert_eq!(reply.status, ReplyStatus::Completed);
    }

    /// Why: #2916, #3035.
    #[test]
    fn jobs_on_an_endpoint_run_together_up_to_its_concurrent_calls() {
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Refuse, Some(2), WIDE);
        allow_profiles(&h, &["host", "small", "cloud"]);
        assert_eq!(post(&h, TOKEN, job("c1", Some("cloud")), false).0, 202);
        assert_eq!(post(&h, TOKEN, job("c2", Some("cloud")), false).0, 202, "the second job fits a concurrency of 2");
        let (code, reply) = post(&h, TOKEN, job("c3", Some("cloud")), true);
        assert_eq!(code, 503, "{reply:?}");
        let reason = reply.reason.unwrap();
        assert!(reason.contains("limits.concurrent_calls") && reason.contains("cloud-endpoint"), "{reason}");
        assert_eq!(post(&h, TOKEN, job("l1", None), false).0, 202);
    }

    #[test]
    fn a_repeated_sender_session_takes_two_seats_and_the_cap_holds() {
        let h = start_full(Some(laptop()), false, 300, Arc::new(|| Ok(())), BusyPolicy::Refuse, Some(2), WIDE);
        allow_profiles(&h, &["host", "small", "cloud"]);
        let slow = |session: &str| {
            let mut j = job(session, Some("cloud"));
            j.message = "slow".into();
            j
        };
        assert_eq!(post(&h, TOKEN, job("dup", Some("cloud")), false).0, 202);
        assert_eq!(post(&h, TOKEN, slow("dup"), false).0, 202, "same session id, second seat");
        assert_eq!(h.seats.running().len(), 2, "two claims, one session id");
        // Freeing by session id would free both seats here.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while h.seats.running().len() > 1 {
            assert!(std::time::Instant::now() < deadline, "the fast dup never finished");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(post(&h, TOKEN, slow("o1"), false).0, 202, "one seat is free");
        let (code, reply) = post(&h, TOKEN, slow("o2"), true);
        assert_eq!(code, 503, "the cap of 2 holds while the other dup runs: {reply:?}");
    }

    #[test]
    fn a_resolver_panic_is_a_503_that_does_not_blame_the_config() {
        let h = start(Some(laptop()), false, 0);
        let (code, reply) = post(&h, TOKEN, job("s-boom", Some("boom")), true);
        assert_eq!(code, 503, "{reply:?}");
        assert_eq!(reply.refusal, Some(darkmux_fleet::RefusalCode::BadConfig), "{reply:?}");
        let reason = reply.reason.unwrap();
        assert!(reason.contains("could not resolve a profile"), "{reason}");
        assert!(!reason.contains("config is fixed"), "{reason}");
        assert!(h.seats.running().is_empty() && h.ran.lock().unwrap().is_empty(), "nothing ran");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_told_it_waits_then_runs() {
        let h = start_full(Some(laptop()), false, 500, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let mut progress = Vec::new();
        let (code, reply) = darkmux_fleet::post_submission_with_progress(
            &h.url,
            TOKEN,
            &WorkSubmission::new(job("s-second", None), true),
            Duration::from_secs(10),
            &mut |r| progress.push(r.clone()),
        )
        .unwrap();
        assert_eq!(code, 200, "{reply:?}");
        assert_eq!(reply.status, ReplyStatus::Completed, "{reply:?}");
        assert_eq!(reply.stdout.as_deref(), Some("ran radio-host on host"));
        assert!(!progress.is_empty(), "the sender was never told it waits");
        let first = progress[0].reason.clone().unwrap();
        assert!(first.contains("queued") && first.contains(&relay("s-first")), "{first}");
        let ran = h.ran.lock().unwrap().clone();
        assert_eq!(ran.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>(), vec![relay("s-first"), relay("s-second")]);
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_without_wait_is_answered_queued_and_still_runs() {
        let h = start_full(Some(laptop()), false, 300, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let started = std::time::Instant::now();
        let (code, reply) = post(&h, TOKEN, job("s-second", None), false);
        assert_eq!(code, 202, "{reply:?}");
        assert_eq!(reply.status, ReplyStatus::Queued);
        assert!(started.elapsed() < Duration::from_millis(250), "answered at once");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while h.ran.lock().unwrap().len() < 2 {
            assert!(std::time::Instant::now() < deadline, "the queued job never ran");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Why: #2916.
    #[test]
    fn the_busy_settings_are_reported_to_this_machine_only() {
        *LISTENER_BUSY.lock().unwrap() = Some(BusyPolicy::Queue);
        let local = listener_busy(true).unwrap();
        assert_eq!(serde_json::to_value(local).unwrap(), serde_json::json!({ "policy": "queue" }));
        assert!(listener_busy(false).is_none(), "a peer sees nothing");
        // Process-global: leave it as the process started.
        *LISTENER_BUSY.lock().unwrap() = None;
    }

    fn wait_ran(h: &Harness, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while h.ran.lock().unwrap().len() < n {
            assert!(std::time::Instant::now() < deadline, "only {:?} ran", h.ran.lock().unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_idle(h: &Harness) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let slots_free = (0..NODE_CAP).map(|_| h.queue_slots.try_take("macbook-pro".into())).collect::<Vec<_>>();
            if h.seats.running().is_empty() && slots_free.iter().all(Option::is_some) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "the listener never went idle: {:?}", h.seats.running());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn post_in_background(h: &Harness, j: WorkJob) -> std::thread::JoinHandle<(u16, SubmissionReply, Vec<SubmissionReply>)> {
        let url = h.url.clone();
        std::thread::spawn(move || {
            let mut heard = Vec::new();
            let (code, r) = darkmux_fleet::post_submission_with_progress(
                &url,
                TOKEN,
                &WorkSubmission::new(j, true),
                Duration::from_secs(20),
                &mut |p| heard.push(p.clone()),
            )
            .unwrap();
            (code, r, heard)
        })
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_when_its_sender_was_untrusted_while_it_waited() {
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let waiting = post_in_background(&h, job("s-queued", None));
        std::thread::sleep(Duration::from_millis(200));
        h.allow.lock().unwrap().clear();
        let (_, reply, heard) = waiting.join().unwrap();
        assert!(!heard.is_empty(), "it was queued first");
        assert_eq!(reply.status, ReplyStatus::Refused, "{reply:?}");
        assert!(reply.reason.unwrap().contains("does not accept work from macbook-pro"));
        wait_idle(&h);
        assert_eq!(h.ran.lock().unwrap().len(), 1, "only the first job ran");
    }

    /// Why: #2916.
    #[test]
    fn a_no_wait_queued_job_never_runs_after_untrust() {
        let h = start_full(Some(laptop()), false, 400, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        assert_eq!(post(&h, TOKEN, job("s-queued", None), false).1.status, ReplyStatus::Queued);
        h.allow.lock().unwrap().clear();
        wait_ran(&h, 1);
        wait_idle(&h);
        assert_eq!(h.ran.lock().unwrap().len(), 1, "the queued job ran after untrust");
    }

    fn queue_then(revoke: impl FnOnce(&Harness)) -> (Harness, SubmissionReply) {
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let waiting = post_in_background(&h, job("s-queued", None));
        std::thread::sleep(Duration::from_millis(200));
        revoke(&h);
        let (_, reply, heard) = waiting.join().unwrap();
        assert!(!heard.is_empty(), "it was queued first");
        wait_ran(&h, 1);
        wait_idle(&h);
        assert_eq!(h.ran.lock().unwrap().len(), 1, "the queued job ran after it was revoked: {reply:?}");
        (h, reply)
    }

    fn refused_because(reply: &SubmissionReply, needle: &str) {
        assert_eq!(reply.status, ReplyStatus::Refused, "{reply:?}");
        let reason = reply.reason.clone().unwrap_or_default();
        assert!(reason.contains(needle), "wanted {needle:?} in: {reason}");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_after_the_fleet_token_rotates() {
        let (_, reply) = queue_then(|h| *h.token.lock().unwrap() = Some("rotated-token".into()));
        refused_because(&reply, "fleet token is missing or does not match");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_after_the_fleet_token_is_removed() {
        let (_, reply) = queue_then(|h| *h.token.lock().unwrap() = None);
        refused_because(&reply, "no fleet token configured");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_after_its_sender_leaves_the_network() {
        let (_, reply) = queue_then(|h| h.network.set(vec![], None));
        refused_because(&reply, "did not come from a node");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_when_the_identity_provider_is_down() {
        let (_, reply) = queue_then(|h| h.network.set(vec![laptop()], Some("daemon not running")));
        refused_because(&reply, "cannot tell which machine sent this request");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_when_another_node_holds_its_senders_address() {
        let (_, reply) = queue_then(|h| {
            h.allow.lock().unwrap().insert(
                "phone".into(),
                AcceptWorkEntry {
                    node_id: Some("nPHONE".into()),
                    profiles: Some(vec!["host".into()]),
                    roles: Some(vec!["radio-host".into()]),
                    images: None,
                    workspace: Some(false),
                    repos: None,
                    extras: Default::default(),
                },
            );
            h.network.set(vec![test_node("nPHONE", "phone", "127.0.0.1")], None);
        });
        refused_because(&reply, "did not come from a node");
    }

    /// Why: #2916.
    #[test]
    fn an_untrust_during_the_rechecks_identity_lookup_is_seen() {
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let waiting = post_in_background(&h, job("s-queued", None));
        std::thread::sleep(Duration::from_millis(200));
        // The recheck's lookup starts when the first job ends, and the untrust lands inside it.
        h.network.slow(Duration::from_millis(800));
        wait_ran(&h, 1);
        std::thread::sleep(Duration::from_millis(300));
        h.allow.lock().unwrap().clear();
        let (_, reply, _) = waiting.join().unwrap();
        refused_because(&reply, "does not accept work from macbook-pro");
        assert_eq!(h.ran.lock().unwrap().len(), 1, "the queued job ran");
    }

    /// Why: #2916, #3218.
    #[test]
    fn a_sender_that_hangs_up_during_the_recheck_never_runs() {
        use std::io::{Read, Write};
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        // Lookups 0 and 1 are the gate's; lookup 2 is the waiter's recheck.
        h.network.hold_from(2);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let body = serde_json::to_vec(&WorkSubmission::new(job("s-gone", None), true)).unwrap();
        let addr = h.url.trim_start_matches("http://").split('/').next().unwrap().to_string();
        let mut sock = std::net::TcpStream::connect(&addr).unwrap();
        write!(
            sock,
            "POST {} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            darkmux_fleet::SUBMISSION_PATH,
            body.len()
        )
        .unwrap();
        sock.write_all(&body).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 4096];
        while !String::from_utf8_lossy(&got).contains("\"queued\"") {
            let n = sock.read(&mut b).unwrap();
            assert!(n > 0, "the listener closed before saying queued");
            got.extend_from_slice(&b[..n]);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while h.network.lookups() < 3 {
            assert!(std::time::Instant::now() < deadline, "the recheck never looked the sender up");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(h.ran.lock().unwrap().len(), 1, "the first job ended before the recheck");
        assert!(!h.seats.running().is_empty(), "the waiter should hold the seat, mid-recheck");
        drop(sock);
        h.network.slow(Duration::from_millis(1_200));
        h.network.release();
        wait_idle(&h);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(h.ran.lock().unwrap().len(), 1, "a job whose sender hung up during its recheck ran");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_when_its_entry_is_narrowed_while_it_waits() {
        let (_, reply) = queue_then(|h| {
            h.allow.lock().unwrap().get_mut("macbook-pro").unwrap().profiles = Some(vec!["small".into()]);
        });
        refused_because(&reply, "not in the allow-list scope: profile host");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_runs_under_its_entrys_current_name() {
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let waiting = post_in_background(&h, job("s-queued", None));
        std::thread::sleep(Duration::from_millis(200));
        {
            let mut a = h.allow.lock().unwrap();
            let entry = a.remove("macbook-pro").unwrap();
            a.insert("laptop".into(), entry);
        }
        let (_, reply, _) = waiting.join().unwrap();
        assert_eq!(reply.status, ReplyStatus::Completed, "{reply:?}");
        assert_eq!(h.origins(), vec!["macbook-pro".to_string(), "laptop".to_string()]);
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_when_the_receivers_config_went_bad_while_it_waited() {
        let bad = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let b = bad.clone();
        let preflight: Arc<dyn Fn() -> Result<(), String> + Send + Sync> = Arc::new(move || {
            if b.load(std::sync::atomic::Ordering::SeqCst) {
                Err("dispatch: refusing to start: bad config `seroius`".into())
            } else {
                Ok(())
            }
        });
        let h = start_full(Some(laptop()), false, 600, preflight, BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let waiting = post_in_background(&h, job("s-queued", None));
        std::thread::sleep(Duration::from_millis(200));
        bad.store(true, std::sync::atomic::Ordering::SeqCst);
        let (_, reply, _) = waiting.join().unwrap();
        assert_eq!(reply.status, ReplyStatus::Refused, "{reply:?}");
        assert!(reply.reason.unwrap().contains("`seroius`"));
        assert_eq!(h.ran.lock().unwrap().len(), 1, "only the first job ran");
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_is_refused_when_its_profile_moved_to_another_model() {
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let waiting = post_in_background(&h, job("s-queued", None));
        std::thread::sleep(Duration::from_millis(200));
        h.model_moved.store(true, std::sync::atomic::Ordering::SeqCst);
        let (_, reply, _) = waiting.join().unwrap();
        assert_eq!(reply.status, ReplyStatus::Refused, "{reply:?}");
        assert!(reply.reason.unwrap().contains("different model"));
        assert_eq!(h.ran.lock().unwrap().len(), 1, "only the first job ran");
    }

    fn managed_only(mut j: WorkJob) -> WorkJob {
        j.boundary = Some(darkmux_fleet::Boundary::ManagedOnly);
        j
    }

    fn check(mut j: WorkJob) -> WorkJob {
        j.mode = darkmux_fleet::SubmissionMode::Check;
        j
    }

    #[test]
    fn a_managed_only_job_is_refused_on_a_hosted_profile_and_runs_on_a_managed_one() {
        let h = start(Some(laptop()), false, 0);
        let (code, reply) = post(&h, TOKEN, managed_only(job("s-managed", Some("host"))), true);
        assert_eq!((code, reply.status), (200, ReplyStatus::Completed), "{reply:?}");
        let (code, reply) = post(&h, TOKEN, managed_only(job("s-hosted", Some("cloud"))), true);
        assert_eq!((code, reply.status, reply.refusal), (403, ReplyStatus::Refused, Some(darkmux_fleet::RefusalCode::Boundary)), "{reply:?}");
        assert!(reply.reason.unwrap().contains("hosted endpoint"), "the sentence says why");
        let (code, reply) = post(&h, TOKEN, job("s-free", Some("cloud")), true);
        assert_eq!((code, reply.status), (200, ReplyStatus::Completed), "no boundary, no restriction: {reply:?}");
        assert_eq!(h.ran.lock().unwrap().len(), 2, "the refused job never ran");
    }

    #[test]
    fn a_boundary_the_receiver_does_not_know_is_refused() {
        let h = start(Some(laptop()), false, 0);
        let mut j = job("s-future", Some("host"));
        j.boundary = Some(darkmux_fleet::Boundary::Unknown);
        let (code, reply) = post(&h, TOKEN, j, true);
        assert_eq!((code, reply.refusal), (403, Some(darkmux_fleet::RefusalCode::Boundary)), "{reply:?}");
        assert!(h.ran.lock().unwrap().is_empty());
    }

    /// Why: #3028.
    #[test]
    fn a_job_for_the_former_name_with_the_receivers_uid_is_taken_over_http() {
        let h = start_full_as(Some(laptop()), false, 0, Arc::new(|| Ok(())), BusyPolicy::Refuse, None, WIDE, Some("UID-STUDIO"));
        let mut former = job("s-old", None);
        former.target_machine = "m1-max-32gb-studio".into();
        former.target_machine_uid = Some("uid-studio".into());
        let (code, reply) = post(&h, TOKEN, former.clone(), true);
        assert_eq!((code, reply.status), (200, ReplyStatus::Completed), "{reply:?}");
        let mut check = former;
        check.mode = darkmux_fleet::SubmissionMode::Check;
        check.session_id = sender("s-old-check");
        let (_, reply) = post(&h, TOKEN, check, false);
        assert_eq!(reply.status, ReplyStatus::Checked, "{reply:?}");
        let mut other = job("s-other", None);
        other.target_machine_uid = Some("UID-ELSEWHERE".into());
        let (code, reply) = post(&h, TOKEN, other, true);
        assert_eq!((code, reply.refusal), (421, Some(darkmux_fleet::RefusalCode::Misaddressed)), "{reply:?}");
    }

    #[test]
    fn each_refusal_reaches_the_sender_with_its_code() {
        use darkmux_fleet::RefusalCode as C;
        let h = start(Some(laptop()), false, 0);
        let cases: Vec<(&str, WorkJob, C)> = vec![
            ("wrong-token", job("c1", None), C::Token),
            (TOKEN, job("c2", Some("coder-big")), C::ProfileNotAllowed),
            (TOKEN, job("c3", Some("utility")), C::ProfileNotAllowed),
            (TOKEN, { let mut j = job("c4", None); j.workdir = Some("/x".into()); j }, C::WorkspaceNotAllowed),
            (TOKEN, { let mut j = job("c5", None); j.target_machine = "mini".into(); j }, C::Misaddressed),
            (TOKEN, { let mut j = job("c6", None); j.role_id = "coder".into(); j }, C::RoleNotAllowed),
            (TOKEN, { let mut j = job("c7", None); j.image = Some("evil.example/x".into()); j }, C::ImageNotAllowed),
        ];
        for (token, j, want) in cases {
            let (_, reply) = post(&h, token, j, true);
            assert_eq!(reply.refusal, Some(want), "{reply:?}");
        }
    }

    /// Deterministic: the first job holds the seat until the flip, and the waiter is decided after it frees.
    #[test]
    fn a_queued_managed_only_job_is_refused_when_its_profile_went_hosted_while_it_waited() {
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let waiting = post_in_background(&h, managed_only(job("s-queued", None)));
        std::thread::sleep(Duration::from_millis(200));
        h.went_hosted.store(true, std::sync::atomic::Ordering::SeqCst);
        let (_, reply, heard) = waiting.join().unwrap();
        assert!(!heard.is_empty(), "it was queued first, on its managed seat");
        assert_eq!(reply.status, ReplyStatus::Refused, "{reply:?}");
        assert_eq!(reply.refusal, Some(darkmux_fleet::RefusalCode::Boundary), "{reply:?}");
        wait_idle(&h);
        assert_eq!(h.ran.lock().unwrap().len(), 1, "only the first job ran");
    }

    #[test]
    fn a_check_answers_what_a_run_would_meet_and_runs_nothing() {
        let h = start(Some(laptop()), false, 0);
        let (code, reply) = post(&h, TOKEN, check(managed_only(job("k1", Some("host")))), true);
        assert_eq!((code, reply.status), (200, ReplyStatus::Checked), "{reply:?}");
        assert_eq!(reply.profile.as_deref(), Some("host"));
        assert_eq!(
            reply.check,
            Some(darkmux_fleet::CheckReport { endpoint: darkmux_fleet::EndpointClass::Managed, seat: darkmux_fleet::SeatOutlook::Free })
        );
        assert_eq!(reply.session_id, None, "no session was minted for a check");
        let (_, hosted) = post(&h, TOKEN, check(job("k2", Some("cloud"))), true);
        assert_eq!(hosted.check.unwrap().endpoint, darkmux_fleet::EndpointClass::Unmanaged);
        assert!(h.ran.lock().unwrap().is_empty(), "a check ran a job");
        assert!(h.seats.running().is_empty(), "a check held a seat");
    }

    #[test]
    fn a_check_is_refused_exactly_as_a_run_would_be() {
        use darkmux_fleet::RefusalCode as C;
        let h = start_full(Some(laptop()), false, 800, Arc::new(|| Ok(())), BusyPolicy::Refuse, None, WIDE);
        let cases: Vec<(&str, WorkJob, C)> = vec![
            ("wrong-token", check(job("k1", None)), C::Token),
            (TOKEN, check(job("k2", Some("coder-big"))), C::ProfileNotAllowed),
            (TOKEN, check({ let mut j = job("k4", None); j.role_id = "coder".into(); j }), C::RoleNotAllowed),
            (TOKEN, check(managed_only(job("k5", Some("cloud")))), C::Boundary),
        ];
        for (token, j, want) in cases {
            let mut run = j.clone();
            run.mode = darkmux_fleet::SubmissionMode::Run;
            let (_, checked) = post(&h, token, j, true);
            let (_, ran) = post(&h, token, run, false);
            assert_eq!(checked.status, ReplyStatus::Refused, "{checked:?}");
            assert_eq!(checked.refusal, Some(want), "{checked:?}");
            assert_eq!(ran.refusal, Some(want), "the run is refused the same way: {ran:?}");
        }
        assert_eq!(post(&h, TOKEN, job("k-first", None), false).0, 202);
        let (_, busy) = post(&h, TOKEN, check(job("k6", None)), true);
        assert_eq!((busy.status, busy.refusal), (ReplyStatus::Refused, Some(C::Busy)), "{busy:?}");
        wait_ran(&h, 1);
        wait_idle(&h);
        let (_, free) = post(&h, TOKEN, check(job("k7", None)), true);
        assert_eq!(free.status, ReplyStatus::Checked, "the seat is free again: {free:?}");
        assert_eq!(h.ran.lock().unwrap().len(), 1, "no check ran anything");
    }

    #[test]
    fn a_check_on_a_busy_seat_under_queue_says_would_queue_and_takes_no_slot() {
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("q-first", None), false).0, 202);
        for i in 0..NODE_CAP + 2 {
            let (_, reply) = post(&h, TOKEN, check(job(&format!("q-check-{i}"), None)), true);
            assert_eq!(reply.check.map(|c| c.seat), Some(darkmux_fleet::SeatOutlook::WouldQueue), "check {i}: {reply:?}");
        }
        wait_ran(&h, 1);
        wait_idle(&h);
        assert_eq!(h.ran.lock().unwrap().len(), 1, "no check ran, and none was queued to run");
    }

    #[test]
    fn a_check_when_the_peers_queue_is_full_is_refused_busy() {
        let h = start_full(Some(laptop()), false, 1_500, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("f-first", None), false).0, 202);
        let _slots: Vec<_> = (0..NODE_CAP).map(|_| h.queue_slots.try_take("macbook-pro".into()).unwrap()).collect();
        let (_, reply) = post(&h, TOKEN, check(job("f-check", None)), true);
        assert_eq!((reply.status, reply.refusal), (ReplyStatus::Refused, Some(darkmux_fleet::RefusalCode::Busy)), "{reply:?}");
    }

    #[test]
    fn a_newer_minor_is_refused_with_the_version_code_over_the_wire() {
        let h = start(Some(laptop()), false, 0);
        let mut newer = WorkSubmission::new(job("v1", None), true);
        newer.schema = "8.9".into();
        let (code, reply) =
            darkmux_fleet::post_submission(&h.url, TOKEN, &newer, Duration::from_secs(10)).unwrap();
        assert_eq!((code, reply.refusal), (400, Some(darkmux_fleet::RefusalCode::Version)), "{reply:?}");
        let reason = reply.reason.unwrap();
        assert!(reason.contains("v8.9") && reason.contains(&format!("v{}", darkmux_fleet::WORK_JOB_SCHEMA_VERSION)), "{reason}");
        assert!(h.ran.lock().unwrap().is_empty());
    }

    /// Why: #2916.
    #[test]
    fn a_waiting_sender_that_hangs_up_frees_its_slot_and_its_job_never_runs() {
        use std::io::{Read, Write};
        let h = start_full(Some(laptop()), false, 1_500, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        let body = serde_json::to_vec(&WorkSubmission::new(job("s-gone", None), true)).unwrap();
        let addr = h.url.trim_start_matches("http://").split('/').next().unwrap().to_string();
        let mut sock = std::net::TcpStream::connect(&addr).unwrap();
        write!(
            sock,
            "POST {} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            darkmux_fleet::SUBMISSION_PATH,
            body.len()
        )
        .unwrap();
        sock.write_all(&body).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 4096];
        while !String::from_utf8_lossy(&got).contains("\"queued\"") {
            let n = sock.read(&mut b).unwrap();
            assert!(n > 0, "the listener closed before saying queued");
            got.extend_from_slice(&b[..n]);
        }
        drop(sock);
        // The wait itself notices the hang-up, so the slot frees while the first job still runs. Why: #2916.
        let deadline = std::time::Instant::now() + Duration::from_millis(1_000);
        loop {
            let slots: Vec<_> = (0..NODE_CAP).map(|_| h.queue_slots.try_take("macbook-pro".into())).collect();
            if slots.iter().all(Option::is_some) {
                break;
            }
            drop(slots);
            assert!(std::time::Instant::now() < deadline, "the hung-up waiter still holds its queue slot");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(h.ran.lock().unwrap().is_empty(), "the first job was still running when the slot freed");
        wait_ran(&h, 1);
        wait_idle(&h);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(h.ran.lock().unwrap().len(), 1, "the abandoned job ran");
    }

    /// Why: #3647.
    #[test]
    fn a_waited_jobs_connection_outlasts_its_queue_and_its_senders_wait() {
        for timeout_seconds in [1, 60, 300, 600, 1800, 3600] {
            let j = WorkJob { timeout_seconds, ..job("s-fit", None) };
            // Measured from after the call, so the clock moving during it never counts as queue time.
            let deadline = queue_deadline(&QueueLimits::PRODUCTION, true, &j);
            let queued_for = deadline.map_or(Duration::ZERO, |d| d.saturating_duration_since(std::time::Instant::now()));
            let sender_waits = darkmux_fleet::reply_wait(&j, true);
            let held = ConnLimits::PRODUCTION.conn_deadline;
            assert!(
                queued_for + sender_waits <= held,
                "--timeout {timeout_seconds}: queued up to {queued_for:?}, then the sender waits {sender_waits:?}, \
                 but the connection lives {held:?}"
            );
        }
    }

    /// A 1 s job needs 3 s of a 5 s connection (1.5 s setup, 0.5 s answer), so it may queue 2 s.
    const SHORT_BUDGET: darkmux_fleet::WaitBudget = darkmux_fleet::WaitBudget {
        first_use: Duration::from_millis(1_500),
        answer_slack: Duration::from_millis(500),
        connection_lifetime: Duration::from_secs(5),
    };

    fn short_job(session: &str, ms: u64) -> WorkJob {
        WorkJob { timeout_seconds: 1, message: format!("ms:{ms}"), ..job(session, None) }
    }

    fn short_receiver() -> Harness {
        let limits = QueueLimits { budget: SHORT_BUDGET, no_wait_max_age: Duration::from_secs(60) };
        start_full(Some(laptop()), false, 0, Arc::new(|| Ok(())), BusyPolicy::Queue, None, limits)
    }

    fn post_waiting_short(h: &Harness, j: WorkJob) -> anyhow::Result<(u16, SubmissionReply)> {
        let wait = SHORT_BUDGET.run_needs(&j);
        darkmux_fleet::post_submission_with_progress(&h.url, TOKEN, &WorkSubmission::new(j, true), wait, &mut |_| {})
    }

    /// Why: #3647.
    #[test]
    fn a_queued_job_that_then_sets_up_its_sandbox_returns_its_answer() {
        let h = short_receiver();
        assert_eq!(post(&h, TOKEN, short_job("s-first", 1_000), false).0, 202);
        let (code, reply) = post_waiting_short(&h, short_job("s-wait", 2_300)).expect("the answer reached the sender");
        assert_eq!((code, reply.status), (200, ReplyStatus::Completed), "{reply:?}");
        wait_idle(&h);
    }

    /// Why: #3647.
    #[test]
    fn a_waited_job_never_queues_into_its_first_use_setup() {
        let h = short_receiver();
        assert_eq!(post(&h, TOKEN, short_job("s-first", 3_200), false).0, 202);
        // Queued 3.2 s plus 2.3 s would end past the 5 s connection; its 2 s of queue room end first.
        let (_, reply) = post_waiting_short(&h, short_job("s-wait", 2_300)).expect("the answer reached the sender");
        assert_eq!(reply.status, ReplyStatus::Refused, "{reply:?}");
        assert!(reply.reason.as_deref().unwrap_or_default().contains("waited as long as it may"), "{reply:?}");
        wait_ran(&h, 1);
        wait_idle(&h);
        assert_eq!(h.ran.lock().unwrap().len(), 1, "the waited job ran after it was refused");
    }

    /// Why: #3647.
    #[test]
    fn the_receiver_ends_a_connection_at_its_budgets_lifetime() {
        let h = short_receiver();
        let j = short_job("s-overrun", 7_000);
        let sent = std::time::Instant::now();
        let got = darkmux_fleet::post_submission_with_progress(
            &h.url,
            TOKEN,
            &WorkSubmission::new(j, true),
            Duration::from_secs(20),
            &mut |_| {},
        );
        let after = sent.elapsed();
        assert!(got.is_err(), "the answer outlived the connection's lifetime: {got:?}");
        let lifetime = SHORT_BUDGET.connection_lifetime;
        assert!(after >= lifetime - Duration::from_millis(500) && after < Duration::from_millis(6_500), "closed after {after:?}");
        wait_ran(&h, 1);
    }

    /// Why: #3647.
    #[test]
    fn a_body_that_drips_in_is_refused_at_the_body_read_deadline() {
        use std::io::{Read, Write};
        let h = start(Some(laptop()), false, 0);
        let addr = h.url.trim_start_matches("http://").split('/').next().unwrap().to_string();
        let mut sock = std::net::TcpStream::connect(&addr).unwrap();
        write!(
            sock,
            "POST {} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n\r\n",
            darkmux_fleet::SUBMISSION_PATH,
        )
        .unwrap();
        let sent = std::time::Instant::now();
        // One byte every 200 ms, until the listener stops reading.
        let mut drip = sock.try_clone().unwrap();
        std::thread::spawn(move || {
            for _ in 0..50 {
                if drip.write_all(b" ").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        sock.set_read_timeout(Some(TEST_BODY_READ_TIMEOUT * 3)).unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 4096];
        while let Ok(n @ 1..) = sock.read(&mut b) {
            got.extend_from_slice(&b[..n]);
        }
        let answer = String::from_utf8_lossy(&got);
        assert!(answer.starts_with("HTTP/1.1 400"), "no refusal within {:?}: {answer:?}", TEST_BODY_READ_TIMEOUT * 3);
        assert!(answer.contains("did not arrive within 2s"), "{answer}");
        assert!(sent.elapsed() < TEST_BODY_READ_TIMEOUT * 2, "answered after {:?}", sent.elapsed());
        assert!(h.ran.lock().unwrap().is_empty());
    }

    #[test]
    fn a_body_over_the_size_limit_is_refused_413() {
        use std::io::{Read, Write};
        let h = start(Some(laptop()), false, 0);
        let addr = h.url.trim_start_matches("http://").split('/').next().unwrap().to_string();
        let mut sock = std::net::TcpStream::connect(&addr).unwrap();
        let len = 2 * 1024 * 1024 + 1;
        write!(
            sock,
            "POST {} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\n\r\n",
            darkmux_fleet::SUBMISSION_PATH,
        )
        .unwrap();
        // The listener may answer before the body is all sent: the writer stops at its first failed write.
        let mut writer = sock.try_clone().unwrap();
        std::thread::spawn(move || {
            let chunk = vec![b' '; 64 * 1024];
            let mut left = len;
            while left > 0 {
                let n = left.min(chunk.len());
                if writer.write_all(&chunk[..n]).is_err() {
                    return;
                }
                left -= n;
            }
        });
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 4096];
        while let Ok(n @ 1..) = sock.read(&mut b) {
            got.extend_from_slice(&b[..n]);
        }
        let answer = String::from_utf8_lossy(&got);
        assert!(answer.starts_with("HTTP/1.1 413"), "{answer:?}");
        assert!(answer.contains("\"refusal\":\"bad_request\""), "{answer}");
        assert!(h.ran.lock().unwrap().is_empty());
    }

    #[test]
    fn only_an_oversized_body_is_refused_413() {
        let too_large = body_refusal(StatusCode::PAYLOAD_TOO_LARGE, "length limit exceeded".into());
        assert_eq!((too_large.http_status(), too_large.code()), (413, darkmux_fleet::RefusalCode::BadRequest));
        let broken = body_refusal(StatusCode::BAD_REQUEST, "the connection broke off".into());
        assert_eq!((broken.http_status(), broken.code()), (400, darkmux_fleet::RefusalCode::BadRequest));
        assert!(broken.reason("studio").contains("the body could not be read: the connection broke off"));
    }

    #[test]
    fn the_body_read_deadline_is_twice_the_senders_write_timeout() {
        assert_eq!(BODY_READ_TIMEOUT, darkmux_fleet::SUBMISSION_WRITE_TIMEOUT * 2);
        assert!(BODY_READ_TIMEOUT < ConnLimits::PRODUCTION.conn_deadline / 10);
    }

    /// Why: #3647.
    #[test]
    fn a_waited_job_too_long_for_its_connection_is_refused_at_submit() {
        let h = short_receiver();
        let too_long = || WorkJob { timeout_seconds: 4, ..short_job("s-long", 0) };
        let (code, reply) = post_waiting_short(&h, too_long()).unwrap();
        assert_eq!(
            (code, reply.status, reply.refusal),
            (400, ReplyStatus::Refused, Some(darkmux_fleet::RefusalCode::BadRequest)),
            "{reply:?}"
        );
        let why = reply.reason.unwrap_or_default();
        assert!(why.contains("cannot hold the answer's connection that long"), "{why}");
        assert!(why.contains("lives at most 5s") && why.contains("a timeout of at most 3s"), "{why}");
        assert!(h.ran.lock().unwrap().is_empty(), "a job too long to answer ran");
        assert_eq!(post(&h, TOKEN, too_long(), false).0, 202, "an unwaited job holds no connection");
        wait_ran(&h, 1);
    }

    /// Why: #2916.
    #[test]
    fn a_waited_job_with_no_room_in_its_connection_is_busy_not_queued() {
        let budget = darkmux_fleet::WaitBudget {
            first_use: Duration::from_secs(30),
            answer_slack: Duration::from_secs(30),
            connection_lifetime: Duration::from_secs(120),
        };
        let tight = QueueLimits { budget, no_wait_max_age: Duration::from_secs(60) };
        let h = start_full(Some(laptop()), false, 600, Arc::new(|| Ok(())), BusyPolicy::Queue, None, tight);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        // A 60 s job, 30 s of setup and 30 s for the answer fill a 120 s connection: no time left to wait.
        let (code, reply) = post(&h, TOKEN, job("s-second", None), true);
        assert_eq!((code, reply.status), (503, ReplyStatus::Refused), "{reply:?}");
        assert!(reply.reason.unwrap().contains("no time left to wait"));
    }

    /// Why: #2916.
    #[test]
    fn a_queued_job_past_its_limit_is_dropped_and_never_runs() {
        let short = QueueLimits {
            budget: darkmux_fleet::WaitBudget {
                connection_lifetime: Duration::from_secs(60) + Duration::from_millis(300),
                first_use: Duration::ZERO,
                answer_slack: Duration::ZERO,
            },
            no_wait_max_age: Duration::from_millis(300),
        };
        let h = start_full(Some(laptop()), false, 1_500, Arc::new(|| Ok(())), BusyPolicy::Queue, None, short);
        assert_eq!(post(&h, TOKEN, job("s-first", None), false).0, 202);
        assert_eq!(post(&h, TOKEN, job("s-nowait", None), false).1.status, ReplyStatus::Queued);
        let (_, reply, heard) = post_in_background(&h, job("s-wait", None)).join().unwrap();
        assert!(!heard.is_empty());
        assert_eq!(reply.status, ReplyStatus::Refused, "{reply:?}");
        assert!(reply.reason.unwrap().contains("waited as long as it may"));
        wait_ran(&h, 1);
        wait_idle(&h);
        assert_eq!(h.ran.lock().unwrap().len(), 1, "a timed-out queued job ran");
    }

    /// Why: #2916.
    #[test]
    fn a_peer_cannot_queue_without_bound() {
        let h = start_full(Some(laptop()), false, 2_000, Arc::new(|| Ok(())), BusyPolicy::Queue, None, WIDE);
        assert_eq!(post(&h, TOKEN, job("s-run", None), false).0, 202);
        for i in 0..NODE_CAP {
            let (code, r) = post(&h, TOKEN, job(&format!("s-q{i}"), None), false);
            assert_eq!((code, r.status), (202, ReplyStatus::Queued), "{r:?}");
        }
        let (code, r) = post(&h, TOKEN, job("s-over", None), false);
        assert_eq!(code, 503, "{r:?}");
        assert!(r.reason.unwrap().contains("as many jobs queued"));
    }

    fn gate_only_state(reads: Arc<std::sync::atomic::AtomicUsize>) -> FleetListenerState {
        FleetListenerState {
            receiver: "studio".into(),
            receiver_uid: None,
            provider: Arc::new(StaticIdentityProvider {
                local: test_node("nSTUDIO", "studio", "100.64.0.2"),
                peers: vec![laptop()],
                down: None,
            }),
            local_node_id: Some("nSTUDIO".into()),
            token: Arc::new(|| Some(TOKEN.to_string())),
            allow_list: Arc::new(move || {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(allow())
            }),
            resolve_profile: Arc::new(|_, _| test_resolution(None)),
            execute: Arc::new(|_, _, _| panic!("never runs")),
            seats: Arc::new(SeatBook::new()),
            busy_policy: BusyPolicy::Refuse,
            queue_slots: Arc::new(KeySlots::new(NODE_CAP)),
            queue_heartbeat: QUEUE_HEARTBEAT,
            queue_limits: QueueLimits::PRODUCTION,
            body_read_timeout: BODY_READ_TIMEOUT,
            refusal_log: Arc::new(RefusalLog::new()),
            node_slots: Arc::new(KeySlots::new(NODE_CAP)),
            card_slots: Arc::new(KeySlots::new(CARD_NODE_CAP)),
            card_cache: Arc::new(crate::machine_card::CardCache::new(Duration::ZERO)),
            identity_cache: Arc::new(IdentityCache::new()),
            config_preflight: Arc::new(|| Ok(())),
        }
    }

    fn submit_from_loopback(headers: &[(&str, &str)]) -> (StatusCode, usize) {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state = gate_only_state(reads.clone());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let resp = rt.block_on(async {
            use tower::ServiceExt;
            let body = serde_json::to_vec(&WorkSubmission::new(job("s", None), true)).unwrap();
            let mut b = axum::http::Request::post(darkmux_fleet::SUBMISSION_PATH);
            for (k, v) in headers {
                b = b.header(*k, *v);
            }
            let mut req = b.body(axum::body::Body::from(body)).unwrap();
            req.extensions_mut().insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
            router(state).oneshot(req).await.unwrap()
        });
        (resp.status(), reads.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[test]
    fn a_caller_without_the_token_reads_nothing() {
        let (status, reads) = submit_from_loopback(&[("Authorization", "Bearer wrong")]);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(reads, 0, "the allow-list was read for a caller without the token");
    }

    /// The fleet gate reads no read-auth switch. Why: #2988.
    #[test]
    fn a_proxied_submission_without_the_token_is_refused() {
        for proxied in [
            ("X-Forwarded-For", "100.64.0.7"),
            ("Tailscale-User-Login", "someone@example.com"),
            ("Forwarded", "for=100.64.0.7"),
        ] {
            let (status, reads) = submit_from_loopback(&[proxied]);
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{proxied:?}");
            assert_eq!(reads, 0, "{proxied:?}");
        }
    }

    #[test]
    fn a_request_without_a_peer_address_is_refused() {
        let h_state = FleetListenerState {
            receiver: "studio".into(),
            receiver_uid: None,
            local_node_id: Some("nSTUDIO".into()),
            provider: Arc::new(StaticIdentityProvider {
                local: test_node("nSTUDIO", "studio", "100.64.0.2"),
                peers: vec![laptop()],
                down: None,
            }),
            token: Arc::new(|| Some(TOKEN.to_string())),
            allow_list: Arc::new(|| Ok(allow())),
            resolve_profile: Arc::new(|_, _| test_resolution(None)),
            execute: Arc::new(|_, _, _| panic!("never runs")),
            seats: Arc::new(SeatBook::new()),
            busy_policy: BusyPolicy::Refuse,
            queue_slots: Arc::new(KeySlots::new(NODE_CAP)),
            queue_heartbeat: QUEUE_HEARTBEAT,
            queue_limits: QueueLimits::PRODUCTION,
            body_read_timeout: BODY_READ_TIMEOUT,
            refusal_log: Arc::new(RefusalLog::new()),
            node_slots: Arc::new(KeySlots::new(NODE_CAP)),
            card_slots: Arc::new(KeySlots::new(CARD_NODE_CAP)),
            card_cache: Arc::new(crate::machine_card::CardCache::new(Duration::ZERO)),
            identity_cache: Arc::new(IdentityCache::new()),
            config_preflight: Arc::new(|| Ok(())),
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let resp = rt.block_on(async {
            use tower::ServiceExt;
            let body = serde_json::to_vec(&WorkSubmission::new(job("s", None), true)).unwrap();
            let req = axum::http::Request::post(darkmux_fleet::SUBMISSION_PATH)
                .header("Authorization", format!("Bearer {TOKEN}"))
                .body(axum::body::Body::from(body))
                .unwrap();
            router(h_state).oneshot(req).await.unwrap()
        });
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// The sender sends its body only after the answer: without the drain this fails every time.
    /// Why: #3190.
    #[test]
    fn a_refusal_before_the_body_is_read_reaches_the_sender_whole() {
        use std::io::{Read, Write};
        let h = start(Some(laptop()), false, 0);
        let body = serde_json::to_vec(&WorkSubmission::new(job("s-early", None), true)).unwrap();
        let addr = h.url.trim_start_matches("http://").split('/').next().unwrap().to_string();
        let mut sock = std::net::TcpStream::connect(&addr).unwrap();
        write!(
            sock,
            "POST {} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer wrong-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            darkmux_fleet::SUBMISSION_PATH,
            body.len()
        )
        .unwrap();
        // The body arrives after the gate has answered, as ureq writes headers and body separately.
        std::thread::sleep(Duration::from_millis(300));
        sock.write_all(&body).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        sock.set_read_timeout(Some(Duration::from_secs(5))).expect("the connection was reset");
        let mut got = String::new();
        let reading = std::time::Instant::now();
        sock.read_to_string(&mut got).expect("the answer broke off");
        // The listener sends FIN with the answer: the read ends at once, not when lingering stops.
        let took = reading.elapsed();
        assert!(took < ConnLimits::PRODUCTION.linger / 4, "the answer ended only after {took:?}: no FIN");
        assert!(got.starts_with("HTTP/1.1 401"), "{got}");
        assert!(got.contains("\"refusal\":\"token\""), "{got}");
    }

    /// Why: #3190.
    #[test]
    fn a_sender_that_keeps_writing_after_its_answer_is_dropped_at_the_cap() {
        use std::io::{Read, Write};
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let addr = std_listener.local_addr().unwrap();
        let limits = ConnLimits {
            max_conns: 8,
            per_ip: 1,
            header_read_timeout: Duration::from_secs(5),
            conn_deadline: Duration::from_secs(60),
            linger: Duration::from_secs(30),
            linger_bytes: 1024 * 1024,
        };
        let app = Router::new().route("/early", axum::routing::post(|| async { "no" }));
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_listener).unwrap();
                let (_tx, rx) = tokio::sync::watch::channel(false);
                serve_bounded(l, app, limits, rx).await;
            });
        });
        let request = |len: usize| format!("POST /early HTTP/1.1\r\nHost: x\r\nContent-Length: {len}\r\n\r\n");
        let mut flood = std::net::TcpStream::connect(addr).unwrap();
        flood.write_all(request(64 << 20).as_bytes()).unwrap();
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..128 {
            if flood.write_all(&chunk).is_err() {
                break;
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            let _ = s.write_all(request(0).as_bytes());
            let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
            let mut got = String::new();
            let _ = s.read_to_string(&mut got);
            if got.starts_with("HTTP/1.1 200") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the flooding connection still holds its slot");
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(flood);
    }

    /// Why: #2916.
    #[test]
    fn half_open_connections_are_bounded_and_timed_out() {
        use std::io::{Read, Write};
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let addr = std_listener.local_addr().unwrap();
        let limits = ConnLimits {
            max_conns: 4,
            per_ip: 8,
            header_read_timeout: Duration::from_millis(800),
            conn_deadline: Duration::from_secs(30),
            linger: Duration::from_secs(2),
            linger_bytes: 1024 * 1024,
        };
        let app = Router::new().route("/ok", axum::routing::get(|| async { "ok" }));
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_listener).unwrap();
                let (_tx, rx) = tokio::sync::watch::channel(false);
                serve_bounded(l, app, limits, rx).await;
            });
        });
        let closed_within = |s: &mut std::net::TcpStream, d: Duration| -> bool {
            s.set_read_timeout(Some(d)).unwrap();
            let mut b = [0u8; 256];
            loop {
                match s.read(&mut b) {
                    Ok(0) => return true,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => return true,
                    Err(_) => return false,
                }
            }
        };
        let mut held = Vec::new();
        for _ in 0..4 {
            let mut s = std::net::TcpStream::connect(addr).unwrap();
            s.write_all(b"POST /fleet/work HTTP/1.1\r\nHost: x\r\n").unwrap();
            held.push(s);
        }
        std::thread::sleep(Duration::from_millis(100));
        let mut extra = std::net::TcpStream::connect(addr).unwrap();
        // Served, it would be held until the 800 ms header deadline; past the cap, it is closed at once.
        let _ = extra.write_all(b"GET /ok HTTP/1.1\r\nHost: x\r\n");
        assert!(closed_within(&mut extra, Duration::from_millis(400)), "a connection past the cap must be closed on accept");
        for s in held.iter_mut() {
            assert!(closed_within(s, Duration::from_secs(3)), "a half-sent request must be closed after the header deadline");
        }
        std::thread::sleep(Duration::from_millis(100));
        let body = ureq::get(&format!("http://{addr}/ok")).call().unwrap().into_string().unwrap();
        assert_eq!(body, "ok");
    }

    /// Why: #2916.
    #[test]
    fn one_address_at_its_cap_cannot_block_another() {
        use std::io::{Read, Write};
        let Ok(std_listener) = std::net::TcpListener::bind("[::]:0") else { return };
        std_listener.set_nonblocking(true).unwrap();
        let port = std_listener.local_addr().unwrap().port();
        let limits = ConnLimits {
            max_conns: 8,
            per_ip: 2,
            header_read_timeout: Duration::from_secs(5),
            conn_deadline: Duration::from_secs(30),
            linger: Duration::from_secs(2),
            linger_bytes: 1024 * 1024,
        };
        let app = Router::new().route("/ok", axum::routing::get(|| async { "ok" }));
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_listener).unwrap();
                let (_tx, rx) = tokio::sync::watch::channel(false);
                serve_bounded(l, app, limits, rx).await;
            });
        });
        let v4: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let v6: SocketAddr = format!("[::1]:{port}").parse().unwrap();
        let mut held = Vec::new();
        for _ in 0..2 {
            let mut s = std::net::TcpStream::connect(v4).unwrap();
            s.write_all(b"GET /ok HTTP/1.1\r\nHost: x\r\n").unwrap();
            held.push(s);
        }
        std::thread::sleep(Duration::from_millis(150));
        let mut third = std::net::TcpStream::connect(v4).unwrap();
        let _ = third.write_all(b"GET /ok HTTP/1.1\r\nHost: x\r\n");
        // macOS answers EINVAL to setsockopt on a peer-closed socket, the outcome under test: ignore it.
        let _ = third.set_read_timeout(Some(Duration::from_millis(400)));
        let mut b = [0u8; 64];
        let closed = match third.read(&mut b) {
            Ok(0) => true,
            Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
            Ok(_) => false,
        };
        assert!(closed, "a connection past the per-address cap is closed on accept");
        let Ok(other) = std::net::TcpStream::connect(v6) else { return };
        drop(other);
        let body = ureq::get(&format!("http://[::1]:{port}/ok")).call().unwrap().into_string().unwrap();
        assert_eq!(body, "ok");
    }

    /// Why: #2916.
    #[test]
    fn refusal_logging_is_throttled_per_address() {
        let log = RefusalLog::new();
        let a: std::net::IpAddr = "100.64.0.7".parse().unwrap();
        let b: std::net::IpAddr = "100.64.0.8".parse().unwrap();
        let t0 = std::time::Instant::now();
        for _ in 0..RefusalLog::PER_WINDOW {
            assert_eq!(log.decide(a, t0), LogDecision::Write(None));
        }
        for _ in 0..10 {
            assert_eq!(log.decide(a, t0), LogDecision::Suppress);
        }
        assert_eq!(log.decide(b, t0), LogDecision::Write(None), "another address has its own budget");
        assert_eq!(log.decide(a, t0 + RefusalLog::WINDOW), LogDecision::Write(Some(10)));
        let h = start(Some(laptop()), false, 0);
        for i in 0..20 {
            let (code, _) = post(&h, "wrong", job(&format!("s{i}"), None), true);
            assert_eq!(code, 401);
        }
        assert_eq!(h.refusal_log.written.load(std::sync::atomic::Ordering::SeqCst), u64::from(RefusalLog::PER_WINDOW));
    }

    /// Why: #2916.
    #[test]
    fn one_address_runs_at_most_its_cap_of_identity_lookups() {
        struct Slow {
            inner: StaticIdentityProvider,
            now: std::sync::atomic::AtomicUsize,
            max: std::sync::atomic::AtomicUsize,
        }
        impl IdentityProvider for Slow {
            fn provider_name(&self) -> &str {
                "slow"
            }
            fn identify(&self, peer: std::net::IpAddr) -> anyhow::Result<Option<darkmux_fleet::NodeIdentity>> {
                use std::sync::atomic::Ordering::SeqCst;
                let n = self.now.fetch_add(1, SeqCst) + 1;
                self.max.fetch_max(n, SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                self.now.fetch_sub(1, SeqCst);
                self.inner.identify(peer)
            }
            fn local_node(&self) -> anyhow::Result<darkmux_fleet::NodeIdentity> {
                self.inner.local_node()
            }
            fn nodes(&self) -> anyhow::Result<Vec<darkmux_fleet::NodeIdentity>> {
                self.inner.nodes()
            }
        }
        let slow = Arc::new(Slow {
            inner: StaticIdentityProvider { local: test_node("nSTUDIO", "studio", "100.64.0.2"), peers: vec![], down: None },
            now: Default::default(),
            max: Default::default(),
        });
        let state = FleetListenerState {
            receiver: "studio".into(),
            receiver_uid: None,
            local_node_id: Some("nSTUDIO".into()),
            provider: slow.clone(),
            token: Arc::new(|| Some(TOKEN.to_string())),
            allow_list: Arc::new(|| Ok(allow())),
            resolve_profile: Arc::new(|_, _| test_resolution(None)),
            execute: Arc::new(|_, _, _| panic!("never runs")),
            seats: Arc::new(SeatBook::new()),
            busy_policy: BusyPolicy::Refuse,
            queue_slots: Arc::new(KeySlots::new(NODE_CAP)),
            queue_heartbeat: QUEUE_HEARTBEAT,
            queue_limits: QueueLimits::PRODUCTION,
            body_read_timeout: BODY_READ_TIMEOUT,
            refusal_log: Arc::new(RefusalLog::new()),
            node_slots: Arc::new(KeySlots::new(NODE_CAP)),
            card_slots: Arc::new(KeySlots::new(CARD_NODE_CAP)),
            card_cache: Arc::new(crate::machine_card::CardCache::new(Duration::ZERO)),
            identity_cache: Arc::new(IdentityCache::new()),
            config_preflight: Arc::new(|| Ok(())),
        };
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let port = std_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_listener).unwrap();
                let (_tx, rx) = tokio::sync::watch::channel(false);
                serve_bounded(l, router(state), ConnLimits::PRODUCTION, rx).await;
            });
        });
        let url = format!("http://127.0.0.1:{port}{}", darkmux_fleet::SUBMISSION_PATH);
        let threads: Vec<_> = (0..10)
            .map(|i| {
                let url = url.clone();
                std::thread::spawn(move || {
                    let _ = darkmux_fleet::post_submission(&url, TOKEN, &WorkSubmission::new(job(&format!("s{i}"), None), true), Duration::from_secs(10));
                })
            })
            .collect();
        for t in threads {
            let _ = t.join();
        }
        let max = slow.max.load(std::sync::atomic::Ordering::SeqCst);
        assert!((1..=ConnLimits::PRODUCTION.per_ip).contains(&max), "concurrent lookups from one address: {max}");
    }

    fn spawn_one_slot_listener(resolve_ms: u64) -> String {
        let state = FleetListenerState {
            receiver: "studio".into(),
            receiver_uid: None,
            local_node_id: Some("nSTUDIO".into()),
            provider: Arc::new(StaticIdentityProvider {
                local: test_node("nSTUDIO", "studio", "100.64.0.2"),
                peers: vec![laptop()],
                down: None,
            }),
            token: Arc::new(|| Some(TOKEN.to_string())),
            allow_list: Arc::new(|| Ok(allow())),
            resolve_profile: Arc::new(move |_, _| {
                std::thread::sleep(Duration::from_millis(resolve_ms));
                test_resolution(None)
            }),
            execute: Arc::new(|j: WorkJob, _, _| {
                Ok(DispatchResult { exit_code: 0, stdout: String::new(), stderr: String::new(), session_id: j.session_id, runtimes: Default::default(), execution: None, out_dir: None, trajectory: None, recorded: None })
            }),
            seats: Arc::new(SeatBook::new()),
            busy_policy: BusyPolicy::Refuse,
            queue_slots: Arc::new(KeySlots::new(NODE_CAP)),
            queue_heartbeat: QUEUE_HEARTBEAT,
            queue_limits: QueueLimits::PRODUCTION,
            body_read_timeout: BODY_READ_TIMEOUT,
            refusal_log: Arc::new(RefusalLog::new()),
            node_slots: Arc::new(KeySlots::new(1)),
            card_slots: Arc::new(KeySlots::new(CARD_NODE_CAP)),
            card_cache: Arc::new(crate::machine_card::CardCache::new(Duration::ZERO)),
            identity_cache: Arc::new(IdentityCache::new()),
            config_preflight: Arc::new(|| Ok(())),
        };
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let port = std_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_listener).unwrap();
                let (_tx, rx) = tokio::sync::watch::channel(false);
                serve_bounded(l, router(state), ConnLimits::PRODUCTION, rx).await;
            });
        });
        format!("http://127.0.0.1:{port}")
    }

    /// Why: #2916.
    #[test]
    fn one_node_has_at_most_its_cap_of_requests_in_flight() {
        let url = format!("{}{}", spawn_one_slot_listener(600), darkmux_fleet::SUBMISSION_PATH);
        let u2 = url.clone();
        let first = std::thread::spawn(move || {
            darkmux_fleet::post_submission(&u2, TOKEN, &WorkSubmission::new(job("s1", None), true), Duration::from_secs(10)).unwrap()
        });
        std::thread::sleep(Duration::from_millis(200));
        let (code, reply) =
            darkmux_fleet::post_submission(&url, TOKEN, &WorkSubmission::new(job("s2", None), true), Duration::from_secs(10)).unwrap();
        assert_eq!(code, 503, "{reply:?}");
        assert!(reply.reason.unwrap().contains("as many requests from macbook-pro as it takes at once"));
        assert_eq!(first.join().unwrap().0, 200);
    }

    #[test]
    fn a_sender_whose_job_slots_are_full_still_gets_its_card() {
        let base = spawn_one_slot_listener(1_500);
        let work = format!("{base}{}", darkmux_fleet::SUBMISSION_PATH);
        let running = std::thread::spawn(move || {
            darkmux_fleet::post_submission(&work, TOKEN, &WorkSubmission::new(job("s1", None), true), Duration::from_secs(10)).unwrap()
        });
        std::thread::sleep(Duration::from_millis(300));
        let (code, body) = get_card(&format!("{base}{}", darkmux_fleet::CARD_PATH), TOKEN);
        assert_eq!(code, 200, "the job holds the node's only request slot: {body}");
        assert_eq!(body["grant"]["accepts"]["peer_name"], "macbook-pro");
        assert_eq!(running.join().unwrap().0, 200);
    }

    /// Why: #2916.
    #[test]
    fn suppressed_counts_are_flushed_and_overflow_is_counted() {
        let log = RefusalLog::new();
        let a: std::net::IpAddr = "100.64.0.7".parse().unwrap();
        let t0 = std::time::Instant::now();
        for _ in 0..(RefusalLog::PER_WINDOW + 3) {
            log.decide(a, t0);
        }
        assert!(log.flush(t0).is_empty(), "nothing to report before the minute ends");
        let lines = log.flush(t0 + RefusalLog::WINDOW);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("suppressed 3"), "{lines:?}");
        assert!(log.flush(t0 + RefusalLog::WINDOW * 2).is_empty(), "reported once");
        let full = RefusalLog::new();
        for i in 0..RefusalLog::MAX_PEERS as u32 {
            full.decide(std::net::IpAddr::from(std::net::Ipv4Addr::from(0x0a00_0000 + i)), t0);
        }
        assert_eq!(full.decide("100.64.9.9".parse().unwrap(), t0), LogDecision::Suppress);
        let lines = full.flush(t0);
        assert!(lines.iter().any(|l| l.contains("suppressed 1") && l.contains("beyond")), "{lines:?}");
    }

    #[serial_test::serial]
    #[test]
    fn an_off_listener_reports_off_not_null() {
        *LISTENER_STATE.lock().unwrap() = None;
        unsafe { std::env::set_var("DARKMUX_FLEET_LISTENER_ENABLED", "false") };
        let (_tx, rx) = tokio::sync::watch::channel(false);
        spawn_if_enabled(rx);
        unsafe { std::env::remove_var("DARKMUX_FLEET_LISTENER_ENABLED") };
        assert_eq!(listener_state(false).as_deref(), Some("off"));
        assert_eq!(listener_state(true).as_deref(), Some("off (fleet.listener.enabled is false)"));
        *LISTENER_STATE.lock().unwrap() = None;
    }

    /// The scheme name is case-insensitive.
    #[test]
    fn only_the_bearer_scheme_carries_the_token() {
        let check = |value: &str| {
            let mut h = axum::http::HeaderMap::new();
            h.insert(axum::http::header::AUTHORIZATION, value.parse().unwrap());
            check_token(&h, Some("s3cret".to_string()))
        };
        assert!(matches!(check("Bearer s3cret"), TokenCheck::Match));
        assert!(matches!(check("bEaReR s3cret"), TokenCheck::Match), "the scheme is case-insensitive");
        assert!(matches!(check("Basic s3cret"), TokenCheck::Mismatch), "the token under another scheme");
        assert!(matches!(check("Token s3cret"), TokenCheck::Mismatch));
        assert!(matches!(check("s3cret"), TokenCheck::Mismatch), "no scheme at all");
        assert!(matches!(check("Bearer wrong"), TokenCheck::Mismatch));
    }

    #[test]
    fn a_peer_sees_only_the_coarse_listener_state() {
        set_state("listening", "listening on 100.64.0.2:8766");
        assert_eq!(listener_state(false).as_deref(), Some("listening"));
        assert_eq!(listener_state(true).as_deref(), Some("listening on 100.64.0.2:8766"));
    }

    /// Why: #2988.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_listener_without_a_token_names_the_keychain_switch() {
        unsafe { std::env::remove_var("DARKMUX_SERVE_TOKEN") };
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let said = run(rx).await.expect_err("no token, no listener");
        assert!(said.contains("serve.token_keychain"), "{said}");
    }

    #[test]
    fn the_open_file_limit_is_raised_never_lowered() {
        let (old, new) = crate::raise_open_file_limit(1).expect("getrlimit works");
        assert_eq!(new, old, "a target below the current soft limit changes nothing");
    }

    #[test]
    // Release binaries never carry the test-only `e2e-fleet-loopback` feature.
    #[cfg(not(feature = "e2e-fleet-loopback"))]
    fn the_listener_binds_only_a_specific_overlay_address() {
        let local = test_node("n", "studio", "100.64.0.2");
        assert_eq!(listen_addr(&local, 8766).unwrap().to_string(), "100.64.0.2:8766");
        for bad in ["0.0.0.0", "127.0.0.1", "::", "::ffff:127.0.0.1"] {
            let n = test_node("n", "studio", bad);
            assert!(listen_addr(&n, 8766).is_err(), "{bad}");
        }
        let mut none = local.clone();
        none.addresses.clear();
        assert!(listen_addr(&none, 8766).is_err());
    }
}
