//! `darkmux serve` — minimal HTTP daemon for flow record retrieval.

use anyhow::{Context, Result};
use darkmux_profiles::engine;
use axum::{
    extract::{ConnectInfo, Path, Query, Request, State},
    http::StatusCode,
    middleware::{from_fn, from_fn_with_state, Next},
    response::{IntoResponse, Response, sse::{Event, KeepAlive, Sse}},
    routing::get,
    Router,
};
use futures::stream::{self, Stream};
use std::collections::VecDeque;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path as StdPath, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// `pub` so the root binary can pin its `mission.*` table against `StepKind::display_name()`. Why: #1402.
pub mod mission_graph;

pub mod client_edit;
pub mod client_engines;
pub mod client_image;
pub mod client_image_ref;
pub mod client_git;
pub mod client_git_route;
mod client_changes;
mod client_openapi;
pub mod client_pairing;
pub mod client_preview;
pub mod client_preview_proxy;
pub mod client_profiles;
pub mod client_remote;
pub mod client_tailnet;
pub mod client_trust;
pub mod client_wire;
pub mod client_workspace;
mod fleet_listener;
/// Bounded serving every listener shares (connection caps, header deadline).
mod bounded_serve;
/// The fleet view: one row per roster machine, each with its own card.
pub mod fleet_view;
/// (#3200) Reaps dispatch containers whose darkmux host died unhandled.
mod dispatch_reaper;
mod host_sampler;
/// The machine card, served by the fleet listener at `GET /fleet/card` and read from each machine's own row of `GET /fleet/view`.
pub mod machine_card;
mod panel;
mod redaction;
pub use redaction::panel_withheld;
mod redaction_stream;
/// Why: #1466.
mod peer_graph;
mod fleet_window;
mod hub_conn;
mod flow_window;
mod day_index;
mod host_gate;
mod local_peer;
pub use fleet_window::{FleetRecord, FleetRecords, RecordIdentity};
pub(crate) use fleet_window::{read_fleet_cached, FleetCaches, FleetScope};
mod routes;
mod runs;
mod run_lifecycle;
pub use runs::{
    build_runs, build_runs_with_usage, build_runs_within, local_dispatch_status, peer_mission_runs,
    AbandonReason, DispatchSessionEvidence, Run, RunActivity, RunKind, RunRelay, RunStatus, RunsWithUsage,
};
pub mod source_state;
pub mod wire;
/// Why: #2928.
mod live_hub;
/// The one token sum, shared by `run list` and `/runs`. Why: #2902.
pub mod usage_sum;
// Test-only, so a Playwright fixture cannot drift from what the server emits. Why: #1637.
#[cfg(test)]
mod wire_fixtures;

/// Excludes the long-lived SSE route. Why: #925.
const REQUEST_TIMEOUT_SECS: u64 = 30;

/// Why: #925.
const MAX_CONCURRENT_SSE: usize = 64;

/// A longer line (a corrupt file with no newline) is skipped, not allocated. Why: #925.
const MAX_FLOW_LINE_BYTES: usize = 1 << 20; // 1 MiB

#[derive(Clone)]
pub(crate) struct AppState {
    flows_dir: PathBuf,
    /// Why: #925.
    sse_open: Arc<AtomicUsize>,
    panels: panel::PanelState,
    fleet: fleet_view::FleetContext,
    /// Always `Some` in production; `None` only from the test-only `build_router`. Why: #1585.
    lab_dir: Option<PathBuf>,
    /// Per router, not a process global, so `/health` names only its own daemon's socket. Why: #2928.
    live_ingest: Option<Arc<live_hub::IngestState>>,
}

/// Why: #925.
struct SseSlot(Arc<AtomicUsize>);

impl Drop for SseSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn is_valid_date(date: &str) -> Option<&str> {
    if date.len() == 10
        && date.as_bytes()[4] == b'-'
        && date.as_bytes()[7] == b'-'
        && date[..4].chars().all(|c| c.is_ascii_digit())
        && date[5..7].chars().all(|c| c.is_ascii_digit())
        && date[8..].chars().all(|c| c.is_ascii_digit())
    {
        Some(date)
    } else {
        None
    }
}

/// The committed single-file viewer build, so the binary stays node-free. Why: #1717, #1800.
/// Regenerate with `cd ui && bun run build`.
const NEXT_HTML: &str = include_str!("../assets/next.html");

/// Same-origin, so the home-screen shortcut fetches nothing external; iOS reads only `apple-touch-icon.png`. Why: #1403.
const APPLE_TOUCH_ICON_PNG: &[u8] = include_bytes!("../assets/apple-touch-icon.png");
const ICON_192_PNG: &[u8] = include_bytes!("../assets/icon-192.png");
/// The small mux glyph: at 16 to 32 px the full mark reads as a smudge. Why: #2108.
const FAVICON_32_PNG: &[u8] = include_bytes!("../assets/favicon-32.png");
const FAVICON_16_PNG: &[u8] = include_bytes!("../assets/favicon-16.png");
const ICON_512_PNG: &[u8] = include_bytes!("../assets/icon-512.png");
/// Separate on purpose: Android's 80% crop would eat the mark's endpoint dots. Why: #2022.
const ICON_512_MASKABLE_PNG: &[u8] = include_bytes!("../assets/icon-512-maskable.png");

const WEB_MANIFEST: &str = include_str!("../assets/manifest.webmanifest");

/// Values are darkmux-controlled (no quote or angle chars), so no escaping is needed. Why: #1129.
fn inject_mode_meta(html: &str, mode: &str, date: Option<&str>) -> String {
    let mut meta = format!(r#"<meta name="darkmux-mode" content="{}">"#, mode);
    if let Some(d) = date {
        meta.push_str(&format!(r#"
<meta name="darkmux-date" content="{}">"#, d));
    }
    meta.push_str(&format!(
        r#"
<meta name="darkmux-version" content="{}">
<meta name="darkmux-flow-schema" content="{}">"#,
        darkmux_types::build_version(),
        darkmux_flow::FLOW_SCHEMA_VERSION,
    ));
    // <head> appears exactly once; the replacement is unambiguous.
    html.replacen("<head>", &format!("<head>\n{}", meta), 1)
}

/// Same origin as the daemon, so the viewer's fetches are CORS-free by construction. Why: #554.
async fn root_html(headers: axum::http::HeaderMap) -> impl IntoResponse {
    html_response(&headers, inject_mode_meta(NEXT_HTML, "live", None))
}

/// A validator, so a browser revalidates instead of re-downloading or serving a stale guess. Why: #1530.
/// FNV-1a: a change detector for fixed bytes, not a security primitive.
fn html_etag(body: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in body.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("\"{h:016x}\"")
}

fn html_response(headers: &axum::http::HeaderMap, body: String) -> Response {
    let etag = html_etag(&body);
    // `If-None-Match` may carry a comma-separated list; match any member.
    let unchanged = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|c| c.trim() == etag));
    if unchanged {
        return (
            StatusCode::NOT_MODIFIED,
            [("cache-control", "no-cache"), ("etag", etag.as_str())],
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "no-cache"),
            ("etag", etag.as_str()),
        ],
        body,
    )
        .into_response()
}

async fn play_html(Path(date): Path<String>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    match is_valid_date(&date) {
        Some(valid) => html_response(&headers, inject_mode_meta(NEXT_HTML, "play", Some(valid))),
        None => (
            StatusCode::NOT_FOUND,
            [("content-type", "text/plain; charset=utf-8")],
            "darkmux serve: expected /play/YYYY-MM-DD\n",
        )
            .into_response(),
    }
}

/// Test-only: no lab root; production's `run()` calls `build_router_full`.
#[cfg(test)]
pub(crate) fn build_router(flows_dir: PathBuf) -> Router {
    build_router_full(flows_dir, None, None, fleet_view::FleetContext::hermetic())
}

/// The one place routes and the auth layers are registered. Why: #881.
/// With `serve.read_auth` on, a remote-only gate covers every route but `/health`. Why: #1387, #2988.
pub(crate) fn build_router_full(
    flows_dir: PathBuf,
    lab_dir: Option<PathBuf>,
    live_ingest: Option<Arc<live_hub::IngestState>>,
    fleet: fleet_view::FleetContext,
) -> Router {
    let state = AppState {
        flows_dir,
        sse_open: Arc::new(AtomicUsize::new(0)),
        lab_dir,
        panels: panel::PanelState::default(),
        fleet,
        live_ingest,
    };
    let read_auth = darkmux_types::config_access::serve_read_auth();

    let mut router = routes::router();

    // Before CORS, so CORS stays outermost; keyed on `serve.read_auth`, not on a token existing. Why: #2988.
    if read_auth {
        router = router.layer(from_fn(auth_mw));
    }
    // Outside the read gate: a `Host` naming no address of this machine is a DNS-rebound page. Why: #3534.
    router = router.layer(from_fn_with_state(state.fleet.hosts.clone(), host_gate::host_gate_mw));

    router.layer(local_only_cors()).with_state(state)
}

/// Keep `#[cfg(test)]`: it is the fail-open default #1663 removed, alive only in this crate's harness.
/// Not used by the `an_absent_peer_address_*` tests, which need the bare router.
#[cfg(test)]
async fn assume_loopback_peer(mut req: Request, next: Next) -> Response {
    if req.extensions().get::<ConnectInfo<SocketAddr>>().is_none() {
        let peer = SocketAddr::from(([127, 0, 0, 1], 5555));
        local_peer::state_operator(peer);
        req.extensions_mut().insert(ConnectInfo(peer));
    }
    if !req.headers().contains_key(axum::http::header::HOST) {
        req.headers_mut().insert(axum::http::header::HOST, axum::http::HeaderValue::from_static("localhost"));
    }
    next.run(req).await
}

/// Read auth is process-global env, so a concurrent test's peerless `oneshot` would get a 401. Why: #1663.
#[cfg(test)]
pub(crate) fn build_router_local(flows_dir: PathBuf) -> Router {
    build_router(flows_dir).layer(from_fn(assume_loopback_peer))
}

/// Why: #1663.
#[cfg(test)]
pub(crate) fn build_router_full_local(
    flows_dir: PathBuf,
    lab_dir: Option<PathBuf>,
) -> Router {
    build_router_full(flows_dir, lab_dir, None, fleet_view::FleetContext::hermetic()).layer(from_fn(assume_loopback_peer))
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
        "unauthorized: darkmux serve requires a bearer token (Authorization: Bearer <token>)\n",
    )
        .into_response()
}

/// Compared as BLAKE3 digests, so the length is no oracle. Why: #881, #3073.
fn tokens_match(presented: &[u8], expected: &[u8]) -> bool {
    let (a, b) = (blake3::hash(presented), blake3::hash(expected));
    // `blake3::Hash`'s `PartialEq` is constant-time.
    a == b
}

/// `false` when no token is configured: fail closed. Why: #881.
fn request_token_ok(headers: &axum::http::HeaderMap) -> bool {
    let Some(token) = darkmux_flow::serve_token() else {
        return false;
    };
    let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    // RFC 6750: the auth scheme is case-insensitive (`Bearer`/`bearer`); split
    // on the first whitespace so extra spacing before the token is tolerated.
    let Some((scheme, presented)) = value.split_once(char::is_whitespace) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    tokens_match(presented.trim().as_bytes(), token.expose_for_compare().as_bytes())
}

/// Remote-only gate; `/health` is always exempt for doctor's probe. Why: #881, #2988.
/// A missing `ConnectInfo` is not local. Why: #1663.
async fn auth_mw(req: Request, next: Next) -> Response {
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }
    // Fail closed: no `ConnectInfo` is remote, so a lost connect-info wiring gives 401s, not silence. Why: #1663.
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0);
    if caller_is_local_or_holds_token(peer, req.headers()) {
        next.run(req).await
    } else {
        unauthorized()
    }
}

/// Behind `tailscale serve` every tailnet peer reaches loopback, with `X-Forwarded-For` set. Why: #2988.
const PROXY_HEADERS: &[&str] = &[
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-forwarded-port",
    "x-forwarded-server",
    "x-real-ip",
    "forwarded",
    "via",
    "cf-connecting-ip",
    "true-client-ip",
    "tailscale-user-login",
    "tailscale-user-name",
    "tailscale-headers-info",
    "tailscale-funnel-request",
    "tailscale-app-capabilities",
];

pub(crate) fn caller_is_local_or_holds_token(peer: Option<SocketAddr>, headers: &axum::http::HeaderMap) -> bool {
    is_local_request(peer, headers) || request_token_ok(headers)
}

static BOUND_ADDR: std::sync::Mutex<Option<SocketAddr>> = std::sync::Mutex::new(None);

pub(crate) fn record_bound_addr(addr: Option<SocketAddr>) {
    if let Ok(mut g) = BOUND_ADDR.lock() {
        *g = addr;
    }
}

/// Local only if all hold: a loopback peer the operator's own process holds, no proxy header, a `Host` naming this daemon. Why: #2916, #2988.
/// Known limit: a non-browser client behind a header-less TCP forward can send `Host: localhost`. Why: #2988.
pub(crate) fn is_local_request(peer: Option<SocketAddr>, headers: &axum::http::HeaderMap) -> bool {
    let bound = BOUND_ADDR.lock().ok().and_then(|g| *g);
    is_local_at(peer, headers, bound)
}

pub(crate) fn is_local_at(
    peer: Option<SocketAddr>,
    headers: &axum::http::HeaderMap,
    bound: Option<SocketAddr>,
) -> bool {
    peer.is_some_and(|p| p.ip().to_canonical().is_loopback() && local_peer::is_operator(p))
        && !carries_proxy_header(headers)
        && host_names_this_daemon(headers, bound)
}

pub(crate) fn carries_proxy_header(headers: &axum::http::HeaderMap) -> bool {
    PROXY_HEADERS.iter().any(|h| headers.contains_key(*h))
}

#[derive(Debug, PartialEq, Eq)]
enum RequestHost {
    Localhost,
    Ip(std::net::IpAddr),
    Other,
}

#[derive(Debug, PartialEq, Eq)]
struct HostHeader {
    host: RequestHost,
    port: Option<u16>,
}

fn parse_host_header(raw: &str) -> Option<HostHeader> {
    let raw = raw.trim().to_ascii_lowercase();
    let (name, port) = if let Some(rest) = raw.strip_prefix('[') {
        let (inner, tail) = rest.split_once(']')?;
        let port = match tail {
            "" => None,
            t => Some(t.strip_prefix(':')?),
        };
        let ip = inner.parse::<std::net::Ipv6Addr>().ok()?;
        return Some(HostHeader { host: RequestHost::Ip(ip.into()), port: parse_port(port)? });
    } else {
        match raw.split_once(':') {
            Some((n, p)) => (n.to_string(), Some(p)),
            None => (raw, None),
        }
    };
    let host = if name == "localhost" {
        RequestHost::Localhost
    } else if let Ok(ip) = name.parse::<std::net::Ipv4Addr>() {
        RequestHost::Ip(ip.into())
    } else {
        RequestHost::Other
    };
    Some(HostHeader { host, port: parse_port(port)? })
}

fn parse_port(port: Option<&str>) -> Option<Option<u16>> {
    match port {
        None => Some(None),
        Some(p) => p.parse::<u16>().ok().map(Some),
    }
}

fn host_names_this_daemon(headers: &axum::http::HeaderMap, bound: Option<SocketAddr>) -> bool {
    let mut values = headers.get_all(axum::http::header::HOST).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    let Some(parsed) = value.to_str().ok().and_then(parse_host_header) else {
        return false;
    };
    if let (Some(port), Some(bound)) = (parsed.port, bound) {
        if port != bound.port() {
            return false;
        }
    }
    match parsed.host {
        RequestHost::Localhost => true,
        RequestHost::Ip(ip) => {
            ip.to_canonical().is_loopback()
                || bound.is_some_and(|b| !b.ip().is_unspecified() && b.ip().to_canonical() == ip.to_canonical())
        }
        RequestHost::Other => false,
    }
}

fn auth_banner_lines(auth: ServeAuth, listener_enabled: bool) -> [String; 2] {
    let reads = if auth.read_auth {
        "  reads:          token required unless from this machine (serve.read_auth on; proxied requests included)"
    } else {
        "  reads:          open to whatever reaches this daemon (serve.read_auth off)"
    };
    let exec = if auth.token_present && listener_enabled {
        "  fleet work:     token set; the fleet listener requires it plus a verified sender".to_string()
    } else if auth.token_present {
        "  fleet work:     token set; the fleet listener is off (fleet.listener.enabled is false), so this machine takes no fleet work".to_string()
    } else {
        format!("  fleet work:     {}", darkmux_types::style::dim("no serve token; this machine takes and sends no fleet work"))
    };
    [reads.to_string(), exec]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ServeAuth {
    pub(crate) read_auth: bool,
    pub(crate) token_present: bool,
}

impl ServeAuth {
    fn resolve() -> Self {
        Self {
            read_auth: darkmux_types::config_access::serve_read_auth(),
            token_present: darkmux_flow::serve_token_present(),
        }
    }
}

const TOKEN_REMEDY: &str = "store it: `security add-generic-password -U -a \"$USER\" -s darkmux-serve-token -w` \
(macOS) plus `darkmux config set serve.token_keychain true`, OR export DARKMUX_SERVE_TOKEN=…";

/// Refuses read auth with no token, and a non-loopback or unparsable bind without read auth. Why: #881, #2988.
/// A fleet token alone does not close reads.
fn serve_auth_preflight(bind: &str, auth: ServeAuth) -> Result<(), String> {
    if auth.read_auth && !auth.token_present {
        return Err(format!(
            "refusing to start the serve daemon: `serve.read_auth` is on but no serve token resolves, so \
every read not from this machine would be refused with no way to pass.\n  Fix: {TOKEN_REMEDY}, or \
`darkmux config set serve.read_auth false`."
        ));
    }
    let is_loopback = bind.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback());
    if is_loopback || auth.read_auth {
        return Ok(());
    }
    Err(format!(
        "refusing to bind the serve daemon to a non-loopback address ({bind}) with reads open: the daemon \
would expose flow records, machine specs and mission state of in-flight \
dispatches to any reachable peer, unauthenticated.\n  Fix: `darkmux config set serve.read_auth true` with a \
serve token ({TOKEN_REMEDY}), or bind to 127.0.0.1 (the default) and reach it through `tailscale serve`."
    ))
}

/// Presence is the truth for who is in the fleet; `meta.sources.fleet` tells a quiet fleet from an unreadable one. Why: #638, #1665.
async fn fleet_machines_live_handler() -> axum::Json<wire::FleetMachinesLiveResponse> {
    // env(DARKMUX_REDIS_URL) > config-assembled (#661 Slice 5).
    let redis_url = presence_hub_url();
    let (beats, state) = match redis_url {
        Some(url) => tokio::task::spawn_blocking(move || machine_beats(&url, PresenceRead::ROUTE))
            .await
            .unwrap_or_else(|e| {
                eprintln!("darkmux serve: GET /fleet/machines/live task failed ({e})");
                (Vec::new(), source_state::SourceState::Unavailable { detail: PRESENCE_READ_FAILED })
            }),
        None => (Vec::new(), source_state::SourceState::Off),
    };
    axum::Json(wire::FleetMachinesLiveResponse { machines: beats, meta: source_state::coverage_meta(&state) })
}

/// The literal every presence failure reports on the wire. Never the
/// underlying error — see [`source_state`] on why `detail` excludes it.
const PRESENCE_READ_FAILED: &str = "could not read presence beats from Redis";

/// Never the error itself: it names the roster's path, which embeds the username. Why: #1855.
const ROSTER_READ_FAILED: &str = "the fleet roster file exists but could not be parsed";

fn history_uids(flows_dir: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    let mut by_id = std::collections::BTreeMap::new();
    for day in day_index::DAY_INDEX.days(flows_dir) {
        for (id, uid) in &day.summary.uids {
            by_id.entry(id.clone()).or_insert_with(|| uid.clone());
        }
    }
    by_id
}

/// Derived, never persisted: `fleet.json` is operator state, and a declared uid always wins. Why: #2796.
fn backfill_roster_machine_uids(
    machines: &mut [darkmux_fleet::MachineEntry],
    flows_dir: &std::path::Path,
) -> std::collections::BTreeSet<String> {
    let mut filled = std::collections::BTreeSet::new();
    if machines.iter().all(|m| m.machine_uid.is_some()) {
        return filled;
    }
    let by_id = history_uids(flows_dir);
    for m in machines.iter_mut() {
        if m.machine_uid.is_none() {
            if let Some(uid) = by_id.get(&m.id) {
                m.machine_uid = Some(uid.clone());
                filled.insert(m.id.clone());
            }
        }
    }
    filled
}

/// One roster entry has one uid on every surface. Why: #2796.
pub(crate) struct ResolvedRoster {
    pub machines: Vec<darkmux_fleet::MachineEntry>,
    pub uid_from_history: std::collections::BTreeSet<String>,
}

pub(crate) fn resolved_roster(flows_dir: &std::path::Path) -> Result<ResolvedRoster, &'static str> {
    let roster = darkmux_fleet::load_roster().map_err(|e| {
        eprintln!("darkmux serve: reading the fleet roster failed ({e:#})");
        ROSTER_READ_FAILED
    })?;
    let mut machines = roster.machines.into_values().collect::<Vec<_>>();
    let uid_from_history = backfill_roster_machine_uids(&mut machines, flows_dir);
    Ok(ResolvedRoster { machines, uid_from_history })
}

/// Declared topology, so a rostered but silent machine still gets a card; it never probes reachability. Why: #1855.
async fn fleet_roster_handler() -> axum::Json<wire::FleetRosterResponse> {
    let result = tokio::task::spawn_blocking(|| resolved_roster(&darkmux_types::config_access::flows_dir())).await;
    let (machines, error) = match result {
        Ok(Ok(roster)) => (roster.machines, None),
        Ok(Err(sentence)) => (Vec::new(), Some(sentence.to_string())),
        Err(e) => {
            eprintln!("darkmux serve: GET /fleet/roster task failed ({e})");
            (Vec::new(), Some("internal error reading the fleet roster".to_string()))
        }
    };
    axum::Json(wire::FleetRosterResponse {
        machines: machines.iter().map(wire::RosterMachineEntry::from).collect(),
        error,
    })
}

/// Classifies the outcome instead of flattening every failure to empty. Why: #1665.
fn read_presence_beats<T, F>(
    url: &darkmux_flow::RawRedisUrl,
    kind: &str,
    log: bool,
    read: F,
) -> (Vec<T>, source_state::SourceState)
where
    F: FnOnce(&darkmux_flow::RawRedisUrl) -> Result<Vec<T>, anyhow::Error>,
{
    // Never log the url: it can carry an inline password. Why: #661.
    match read(url) {
        Ok(beats) => (beats, source_state::SourceState::Ok),
        Err(e) => {
            if log {
                eprintln!("darkmux serve: live-{kind} presence — reading the beats failed ({e})");
            }
            (Vec::new(), source_state::SourceState::Unavailable { detail: PRESENCE_READ_FAILED })
        }
    }
}

/// A beat lives far longer, so a machine shows or drops within it. Why: #3432.
pub(crate) const PRESENCE_CACHE_TTL: Duration = Duration::from_secs(5);

/// A digest of the hub, as the URL can carry a password. Why: #3432.
type PresenceSlot<T> = std::sync::Mutex<Option<([u8; 32], std::time::SystemTime, (Vec<T>, source_state::SourceState))>>;

#[derive(Clone, Copy)]
pub(crate) struct PresenceRead {
    pub(crate) max_age: Duration,
    pub(crate) log: bool,
}

impl PresenceRead {
    pub(crate) const ROUTE: Self = Self { max_age: PRESENCE_CACHE_TTL, log: true };
    pub(crate) const QUIET: Self = Self { max_age: PRESENCE_CACHE_TTL, log: false };
    pub(crate) const CONFIRM: Self = Self { max_age: Duration::from_secs(1), log: false };
    #[cfg(test)]
    pub(crate) const FRESH: Self = Self { max_age: Duration::ZERO, log: false };
}

/// Single-flight: the lock is held across the bounded read. Why: #3432.
fn shared_presence<T: Clone>(
    slot: &PresenceSlot<T>,
    url: &darkmux_flow::RawRedisUrl,
    kind: &str,
    how: PresenceRead,
    read: impl FnOnce(&darkmux_flow::RawRedisUrl) -> Result<Vec<T>, anyhow::Error>,
) -> (Vec<T>, source_state::SourceState) {
    let hub = *blake3::hash(url.expose_for_probe().as_bytes()).as_bytes();
    let mut slot = slot.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((h, at, read)) = slot.as_ref() {
        if *h == hub && wall_clock_cache_is_fresh(*at, std::time::SystemTime::now(), how.max_age.min(PRESENCE_CACHE_TTL)) {
            return read.clone();
        }
    }
    let fresh = read_presence_beats(url, kind, how.log, read);
    // A failed read never replaces a good one from this hub still inside the
    // TTL: the caller sees its failure, every other reader the good read.
    let keep_good = !matches!(fresh.1, source_state::SourceState::Ok)
        && slot.as_ref().is_some_and(|(h, at, (_, state))| {
            *h == hub
                && matches!(state, source_state::SourceState::Ok)
                && wall_clock_cache_is_fresh(*at, std::time::SystemTime::now(), PRESENCE_CACHE_TTL)
        });
    if !keep_good {
        *slot = Some((hub, std::time::SystemTime::now(), fresh.clone()));
    }
    fresh
}

pub(crate) fn machine_beats(url: &darkmux_flow::RawRedisUrl, how: PresenceRead) -> (Vec<darkmux_flow::presence::PresenceBeat>, source_state::SourceState) {
    static SLOT: PresenceSlot<darkmux_flow::presence::PresenceBeat> = std::sync::Mutex::new(None);
    shared_presence(&SLOT, url, "machines", how, |url| {
        on_presence_connection(url, "live-machines presence", darkmux_flow::presence::read_live_on)
    })
}

pub(crate) fn session_beats(url: &darkmux_flow::RawRedisUrl, how: PresenceRead) -> (Vec<darkmux_flow::session_presence::SessionBeat>, source_state::SourceState) {
    static SLOT: PresenceSlot<darkmux_flow::session_presence::SessionBeat> = std::sync::Mutex::new(None);
    shared_presence(&SLOT, url, "sessions", how, |url| {
        on_presence_connection(url, "live-sessions presence", darkmux_flow::session_presence::read_live_sessions_on)
    })
}

/// The hub URL for a presence or hub-clock read; with none configured, the
/// connection those reads keep is closed (#3432).
pub(crate) fn presence_hub_url() -> Option<darkmux_flow::RawRedisUrl> {
    hub_conn::url_or_forget(darkmux_flow::redis_url(), &hub_conn::PRESENCE_READS)
}

/// Why: #3432.
fn on_presence_connection<T>(
    url: &darkmux_flow::RawRedisUrl,
    what: &str,
    read: impl FnMut(&mut redis::Connection) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    hub_conn::PRESENCE_READS.read(url.expose_for_probe(), what, read)
}

pub(crate) fn hub_time_ms(url: &darkmux_flow::RawRedisUrl) -> Option<u64> {
    on_presence_connection(url, "the hub clock", darkmux_flow::presence::hub_time_ms_on).ok()
}

/// `None` when the read failed, so [`apply_not_reporting`] marks nothing rather than every beating run. Why: #3066.
pub fn live_session_ids() -> Option<std::collections::HashSet<String>> {
    live_session_ids_read(PresenceRead::QUIET)
}

fn live_session_ids_read(how: PresenceRead) -> Option<std::collections::HashSet<String>> {
    let Some(url) = presence_hub_url() else { return Some(Default::default()) };
    let (beats, state) = session_beats(&url, how);
    matches!(state, source_state::SourceState::Ok)
        .then(|| beats.into_iter().flat_map(|b| [Some(b.session_id), b.mission_id]).flatten().collect())
}

/// Judged again on a fresh read, since a session begun after the snapshot is not in it. Why: #3432.
fn mark_not_reporting_served(
    rows: &mut [Run],
    view: Option<&fleet_view::FleetView>,
    snapshot: Option<std::collections::HashSet<String>>,
    fresh: impl FnOnce() -> Option<std::collections::HashSet<String>>,
) {
    apply_not_reporting(rows, view, snapshot.as_ref());
    if rows.iter().any(|r| r.not_reporting) {
        rows.iter_mut().for_each(|r| r.not_reporting = false);
        apply_not_reporting(rows, view, fresh().as_ref());
    }
}

fn log_beat_read_once(failed: bool) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !failed {
        LOGGED.store(false, Ordering::Relaxed);
    } else if !LOGGED.swap(true, Ordering::Relaxed) {
        eprintln!("darkmux serve: GET /runs — reading the live session beats failed; no run is marked not reporting until it succeeds");
    }
}

/// Marks only when both the view and the beats were read: never not-reporting by default. Why: #3066.
pub fn apply_not_reporting(
    rows: &mut [Run],
    view: Option<&fleet_view::FleetView>,
    live: Option<&std::collections::HashSet<String>>,
) {
    if let (Some(view), Some(live)) = (view, live) {
        runs::mark_not_reporting(rows, view, live);
    }
}

/// Membership here is "running", so an unreadable substrate must not read as nothing live. Why: #638, #1483.
async fn fleet_dispatches_live_handler() -> axum::Json<wire::FleetDispatchesLiveResponse> {
    // env(DARKMUX_REDIS_URL) > config-assembled (#661 Slice 5).
    let redis_url = presence_hub_url();
    let (beats, state) = match redis_url {
        Some(url) => tokio::task::spawn_blocking(move || session_beats(&url, PresenceRead::ROUTE))
        .await
        .unwrap_or_else(|e| {
            eprintln!("darkmux serve: GET /fleet/dispatches/live task failed ({e})");
            (Vec::new(), source_state::SourceState::Unavailable { detail: PRESENCE_READ_FAILED })
        }),
        None => (Vec::new(), source_state::SourceState::Off),
    };
    axum::Json(wire::FleetDispatchesLiveResponse { dispatches: beats, meta: source_state::coverage_meta(&state) })
}

/// Denies every origin by default, `null` included, since a sandboxed iframe sends it. Why: #2155.
/// Opt in with `DARKMUX_DAEMON_CORS_ORIGINS`, matched exactly.
fn local_only_cors() -> tower_http::cors::CorsLayer {
    use axum::http::{HeaderValue, Method};
    use tower_http::cors::AllowOrigin;

    // env(DARKMUX_DAEMON_CORS_ORIGINS) > config.runtime.daemon_cors_origins >
    // "" (#661 Slice 4).
    let extra_origins = parse_cors_origins(
        &darkmux_types::config_access::daemon_cors_origins().unwrap_or_default(),
    );

    tower_http::cors::CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(
            move |origin: &HeaderValue, _parts: &axum::http::request::Parts| {
                let s = origin.to_str().unwrap_or("");
                let normalized_incoming = normalize_cors_origin(s);
                extra_origins
                    .iter()
                    .any(|allowed| allowed == &normalized_incoming)
            },
        ))
        .allow_methods([Method::GET])
}

/// Rejects only a literal `*`; `null` is an ordinary entry. Why: #288, #2155.
pub(crate) fn parse_cors_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|entry| {
            if entry == "*" {
                eprintln!(
                    "darkmux serve: DARKMUX_DAEMON_CORS_ORIGINS contains `*` — \
                     CORS does not wildcard via a literal `*` Origin header value; \
                     this entry is being ignored. Use specific origins like \
                     `http://localhost:5173` instead."
                );
                return None;
            }
            Some(normalize_cors_origin(entry))
        })
        .collect()
}

/// Default ports are not collapsed: `http://localhost` and `:80` stay distinct. Why: #288.
pub(crate) fn normalize_cors_origin(s: &str) -> String {
    let trimmed = s.trim().trim_end_matches('/');
    match trimmed.split_once("://") {
        Some((scheme, rest)) => format!("{}://{}", scheme.to_lowercase(), rest.to_lowercase()),
        None => trimmed.to_lowercase(),
    }
}

// Re-exported so `crate::serve::...` paths still resolve after the cycle-break. Why: #463.
pub use darkmux_flow::daemon_probe::{
    nudge_if_daemon_unreachable, DEFAULT_DAEMON_ADDR, DEFAULT_DAEMON_PORT,
};

/// SSE streams hold connections open, so graceful shutdown alone would never finish. Why: #121.
pub(crate) const SHUTDOWN_GRACE_SECS: u64 = 3;

// Build fails if the grace leaves this range. Why: #121.
const _: () = assert!(
    SHUTDOWN_GRACE_SECS <= 5,
    "SHUTDOWN_GRACE_SECS too long — operators will fall back to kill <pid>"
);
const _: () = assert!(
    SHUTDOWN_GRACE_SECS >= 1,
    "SHUTDOWN_GRACE_SECS too short — clean disconnects deserve a beat"
);

#[allow(clippy::too_many_arguments)]
fn build_startup_banner(
    addr: &std::net::SocketAddr,
    flows_dir: &std::path::Path,
    flows_dir_exists: bool,
    missions_dir: &std::path::Path,
    missions_dir_exists: bool,
    phases_dir: &std::path::Path,
    phases_dir_exists: bool,
    mission_count: usize,
    phase_count: usize,
    lab_dir: Option<&std::path::Path>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let version = env!("CARGO_PKG_VERSION");
    let flow_schema = darkmux_flow::FLOW_SCHEMA_VERSION;

    lines.push(format!("darkmux serve · v{version}"));
    lines.push(format!(
        "  viewer:   {}",
        darkmux_types::style::accent(&format!("http://{addr}/"))
    ));
    lines.push(format!("  flow schema:    {}", darkmux_types::style::dim(flow_schema)));
    lines.push(format!(
        "  flows dir:      {}",
        darkmux_types::style::dim(&flows_dir.display().to_string())
    ));
    lines.push(format!(
        "  missions:       {} loaded",
        darkmux_types::style::dim(&mission_count.to_string())
    ));
    lines.push(format!(
        "  phases:        {} loaded",
        darkmux_types::style::dim(&phase_count.to_string())
    ));

    // The same allowlist source and normalized form the router uses. Why: #875, #2155.
    let extra_list = parse_cors_origins(
        &darkmux_types::config_access::daemon_cors_origins().unwrap_or_default(),
    );
    if extra_list.is_empty() {
        lines.push(
            "  cors allowlist: (empty) — every origin denied; set DARKMUX_DAEMON_CORS_ORIGINS to opt in (e.g. null for a file:// viewer)"
                .to_string(),
        );
    } else {
        lines.push(format!(
            "  cors allowlist: {} (exact-match, normalized lowercase + no trailing slash)",
            darkmux_types::style::dim(&extra_list.join(", "))
        ));
    }

    lines.extend(auth_banner_lines(ServeAuth::resolve(), darkmux_types::config_access::fleet_listener_enabled()));

    if !flows_dir_exists {
        lines.push(darkmux_types::style::warn(
            "  ! flows dir doesn't exist yet — will be created on first record write",
        ));
    }
    if !missions_dir_exists {
        lines.push(darkmux_types::style::warn(&format!(
            "  ! missions dir not found at {} (/missions endpoint returns empty)",
            missions_dir.display()
        )));
    }
    if !phases_dir_exists {
        lines.push(darkmux_types::style::warn(&format!(
            "  ! phases dir not found at {} (/phases endpoint returns empty)",
            phases_dir.display()
        )));
    }

    match lab_dir {
        Some(dir) => lines.push(format!(
            "  lab dir:        {}",
            darkmux_types::style::dim(&dir.display().to_string())
        )),
        None => lines.push(
            "  lab dir:        none (pass --lab-dir <path> to enable the lab observer lens)"
                .to_string(),
        ),
    }

    lines.push(darkmux_types::style::success("  ready — Ctrl-C to stop"));
    lines
}

/// Flags as `Option`s, so "not passed" lets config win and the precedence is testable. Why: #2765.
pub fn resolve_listen_addr(port: Option<u16>, bind: Option<String>) -> (u16, String) {
    (
        port.unwrap_or_else(darkmux_types::config_access::serve_port),
        bind.unwrap_or_else(darkmux_types::config_access::serve_bind),
    )
}

/// Brackets through `format_listen_addr`, the helper doctor prints with, so IPv6 binds parse. Why: #2782.
pub fn listen_socket_addr(bind: &str, port: u16) -> Result<std::net::SocketAddr> {
    let rendered = darkmux_types::config_access::format_listen_addr(bind, port);
    rendered.parse::<std::net::SocketAddr>().map_err(|e| {
        anyhow::anyhow!(
            "cannot bind the serve daemon to `{bind}` (resolved to `{rendered}`): {e}.\n  \
             The bind must be an IP literal — `127.0.0.1` (the default), `::1`, `0.0.0.0`, `::`, \
             or one interface's address. A hostname is not accepted. \
             Set it with `darkmux config set serve.bind <addr>`; `darkmux doctor`'s `serve address` \
             row prints the resolved value and which tier it came from."
        )
    })
}

/// Read fresh: the daemon pins nothing into its children's env, so a `config set` reaches them at once. Why: #3112.
fn sandbox_configured_now() -> Option<darkmux_sandbox::BackendKind> {
    let path = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config;
    darkmux_sandbox::selection_in(&darkmux_types::config::DarkmuxConfig::load_from(&path)).ok().map(|s| s.kind)
}

fn wordmark(terminal: bool) -> String {
    if !terminal {
        return String::new();
    }
    let art = r#"██████╗  █████╗ ██████╗ ██╗  ██╗███╗   ███╗██╗   ██╗██╗  ██╗
██╔══██╗██╔══██╗██╔══██╗██║ ██╔╝████╗ ████║██║   ██║╚██╗██╔╝
██║  ██║███████║██████╔╝█████╔╝ ██╔████╔██║██║   ██║ ╚███╔╝ 
██║  ██║██╔══██║██╔══██╗██╔═██╗ ██║╚██╔╝██║██║   ██║ ██╔██╗ 
██████╔╝██║  ██║██║  ██║██║  ██╗██║ ╚═╝ ██║╚██████╔╝██╔╝ ██╗
╚═════╝ ╚═╝  ╚═╝╚═╝  ╚═╝╚═╝  ╚═╝╚═╝     ╚═╝ ╚═════╝ ╚═╝  ╚═╝"#;
    format!("{}\n  🤖 Mission control for your AI fleet.\n\n", darkmux_types::style::accent(art))
}

pub fn run(port: u16, bind: String, flows_dir: PathBuf, lab_dir: Option<PathBuf>) -> Result<()> {
    // A wrong-typed value or retired key would otherwise start on defaults, read auth off. Why: #2988.
    darkmux_types::config_enum::preflight(darkmux_types::config_enum::Scope::Serve)?;
    // Read at startup: `cargo install` replaces the file, so a later read reports a stale daemon fresh. Why: #1461.
    let _ = STARTUP_EXE_MTIME.set(current_exe_mtime());
    // Relayed work runs in this process: its dispatches must not probe for a daemon.
    darkmux_flow::daemon_probe::mark_running_inside_daemon();
    // A daemon outlives a hub outage; declared before the first flow record builds the sink. Why: #3023.
    darkmux_flow::set_sink_policy(darkmux_flow::SinkPolicy::LongLived)?;
    // (#2916 review M1) 10240 is macOS's per-process ceiling (OPEN_MAX).
    let _ = raise_open_file_limit(10_240);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let addr = listen_socket_addr(&bind, port)?;
        serve_auth_preflight(&bind, ServeAuth::resolve()).map_err(anyhow::Error::msg)?;
        // Name the address: the banner prints only after a bind, so a bare errno would be all of stderr. Why: #2782.
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| {
                format!(
                    "binding the serve daemon to {addr} — resolved from \
                     `env(DARKMUX_SERVE_BIND / DARKMUX_SERVE_PORT) > config.serve.* > \
                     127.0.0.1:8765`. `darkmux doctor`'s `serve address` row prints the \
                     resolved value and which tier it came from; change it with \
                     `darkmux config set serve.port <port>`"
                )
            })?;
        record_bound_addr(listener.local_addr().ok());
        // A `--port` is invisible to config, so this record tells every client where the daemon bound. Why: #3007.
        let _daemon_record = listener
            .local_addr()
            .ok()
            .map(|a| darkmux_types::daemon_record::publish(&a.ip().to_string(), a.port()));

        let flows_dir_exists = flows_dir.exists();
        let missions_dir = darkmux_crew::loader::missions_dir();
        let missions_dir_exists = missions_dir.exists();
        print!("{}", wordmark(std::io::stdout().is_terminal()));

        let phases_dir = darkmux_crew::loader::phases_dir();
        let phases_dir_exists = phases_dir.exists();
        let mission_count = darkmux_crew::loader::load_missions()
            .map(|v| v.len())
            .unwrap_or(0);
        let phase_count = darkmux_crew::loader::load_phases()
            .map(|v| v.len())
            .unwrap_or(0);
        for line in build_startup_banner(
            &addr,
            &flows_dir,
            flows_dir_exists,
            &missions_dir,
            missions_dir_exists,
            &phases_dir,
            phases_dir_exists,
            mission_count,
            phase_count,
            lab_dir.as_deref(),
        ) {
            println!("{line}");
        }

        // No Redis work queue here: it could not say who wrote an entry. Why: #2916.

        // Why: #638, #640.
        let _presence_handle = darkmux_flow::presence::spawn_emitter_thread();

        // Keyed by the bound port, and bound only after the TCP bind, so replacing a stale socket is safe. Why: #2928.
        let (_live_handle, live_ingest) = darkmux_flow::live::socket_path_for(&darkmux_flow::live::live_home(), addr.port())
            .and_then(|p| live_hub::spawn_ingest(p, addr.port(), live_hub::OWNERSHIP_CHECK))
            .unzip();
        // Built only now, so `/health` carries the ingest this daemon bound.
        let app = build_router_full(
            flows_dir.clone(),
            lab_dir.clone(),
            live_ingest.clone(),
            fleet_view::FleetContext::production(),
        );

        // Only the online and offline edges reach the durable stream, never the heartbeats. Why: #647.
        darkmux_flow::presence_reconciler::emit_machine_online_edge();
        let _reconciler_handle = darkmux_flow::presence_reconciler::spawn_reconciler_thread();
        // The hub catch-up check runs on its own thread: a slow hub must not delay
        // the reconciler's close-edges.
        let _hub_catch_up_handle = darkmux_flow::spawn_hub_catch_up_thread();

        // Stopped explicitly on shutdown: it has a cheap, prompt stop condition. Why: #2107, #1833.
        let host_sampler_stop = Arc::new(AtomicBool::new(false));
        let _host_sampler_handle = host_sampler::spawn(
            darkmux_types::config_access::host_sampler_interval_ms(),
            host_sampler::ring().clone(),
            Arc::clone(&host_sampler_stop),
            host_sampler::real_probe,
        );
        // Why: #3200.
        let _dispatch_reaper_handle =
            dispatch_reaper::spawn(dispatch_reaper::REAP_INTERVAL, Arc::clone(&host_sampler_stop));

        let (shutdown_tx, shutdown_rx_axum) = tokio::sync::watch::channel(false);

        // Why: #2916.
        fleet_listener::spawn_if_enabled(shutdown_rx_axum.clone());

        tokio::spawn(async move {
            shutdown_signal().await;
            host_sampler_stop.store(true, Ordering::SeqCst);
            if let Some(st) = &live_ingest {
                st.remove_socket_if_ours();
            }
            // Reap before axum drains, or the process could exit before the runner's kill check ran. Why: #2476.
            reap_dispatch_children_on_shutdown();
            let _ = shutdown_tx.send(true);
            eprintln!(
                "\ndarkmux serve: shutdown signal received, {SHUTDOWN_GRACE_SECS}s grace for in-flight connections"
            );
            // An OS thread, not a tokio task: a task dies with the runtime and could not force exit past a wedged thread. Why: #918.
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_secs(SHUTDOWN_GRACE_SECS));
                eprintln!(
                    "{}",
                    darkmux_types::style::warn(
                        "darkmux serve: force exit (a background thread blocked clean teardown past the grace window)"
                    )
                );
                std::process::exit(0);
            });
        });

        // Supplies the `ConnectInfo` `auth_mw` needs; without it every request fails closed. Why: #881, #1663.
        serve_viewer(listener, app, shutdown_rx_axum).await;

        println!("darkmux serve: clean shutdown");
        Ok::<_, anyhow::Error>(())
    })
}

/// Connections are capped and idle ones closed, so no peer can exhaust file descriptors. Why: #2916.
pub(crate) async fn serve_viewer(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    bounded_serve::serve_kept_alive(listener, app, bounded_serve::VIEWER, shutdown).await;
}

static STARTUP_EXE_MTIME: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();

fn current_exe_mtime() -> Option<u64> {
    let path = std::env::current_exe().ok()?;
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs(),
    )
}

/// `build` plus `binary_mtime`, since an uncommitted install keeps its SHA. Why: #1461.
/// Never the exe path: `/health` is auth-exempt, and a path names the home directory.
async fn health(
    State(state): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: axum::http::HeaderMap,
) -> axum::Json<wire::HealthResponse> {
    // A peer sees only the listener's coarse state. Why: #2916.
    let loopback_caller = is_local_request(peer.map(|c| c.0), &headers);
    // (#3112) The sandbox this daemon runs isolated work in; `None` when the
    // setting is refused (every launch through the daemon refuses it too).
    let daemon_sandbox = darkmux_sandbox::selection().ok().map(|s| s.kind);
    let configured = if loopback_caller { sandbox_configured_now() } else { None };
    axum::Json(wire::HealthResponse {
        darkmux_version: env!("CARGO_PKG_VERSION").to_string(),
        build: darkmux_types::build_version(),
        binary_mtime: STARTUP_EXE_MTIME.get().copied().flatten(),
        flow_schema_version: darkmux_flow::FLOW_SCHEMA_VERSION.to_string(),
        // The daemon's own view, not one from a shell whose PATH may differ. Why: #2916.
        fleet_listener: fleet_listener::listener_state(loopback_caller),
        // Why: #2916.
        fleet_busy: fleet_listener::listener_busy(loopback_caller),
        // Whether THIS process resolved a token, for `darkmux doctor` run from
        // a shell that may not have the one the daemon was started with.
        fleet_token_set: loopback_caller.then(darkmux_flow::serve_token_present),
        // This process's PATH, asked only while some work would run in Docker. Why: #3423, #3112.
        docker_on_path: (loopback_caller
            && !(daemon_sandbox.is_some_and(darkmux_sandbox::BackendKind::on_host)
                && configured.is_some_and(darkmux_sandbox::BackendKind::on_host)))
            .then(darkmux_sandbox::DockerBackend::on_path),
        sandbox: daemon_sandbox
            .filter(|_| loopback_caller)
            .map(|kind| darkmux_sandbox::setting_value(kind).to_string()),
        sandbox_configured: configured.map(|kind| darkmux_sandbox::setting_value(kind).to_string()),
        // For this machine only: an outage's reason is operator detail. Why: #3023.
        hub_link: if loopback_caller { darkmux_flow::hub_link() } else { None },
        // Why: #2916.
        open_file_limit: if loopback_caller { current_open_file_limit() } else { None },
        lifecycle_policy: runs::runs_policy(),
        // The cadence and the ingest's counters, never a sample. Why: #2928.
        live: wire::HealthLive {
            sample_ms: darkmux_types::config_access::live_sample_ms(),
            // Why: #2928.
            ingest: state.live_ingest.as_ref().map(|s| s.health()),
            received: live_hub::stats().received.load(Ordering::Relaxed),
            rejected: live_hub::stats().rejected.load(Ordering::Relaxed),
            handle_us: live_hub::stats().handle_ns.load(Ordering::Relaxed) / 1_000,
            viewers: live_hub::hub().receiver_count(),
        },
    })
}

#[allow(clippy::unnecessary_cast)]
pub fn current_open_file_limit() -> Option<u64> {
    // SAFETY: plain getrlimit on a stack struct.
    unsafe {
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        (libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0).then_some(lim.rlim_cur as u64)
    }
}

/// launchd starts a daemon at 256; running out let a connection flood take the viewer down. Why: #2916.
#[allow(clippy::unnecessary_cast)] // `rlim_t` is not u64 on every target
pub fn raise_open_file_limit(target: u64) -> Option<(u64, u64)> {
    // SAFETY: plain getrlimit/setrlimit on a stack struct.
    unsafe {
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return None;
        }
        let old = lim.rlim_cur as u64;
        let want = target.min(lim.rlim_max as u64);
        if want <= old {
            return Some((old, old));
        }
        lim.rlim_cur = want as libc::rlim_t;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
            return Some((old, old));
        }
        Some((old, want))
    }
}

/// Both canonicalized, so a symlink out of the base is caught.
pub fn path_is_within(path: &StdPath, base_dir: &StdPath) -> bool {
    let (Ok(canon_base), Ok(canon_path)) = (std::fs::canonicalize(base_dir), std::fs::canonicalize(path)) else {
        return false;
    };
    canon_path.starts_with(&canon_base)
}

async fn missions_handler() -> axum::Json<wire::MissionsResponse> {
    let result = tokio::task::spawn_blocking(darkmux_crew::loader::load_missions).await;
    let missions = match result {
        Ok(Ok(m)) => m,
        _ => Vec::new(),
    };
    axum::Json(wire::MissionsResponse { missions, generated_at_ms: current_millis() })
}

/// Why: #3428.
pub(crate) static RUNS_BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Why: #3428.
#[cfg(test)]
pub(crate) static RUNS_BUILD_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A build costs seconds and every viewer polls every 5s; a new flow record means a new build. Why: #3428.
const RUNS_CACHE_TTL: Duration = Duration::from_secs(10);

/// One more TTL, so a viewer polling every 5s never waits a rebuild out. Why: #3428.
const RUNS_STALE_BOUND: Duration = Duration::from_secs(2 * RUNS_CACHE_TTL.as_secs());

#[derive(Clone)]
struct BuiltRuns {
    sources: (PathBuf, Option<PathBuf>),
    inputs: u64,
    at: std::time::SystemTime,
    built_at_ms: u64,
    rows: Vec<runs::Run>,
    off_rows: (wire::OffRowUsage, wire::OffRowUsage),
    fleet_state: source_state::SourceState,
}

/// Held across a foreground build, so concurrent requests wait for it; a background rebuild runs outside. Why: #3428.
#[derive(Default)]
struct RunsCache {
    built: Option<BuiltRuns>,
    failed: Option<((PathBuf, Option<PathBuf>), std::time::SystemTime)>,
    /// A foreground build ends it, so a superseded rebuild is dropped.
    rebuilding: Option<u64>,
    generation: u64,
    rebuild_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Cleared on drop, so a rebuild lost with its runtime never blocks the next. Why: #3428.
struct RebuildTicket {
    generation: u64,
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for RebuildTicket {
    fn drop(&mut self) {
        self.in_flight.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl RunsCache {
    fn backing_off(&self, sources: &(PathBuf, Option<PathBuf>), now: std::time::SystemTime) -> bool {
        self.failed.as_ref().is_some_and(|(s, at)| s == sources && wall_clock_cache_is_fresh(*at, now, RUNS_CACHE_TTL))
    }

    fn fresh(&self, sources: &(PathBuf, Option<PathBuf>), inputs: u64, now: std::time::SystemTime) -> Option<BuiltRuns> {
        self.built
            .as_ref()
            .filter(|b| b.sources == *sources && b.inputs == inputs && wall_clock_cache_is_fresh(b.at, now, RUNS_CACHE_TTL))
            .cloned()
    }

    fn stale(
        &mut self,
        sources: &(PathBuf, Option<PathBuf>),
        inputs: u64,
        now: std::time::SystemTime,
    ) -> Option<(BuiltRuns, Option<RebuildTicket>)> {
        let built = self
            .built
            .as_ref()
            .filter(|b| b.sources == *sources && b.inputs == inputs && wall_clock_cache_is_fresh(b.at, now, RUNS_STALE_BOUND))?
            .clone();
        if self.rebuild_in_flight.load(std::sync::atomic::Ordering::SeqCst) {
            return Some((built, None));
        }
        self.generation += 1;
        self.rebuilding = Some(self.generation);
        self.rebuild_in_flight.store(true, std::sync::atomic::Ordering::SeqCst);
        let ticket = RebuildTicket {
            generation: self.generation,
            in_flight: std::sync::Arc::clone(&self.rebuild_in_flight),
        };
        Some((built, Some(ticket)))
    }

    fn install_rebuild(
        &mut self,
        ticket: &RebuildTicket,
        sources: (PathBuf, Option<PathBuf>),
        built: Result<BuiltRuns, String>,
        now: std::time::SystemTime,
    ) {
        if self.rebuilding == Some(ticket.generation) {
            self.record(sources, built, now);
        }
    }

    fn record(
        &mut self,
        sources: (PathBuf, Option<PathBuf>),
        built: Result<BuiltRuns, String>,
        now: std::time::SystemTime,
    ) -> Option<BuiltRuns> {
        self.rebuilding = None;
        match built {
            Ok(built) => {
                self.built = Some(built.clone());
                self.failed = None;
                Some(built)
            }
            Err(e) => {
                eprintln!("darkmux serve: GET /runs aggregation task failed ({e}); serving no rows");
                self.failed = Some((sources, now));
                None
            }
        }
    }
}

fn runs_cache() -> &'static tokio::sync::Mutex<RunsCache> {
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<RunsCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(RunsCache::default()))
}

/// A record the build skips (this daemon's own telemetry) changes nothing, so it costs no rebuild. Why: #3428.
fn runs_inputs(flows_dir: &StdPath) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let fleet = fleet_flow_records();
    fleet.records.len().hash(&mut h);
    fleet.records.values().last().and_then(|v| v.get("hub_id")).and_then(|v| v.as_str()).hash(&mut h);
    runs::hash_daemon_runs_records(flows_dir, &mut h);
    h.finish()
}

fn build_runs_list(flows_dir: PathBuf, lab_dir: Option<PathBuf>, inputs: u64) -> BuiltRuns {
    let (at, built_at_ms) = (std::time::SystemTime::now(), current_millis());
    let fleet = fleet_flow_records();
    #[cfg(test)]
    std::thread::sleep(Duration::from_millis(RUNS_BUILD_DELAY_MS.swap(0, std::sync::atomic::Ordering::SeqCst)));
    RUNS_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let built = runs::build_runs_for_daemon(&flows_dir, lab_dir.as_deref(), &fleet.records);
    let off = |s: &usage_sum::UsageSplit| wire::OffRowUsage { calls: s.calls, tokens: s.total };
    BuiltRuns {
        off_rows: (off(&built.usage.no_run), off(&built.usage.unlisted)),
        rows: built.runs,
        fleet_state: fleet.state,
        sources: (flows_dir, lab_dir),
        inputs,
        at,
        built_at_ms,
    }
}

/// Past the TTL with unchanged inputs it is served at once and rebuilt in the background. Why: #3428.
/// `None` for a TTL after a failed build, so waiting requests do not each retry it.
async fn served_runs_list(flows_dir: PathBuf, lab_dir: Option<PathBuf>) -> Option<BuiltRuns> {
    let mut slot = runs_cache().lock().await;
    let sources = (flows_dir, lab_dir);
    if slot.backing_off(&sources, std::time::SystemTime::now()) {
        return None;
    }
    let dir = sources.0.clone();
    let inputs = tokio::task::spawn_blocking(move || runs_inputs(&dir)).await.ok()?;
    if let Some(built) = slot.fresh(&sources, inputs, std::time::SystemTime::now()) {
        return Some(built);
    }
    if let Some((built, start)) = slot.stale(&sources, inputs, std::time::SystemTime::now()) {
        if let Some(ticket) = start {
            tokio::spawn(rebuild_runs_list(ticket, sources, inputs));
        }
        return Some(built);
    }
    let (flows_dir, lab_dir) = sources.clone();
    let built = tokio::task::spawn_blocking(move || build_runs_list(flows_dir, lab_dir, inputs)).await;
    slot.record(sources, built.map_err(|e| e.to_string()), std::time::SystemTime::now())
}

async fn rebuild_runs_list(ticket: RebuildTicket, sources: (PathBuf, Option<PathBuf>), inputs: u64) {
    let (flows_dir, lab_dir) = sources.clone();
    let built = tokio::task::spawn_blocking(move || build_runs_list(flows_dir, lab_dir, inputs)).await;
    runs_cache()
        .lock()
        .await
        .install_rebuild(&ticket, sources, built.map_err(|e| e.to_string()), std::time::SystemTime::now());
}

/// Read-only across the lab, flow and crew boundary (contract 3); a failed build answers `unavailable`, never an idle fleet. Why: #1508, #3428.
async fn runs_handler(State(state): State<AppState>) -> axum::Json<wire::RunsResponse> {
    // Why: #1705, #3428.
    let built = served_runs_list(state.flows_dir.clone(), state.lab_dir.clone()).await;
    let Some(built) = built else {
        return failed_runs_response();
    };
    let BuiltRuns { mut rows, off_rows: (no_run, unlisted), fleet_state, built_at_ms, .. } = built;
    // Only running rows are marked, so a board with none reads neither the view nor the beats. Why: #3428.
    let rows = if rows.iter().any(|r| r.status == runs::RunStatus::Running) {
        let view = fleet_view::cached_view_behind(&state).await.ok();
        let marked = tokio::task::spawn_blocking(move || {
            let live = live_session_ids();
            log_beat_read_once(live.is_none());
            mark_not_reporting_served(&mut rows, view.as_ref(), live, || live_session_ids_read(PresenceRead::CONFIRM));
            rows
        })
        .await;
        let Ok(rows) = marked else {
            eprintln!("darkmux serve: GET /runs not-reporting task failed; serving no rows");
            return failed_runs_response();
        };
        rows
    } else {
        rows
    };
    axum::Json(wire::RunsResponse {
        runs: rows,
        no_run,
        unlisted,
        generated_at_ms: built_at_ms,
        meta: source_state::coverage_meta(&fleet_state),
        policy: runs::runs_policy(),
    })
}

fn failed_runs_response() -> axum::Json<wire::RunsResponse> {
    axum::Json(wire::RunsResponse {
        runs: Vec::new(),
        no_run: Default::default(),
        unlisted: Default::default(),
        generated_at_ms: current_millis(),
        meta: source_state::coverage_meta(&source_state::SourceState::Unavailable { detail: "the run aggregation failed" }),
        policy: runs::runs_policy(),
    })
}

async fn phases_handler() -> axum::Json<wire::PhasesResponse> {
    let result = tokio::task::spawn_blocking(darkmux_crew::loader::load_phases).await;
    let phases = match result {
        Ok(Ok(s)) => s,
        _ => Vec::new(),
    };
    axum::Json(wire::PhasesResponse { phases, generated_at_ms: current_millis() })
}


enum GraphSource {
    Local(mission_graph::MissionGraph),
    Peer(serde_json::Value),
    NotFound,
}

/// A request already carrying the relay header never relays again: at most one peer hop. Why: #1466.
async fn mission_graph_json_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    if !is_valid_catalog_id(&id) {
        return (
            StatusCode::BAD_REQUEST,
            "invalid mission id (alphanumeric + -_.: , <=128 chars)",
        )
            .into_response();
    }
    let id_owned = id.clone();
    // Read before the blocking task, so peer-controlled input enters it only as a `bool`. Why: #1466.
    let already_relayed = headers.contains_key(peer_graph::PEER_RELAY_HEADER);
    // Why: #1432.
    let flows_dir = state.flows_dir.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<GraphSource> {
        match mission_graph::build_mission_graph(&id_owned, &flows_dir)? {
            Some(graph) => Ok(GraphSource::Local(graph)),
            // `fleet_flow_records()` is the same cached read `/runs` pays for, so this costs nothing extra. Why: #1466.
            None => {
                let fleet = fleet_flow_records();
                match peer_graph::try_peer_graph(&id_owned, &flows_dir, &fleet.records, already_relayed) {
                    Some(graph) => Ok(GraphSource::Peer(graph)),
                    None => Ok(GraphSource::NotFound),
                }
            }
        }
    })
    .await;
    match result {
        Ok(Ok(GraphSource::Local(graph))) => axum::Json(graph).into_response(),
        Ok(Ok(GraphSource::Peer(graph))) => axum::Json(graph).into_response(),
        Ok(Ok(GraphSource::NotFound)) => (
            StatusCode::NOT_FOUND,
            format!("no mission with id `{id}` found\n"),
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to build mission graph: {e:#}\n"),
        )
            .into_response(),
        Err(_join_err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "mission graph builder task panicked\n",
        )
            .into_response(),
    }
}

async fn web_manifest_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/manifest+json; charset=utf-8")],
        WEB_MANIFEST,
    )
}

async fn apple_touch_icon_handler() -> impl IntoResponse {
    png_response(APPLE_TOUCH_ICON_PNG)
}

async fn icon_192_handler() -> impl IntoResponse {
    png_response(ICON_192_PNG)
}

async fn favicon_32_handler() -> impl IntoResponse {
    png_response(FAVICON_32_PNG)
}

async fn favicon_16_handler() -> impl IntoResponse {
    png_response(FAVICON_16_PNG)
}

async fn icon_512_handler() -> impl IntoResponse {
    png_response(ICON_512_PNG)
}

async fn icon_512_maskable_handler() -> impl IntoResponse {
    png_response(ICON_512_MASKABLE_PNG)
}

/// A long `Cache-Control` is safe: the icon is fixed by the daemon build. Why: #1403.
fn png_response(bytes: &'static [u8]) -> axum::response::Response {
    (
        StatusCode::OK,
        [
            ("content-type", "image/png"),
            ("cache-control", "public, max-age=86400"),
        ],
        bytes,
    )
        .into_response()
}

fn current_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// Lab routes read only `AppState::lab_dir`, never the flow stream or another machine: no federation. Why: #1247.

const LAB_SCAN_MAX_DEPTH: usize = 4;

/// A bench run's `worktrees/` is a full checkout, deep and wide even within the depth cap. Why: #1247.
const LAB_SCAN_SKIP_DIRS: &[&str] =
    &["worktrees", "cases", ".git", "node_modules", "__pycache__", "target"];

/// The client backfills through `offset`, so a huge run is never read whole. Why: #1247.
const MAX_LAB_EVENTS_READ_BYTES: usize = 2 << 20; // 2 MiB

/// Every `/lab/*` `dir` goes through this; `path_is_within`'s canonicalize is the real boundary. Why: #1247.
/// `dir == ""` is `lab_dir` itself, so a run at the root stays drillable.
fn resolve_lab_run_dir(lab_dir: &StdPath, dir: &str) -> Option<PathBuf> {
    if StdPath::new(dir).is_absolute() {
        return None;
    }
    if StdPath::new(dir)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let candidate = lab_dir.join(dir);
    path_is_within(&candidate, lab_dir).then_some(candidate)
}

/// One run cluster's summary row for `GET /lab/runs`.
///
/// `pub(crate)` (was private until #1508 step 3): the `/runs` aggregator's
/// `runs` module reads this struct directly to fold lab-bench runs into the
/// flat cross-source view-model — see `runs::lab_summary_to_run`. No change
/// to the wire shape or to `/lab/runs`'s own behavior; this is purely a
/// crate-internal visibility widening so a sibling module can reuse the
/// SAME scan `/lab/runs` already does, rather than re-deriving it.
#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct LabRunSummary {
    /// POSIX-style path relative to `lab_dir` — the identifier every other
    /// `/lab/*` endpoint's `dir` query param takes.
    pub(crate) dir: String,
    /// Newest mtime among the run's marker artifacts, epoch milliseconds.
    #[cfg_attr(test, ts(type = "number"))]
    pub(crate) mtime_ms: u64,
    pub(crate) case_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) crew: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) exec_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) profile: Option<String>,
    /// The resolved per-seat staffing (model/k/max_tokens/n_ctx) this run
    /// actually used — `None` only for a brand-new live run whose first case
    /// hasn't completed yet (no `funnels.json` snapshot exists).
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "serialize_staffing_view")]
    #[cfg_attr(test, ts(as = "Option<wire::LabStaffing>", optional))]
    pub(crate) staffing: Option<darkmux_lab::lab::review::StaffingSnapshot>,
    #[cfg_attr(test, ts(type = "number"))]
    pub(crate) bundles: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub(crate) raw_flags: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub(crate) deduped_flags: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub(crate) confirmed: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub(crate) needs_check: usize,
    #[cfg_attr(test, ts(type = "number"))]
    pub(crate) archived: usize,
    pub(crate) degenerate: bool,
    /// `scores.json` exists — the run reached its terminal artifact write.
    /// The viewer's live/finished badge keys on this.
    pub(crate) finished: bool,
    /// (#1930/#1937) The run's own lifecycle status, when it wrote one. `None`
    /// for runs recorded before this record existed — those keep the old
    /// artifact-and-staleness inference, so this is additive, not a migration.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) lifecycle_status: Option<darkmux_lab::lab::lifecycle::LifecycleStatus>,
    /// (#2860) `manifest.json`'s `ok`: how the run's DISPATCH ended. The
    /// lifecycle's `complete` only says the harness ran to the end (see
    /// `lab::run`'s own comment at `finish_complete`), so the two together
    /// are the outcome. `None` when there is no manifest yet, or no `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) run_ok: Option<bool>,
    /// (F2) `manifest.json`'s `escalation`: the runtime's `escalation_*`
    /// result when the dispatch stopped on purpose and handed the work to a
    /// higher tier. `run_ok` is false then; this is what tells an escalation
    /// from an error. `None` when the run did not escalate.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) escalation: Option<String>,
    /// `manifest.json`'s `workload`: what the run dispatched.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) workload: Option<String>,
    /// `manifest.json`'s `verify.passed`: what the workload's own tests said,
    /// which `run_ok` (the dispatch result) does not carry (#2494). `None`
    /// when nothing was checked or there is no manifest yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) verify_passed: Option<bool>,
    /// (#2812) The lifecycle record's own `started_at_ms` — the run's real
    /// START, written before the provider is ever called. `LabRunSummary`
    /// carried no start timestamp at all before this, which is why
    /// `runs::lab_summary_to_run` set `started_ts: None` on every lab row
    /// and why `runActivity`'s `updated_ts || completed_ts || started_ts`
    /// fallback chain had nothing left to fall back TO when the artifact
    /// mtime was missing. `None` for a run recorded before the lifecycle
    /// record existed, same additive posture as `lifecycle_status`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(type = "number", optional))]
    pub(crate) lifecycle_started_at_ms: Option<u64>,
    /// (#2462 review) The lifecycle record's own `error` string, carried
    /// alongside the status because the status ALONE cannot say which of
    /// `Interrupted`'s two writers produced it. `finish_interrupted` (the
    /// explicit signal path) always fills this in; `RunLifecycle::drop`
    /// (the #1930 backstop, which fires on any early return, `?` or
    /// unwinding panic and knows only that the run stopped) always leaves
    /// it `None`. Downstream, `runs::lab_summary_to_run` is the consumer
    /// that has to tell them apart — without this field it was claiming a
    /// deliberate human teardown for every `Drop`-written record ever
    /// archived.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) lifecycle_error: Option<String>,
    pub(crate) has_reviews: bool,
    pub(crate) has_events: bool,
    /// (#1982, extended #2511) The session_id the run's OWN inner dispatch
    /// used — read from `manifest.json` when it exists (a completed run),
    /// falling back to `lifecycle.json`'s own `session_id` (#2511) when it
    /// doesn't (a LIVE run). Exists so `runs::build_runs` can claim this
    /// session for the lab run — an absent value claims nothing and the
    /// ghost persists, which is the honest degradation.
    ///
    /// SCOPE, stated exactly, because the field is easy to over-read as "a
    /// lab run now always folds into one row". It carries a session that
    /// actually MATCHES the run's own dispatch bookends for a `coding-task`
    /// / `prompt` run, and only those:
    ///
    /// - Those two providers write the verbatim string passed to
    ///   `crew::dispatch::dispatch`, so the claim matches a real bookend.
    /// - **#2511 closed the live-window gap.** `manifest.json` is still
    ///   only written at run END, but the SAME provider now reports its
    ///   freshly-minted session id back to `lifecycle.json`
    ///   (`RunLifecycle::set_session_id`) immediately, before dispatching —
    ///   so for the run's whole DURATION, not just after it finishes,
    ///   there is now something here to claim. `manifest.json` wins when
    ///   both exist (same string either way, for these two providers).
    /// - `tool-bench` writes a `session_id` it never dispatched under (it
    ///   mints a fresh one at manifest-write time; its real per-trial
    ///   sessions carry the task/trial suffixes) and never calls
    ///   `set_session_id` either (see that provider's own `run()` doc), so
    ///   its claim matches no bookend and its ghosts persist.
    /// - `None` besides those: a pre-#1982 artifact, a provider that writes
    ///   no manifest and never minted a session yet, or a manifest caught
    ///   mid-write.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub(crate) session_id: Option<String>,
}

fn serialize_staffing_view<S: serde::Serializer>(
    staffing: &Option<darkmux_lab::lab::review::StaffingSnapshot>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::Serialize;
    staffing.as_ref().map(wire::LabStaffing::from).serialize(serializer)
}

/// Carries `dir` and `exists` too, so the three empty cases can be told apart. Why: #1585, #1584.
async fn lab_runs_handler(State(state): State<AppState>) -> axum::Json<wire::LabRunsResponse> {
    let Some(lab_dir) = state.lab_dir.clone() else {
        // Still reachable: `build_router` (test-only) threads `lab_dir: None`.
        return axum::Json(wire::LabRunsResponse {
            configured: false,
            dir: None,
            exists: false,
            runs: Vec::new(),
        });
    };
    let shown = lab_dir.display().to_string();
    let exists = lab_dir.is_dir();
    let runs = tokio::task::spawn_blocking(move || scan_lab_runs(&lab_dir)).await.unwrap_or_default();
    axum::Json(wire::LabRunsResponse { configured: true, dir: Some(shown), exists, runs })
}

pub(crate) fn scan_lab_runs(lab_dir: &StdPath) -> Vec<LabRunSummary> {
    let mut out = Vec::new();
    scan_lab_dir_rec(lab_dir, lab_dir, 0, &mut out);
    // `sort_by_key` with `Reverse`: CI's newer clippy lints the comparator form.
    out.sort_by_key(|r| std::cmp::Reverse(r.mtime_ms));
    out
}

fn scan_lab_dir_rec(dir: &StdPath, lab_dir: &StdPath, depth: usize, out: &mut Vec<LabRunSummary>) {
    if depth > LAB_SCAN_MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let has_reviews = dir.join("funnels.json").is_file();
    let has_events = dir.join("funnel-events.jsonl").is_file();
    let has_scores = dir.join("scores.json").is_file();
    // The lifecycle record is the only marker while a run is live. Why: #1937.
    let has_lifecycle = dir.join(darkmux_lab::lab::lifecycle::LIFECYCLE_FILE).is_file();
    if has_reviews || has_events || has_scores || has_lifecycle {
        if let Some(summary) = build_lab_run_summary(dir, lab_dir, has_reviews, has_events, has_scores) {
            out.push(summary);
        }
        // No `return`: a stray marker must not swallow the runs nested beneath it. Why: #1247.
    }
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        // The entry's own type: a symlinked directory is skipped, never walked.
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if LAB_SCAN_SKIP_DIRS.contains(&name.to_string_lossy().as_ref()) {
            continue;
        }
        subdirs.push(entry.path());
    }
    for sub in subdirs {
        scan_lab_dir_rec(&sub, lab_dir, depth + 1, out);
    }
}

/// Archive only: no writer produces it since #2310, so it is read leniently.
fn read_archived_reviews(run_dir: &StdPath) -> Vec<darkmux_lab::lab::review::ReviewEnvelope> {
    std::fs::read_to_string(run_dir.join("funnels.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn build_lab_run_summary(
    dir: &StdPath,
    lab_dir: &StdPath,
    has_reviews: bool,
    has_events: bool,
    has_scores: bool,
) -> Option<LabRunSummary> {
    let rel = dir
        .strip_prefix(lab_dir)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");

    // Read from the directory, not a filename list: a coding-task run writes none of the old names. Why: #2812.
    // Subdirectories are skipped: a directory's mtime does not move when a file inside it is edited.
    let mut mtime_ms = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            if let Ok(ms) = mtime_ms_of(&entry.path()) {
                mtime_ms = mtime_ms.max(ms);
            }
        }
    }

    let mut case_ids: Vec<String> = Vec::new();
    let mut crew: Option<String> = None;
    let mut exec_mode: Option<String> = None;
    let mut staffing = None;
    let mut bundles = 0usize;
    let mut raw_flags = 0usize;
    let mut deduped_flags = 0usize;
    let mut confirmed = 0usize;
    let mut needs_check = 0usize;
    let mut archived = 0usize;
    let mut degenerate = false;

    if has_reviews {
        for e in &read_archived_reviews(dir) {
            if !case_ids.contains(&e.case_id) {
                case_ids.push(e.case_id.clone());
            }
            if crew.is_none() {
                crew = Some(e.crew.clone());
            }
            if exec_mode.is_none() {
                exec_mode = Some(e.mode.clone());
            }
            if staffing.is_none() {
                staffing = e.staffing.clone();
            }
            bundles += e.bundles;
            raw_flags += e.raw_flags;
            deduped_flags += e.deduped_flags;
            confirmed += e.confirmed;
            needs_check += e.needs_check;
            archived += e.archived;
            degenerate = degenerate || e.degenerate.is_some();
        }
    }

    let mut profile: Option<String> = None;
    if has_scores {
        if let Ok(doc) = darkmux_lab::lab::scores::read_scores(&dir.join("scores.json")) {
            profile = doc.provenance.profile.clone();
            // A non-funnel bench carries its case ids only in the score rows.
            if !has_reviews {
                for r in &doc.rows {
                    if r.axis == "case" {
                        if let Some(cid) = r.detail.get("case").and_then(|v| v.as_str()) {
                            if !case_ids.contains(&cid.to_string()) {
                                case_ids.push(cid.to_string());
                            }
                        }
                    }
                }
                if crew.is_none() {
                    crew = doc.extras.get("crew").and_then(|v| v.as_str()).map(str::to_string);
                }
                if exec_mode.is_none() {
                    exec_mode =
                        doc.extras.get("exec_mode").and_then(|v| v.as_str()).map(str::to_string);
                }
            }
        }
    }


    case_ids.sort();

    let lifecycle_record = darkmux_lab::lab::lifecycle::read(dir);

    // `None` is a non-claim, never a fallback to a guessable id. Why: #1982.
    // Before the manifest exists, the live lifecycle record holds the session id. Why: #2511.
    let manifest = darkmux_lab::lab::manifest::RunManifest::read_lenient(dir);
    let session_id = manifest
        .as_ref()
        .and_then(|m| m.session_id.clone())
        .or_else(|| lifecycle_record.as_ref().and_then(|r| r.session_id.clone()));
    let run_ok = manifest.as_ref().and_then(|m| m.ok);

    Some(LabRunSummary {
        dir: rel,
        mtime_ms,
        case_ids,
        crew,
        exec_mode,
        profile,
        staffing,
        bundles,
        raw_flags,
        deduped_flags,
        confirmed,
        needs_check,
        archived,
        degenerate,
        finished: has_scores,
        // One read per artifact; a run finishing between the two reads is an accepted one-poll inconsistency. Why: #2462, #2511.
        lifecycle_status: lifecycle_record.as_ref().map(|r| r.status),
        lifecycle_started_at_ms: lifecycle_record.as_ref().map(|r| r.started_at_ms),
        lifecycle_error: lifecycle_record.and_then(|r| r.error),
        has_reviews,
        has_events,
        session_id,
        run_ok,
        escalation: manifest.as_ref().and_then(|m| m.escalation.clone()),
        workload: manifest.as_ref().and_then(|m| m.workload.clone()),
        verify_passed: manifest.as_ref().and_then(darkmux_lab::lab::manifest::RunManifest::verify_passed),
    })
}

fn mtime_ms_of(path: &StdPath) -> std::io::Result<u64> {
    let meta = std::fs::metadata(path)?;
    let modified = meta.modified()?;
    Ok(modified
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0))
}


#[derive(serde::Deserialize)]
struct LabDirQuery {
    dir: String,
}

/// No byte cap: these are bounded artifacts darkmux wrote; only the live events file grows without bound. Why: #1247.
async fn lab_run_detail_handler(
    State(state): State<AppState>,
    Query(q): Query<LabDirQuery>,
) -> impl IntoResponse {
    let Some(lab_dir) = state.lab_dir.clone() else {
        return lab_not_configured();
    };
    let Some(run_dir) = resolve_lab_run_dir(&lab_dir, &q.dir) else {
        return lab_bad_dir();
    };
    let dir_label = q.dir.clone();
    let (reviews, scores) = tokio::task::spawn_blocking(move || {
        let reviews: Vec<wire::LabReviewSummary> = read_archived_reviews(&run_dir)
            .iter()
            .map(wire::LabReviewSummary::from)
            .collect();
        let scores = darkmux_lab::lab::scores::read_scores(&run_dir.join("scores.json"))
            .ok()
            .map(|_doc| wire::LabScoresSummary {});
        (reviews, scores)
    })
    .await
    .unwrap_or_default();
    axum::Json(wire::LabRunDetailResponse { dir: dir_label, reviews, scores }).into_response()
}

#[derive(serde::Deserialize)]
struct LabEventsQuery {
    dir: String,
    #[serde(default)]
    offset: u64,
}

/// Polled, not SSE: a long-lived stream over a tailscale hop drops silently. Why: #1227.
async fn lab_run_events_handler(
    State(state): State<AppState>,
    Query(q): Query<LabEventsQuery>,
) -> impl IntoResponse {
    let Some(lab_dir) = state.lab_dir.clone() else {
        return lab_not_configured();
    };
    let Some(run_dir) = resolve_lab_run_dir(&lab_dir, &q.dir) else {
        return lab_bad_dir();
    };
    let offset = q.offset;
    match tokio::task::spawn_blocking(move || tail_lab_events(&run_dir, offset)).await {
        Ok(resp) => axum::Json(resp).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "darkmux serve: lab events read failed\n",
        )
            .into_response(),
    }
}

fn lab_not_configured() -> Response {
    (
        StatusCode::NOT_FOUND,
        "darkmux serve: lab observer not configured — restart with --lab-dir <path>\n",
    )
        .into_response()
}

fn lab_bad_dir() -> Response {
    (
        StatusCode::BAD_REQUEST,
        "darkmux serve: bad or out-of-bounds lab run dir\n",
    )
        .into_response()
}

/// Consumes only through the last complete line, so `next_offset` always lands on a line boundary. Why: #1247.
fn tail_lab_events(dir: &StdPath, offset: u64) -> wire::LabRunEventsResponse {
    let path = dir.join("funnel-events.jsonl");
    let finished = dir.join("scores.json").is_file();
    let empty = |next_offset: u64| wire::LabRunEventsResponse { lines: Vec::new(), next_offset, finished };

    let Ok(mut file) = std::fs::File::open(&path) else {
        return empty(offset);
    };
    let Ok(meta) = file.metadata() else {
        return empty(offset);
    };
    let len = meta.len();
    if offset >= len {
        // A stale offset (a truncated file) clamps to 0, so the client recovers instead of wedging.
        return empty(if offset > len { 0 } else { offset });
    }

    use std::io::{Read, Seek, SeekFrom};
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return empty(offset);
    }
    let cap = (len - offset).min(MAX_LAB_EVENTS_READ_BYTES as u64) as usize;
    let mut buf = vec![0u8; cap];
    let Ok(n) = file.read(&mut buf) else {
        return empty(offset);
    };
    buf.truncate(n);

    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return empty(offset);
    };
    let consumed = &buf[..=last_nl];
    let mut lines = Vec::new();
    for line in consumed.split(|&b| b == b'\n') {
        if line.is_empty() || line.len() > MAX_FLOW_LINE_BYTES {
            continue;
        }
        if let Some(v) = std::str::from_utf8(line).ok().and_then(darkmux_flow::reader::parse_value) {
            lines.push(v);
        }
    }
    wire::LabRunEventsResponse { lines, next_offset: offset + last_nl as u64 + 1, finished }
}

/// Its consumer is `darkmux machine status <id>`'s peer read; the viewer never fetches it. Why: #1426.
async fn machine_status_handler() -> axum::Json<wire::MachineStatusResponse> {
    let result = tokio::task::spawn_blocking(served_engine_residents).await;
    let (r, read_at_ms) = match result {
        Ok(read) => (read.residents, read.read_at_ms),
        Err(_) => (EngineResidents::panicked(), current_millis()),
    };
    axum::Json(machine_status_body(r, read_at_ms))
}

pub(crate) fn machine_status_body(r: EngineResidents, read_at_ms: u64) -> wire::MachineStatusResponse {
    wire::MachineStatusResponse {
        lms_unreachable: r.unknown.is_some(),
        models: r.models,
        engine: r.engine,
        engine_servers: r.servers,
        generated_at_ms: read_at_ms,
    }
}

/// Headroom is computed at the same moment as the listing, so a just-unloaded model never counts twice. Why: #3428.
#[derive(Clone)]
pub(crate) struct ResidentsRead {
    pub(crate) residents: EngineResidents,
    pub(crate) ram_free_for_ai_bytes: Option<u64>,
    pub(crate) read_at_ms: u64,
}

impl ResidentsRead {
    pub(crate) fn now() -> Self {
        let residents = local_engine_residents();
        let ram_free_for_ai_bytes = darkmux_doctor::ai_headroom_bytes_with(&residents.models);
        Self { residents, ram_free_for_ai_bytes, read_at_ms: current_millis() }
    }
}

/// Each read spawns `lms ps`, and every peer's fleet view reads the card about every 5s. Why: #3428.
pub(crate) const SERVED_RESIDENTS_TTL: Duration = Duration::from_secs(10);

/// Failures are kept too, so a wedged `lms` costs one bounded attempt per TTL; wall clock across sleep. Why: #3428.
pub(crate) fn served_engine_residents() -> ResidentsRead {
    type Slot = Option<(String, std::time::SystemTime, ResidentsRead)>;
    static SLOT: std::sync::Mutex<Slot> = std::sync::Mutex::new(None);
    let key = format!(
        "{}\0{}",
        darkmux_types::config_access::default_engine(),
        darkmux_types::config_access::lms_bin()
    );
    let mut slot = SLOT.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((k, at, read)) = slot.as_ref() {
        if *k == key && wall_clock_cache_is_fresh(*at, std::time::SystemTime::now(), SERVED_RESIDENTS_TTL) {
            return read.clone();
        }
    }
    let read = ResidentsRead::now();
    *slot = Some((key, std::time::SystemTime::now(), read.clone()));
    read
}

#[derive(Clone)]
pub struct EngineResidents {
    pub engine: wire::MachineEngine,
    pub models: Vec<darkmux_types::LoadedModel>,
    /// `None` when `models` is the engine's answer; otherwise why the list is unknown.
    pub unknown: Option<String>,
    /// Why: #3450.
    pub servers: Vec<wire::EngineServer>,
}

impl EngineResidents {
    /// Never said to be an engine that does not report, so readers say it could not be asked. Why: #316.
    fn panicked() -> Self {
        EngineResidents {
            engine: wire::MachineEngine {
                name: darkmux_types::config_access::default_engine(),
                reports_residency: true,
                usable: true,
            },
            models: Vec::new(),
            unknown: Some("the engine read failed".to_string()),
            servers: Vec::new(),
        }
    }
}

/// The one read behind both routes and `machine status`, so no reader decides `lms_unreachable` again. Why: #316.
pub fn local_engine_residents() -> EngineResidents {
    let engine = engine::local();
    let view = wire::MachineEngine {
        name: engine.name(),
        reports_residency: matches!(engine.capabilities().residency, engine::Residency::Reported),
        usable: engine.usable(),
    };
    let servers = darkmux_profiles::engine::server::listed(&darkmux_profiles::engine::server::Dirs::under_home());
    match engine.loaded() {
        Ok(models) => EngineResidents { engine: view, models, unknown: None, servers },
        Err(e) => EngineResidents { engine: view, models: Vec::new(), unknown: Some(format!("{e:#}")), servers },
    }
}

/// Recorded in the payload (`cache_ttl_ms`); 10s, since each gather spawns `lms ps`. Why: #1286, #3428.
const MACHINE_RESOURCES_CACHE_TTL: Duration = Duration::from_secs(10);
/// `SystemTime`, not `Instant`: this payload has no `age_ms`, so a pre-sleep body would be silently stale. Why: #2479.
/// Keyed by the engine setting and the `lms` binary. Why: #3428.
#[allow(clippy::type_complexity)]
static MACHINE_RESOURCES_CACHE: std::sync::Mutex<Option<(String, std::time::SystemTime, darkmux_profiles::model_ledger::ModelLedger)>> =
    std::sync::Mutex::new(None);

fn machine_resources_key() -> String {
    format!(
        "{}\0{}",
        darkmux_types::config_access::default_engine(),
        darkmux_types::config_access::lms_bin()
    )
}

/// A poll burst costs one gather. Why: #1286.
fn machine_resources_gather_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// The std mutex is held only for the clone, never across an `.await`.
fn machine_resources_cached_fresh() -> Option<darkmux_profiles::model_ledger::ModelLedger> {
    let key = machine_resources_key();
    let guard = MACHINE_RESOURCES_CACHE.lock().ok()?;
    let (k, at, v) = guard.as_ref()?;
    (*k == key && wall_clock_cache_is_fresh(*at, std::time::SystemTime::now(), MACHINE_RESOURCES_CACHE_TTL)).then(|| v.clone())
}

/// The `load` block is read after the cache and never cached: it is cheap, so always fresh. Why: #2107, #2108.
fn machine_resources_body(ledger: darkmux_profiles::model_ledger::ModelLedger) -> wire::MachineResourcesResponse {
    wire::MachineResourcesResponse {
        ledger,
        // Recorded cadence knob (#1286 observer constraint 4).
        cache_ttl_ms: MACHINE_RESOURCES_CACHE_TTL.as_millis() as u64,
        load: host_sampler::ring().snapshot(),
    }
}

async fn machine_resources_handler(
) -> Result<axum::Json<wire::MachineResourcesResponse>, (StatusCode, &'static str)> {
    if let Some(ledger) = machine_resources_cached_fresh() {
        return Ok(axum::Json(machine_resources_body(ledger)));
    }
    // Re-check under the lock, so a waiter takes the in-flight gather's result. Why: #1286.
    let _permit = machine_resources_gather_lock().lock().await;
    if let Some(ledger) = machine_resources_cached_fresh() {
        return Ok(axum::Json(machine_resources_body(ledger)));
    }
    let key = machine_resources_key();
    let ledger = tokio::task::spawn_blocking(|| darkmux_profiles::engine::local().ledger())
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "darkmux serve: memory-ledger gather panicked\n"))?;
    if let Ok(mut guard) = MACHINE_RESOURCES_CACHE.lock() {
        *guard = Some((key, std::time::SystemTime::now(), ledger.clone()));
    }
    Ok(axum::Json(machine_resources_body(ledger)))
}

/// Best-effort: a failed probe is `null`, never a 500, which `machine list --deep` relies on. Why: #275.
async fn machine_specs_handler() -> axum::Json<wire::MachineSpecsResponse> {
    let specs = tokio::task::spawn_blocking(gather_served_specs)
        .await
        .unwrap_or_else(|_| degraded_specs());
    axum::Json(specs)
}

fn degraded_specs() -> wire::MachineSpecsResponse {
    wire::MachineSpecsResponse {
        darkmux_version: env!("CARGO_PKG_VERSION").to_string(),
        flow_schema_version: darkmux_flow::FLOW_SCHEMA_VERSION.to_string(),
        machine_id: darkmux_flow::resolve_machine_id(),
        machine_uid: None,
        os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        ram_total_bytes: None,
        ram_free_for_ai_bytes: None,
        cpu_brand: None,
        loaded_models: Vec::new(),
        engine_servers: Vec::new(),
        lms_unreachable: true,
        engine: Some(EngineResidents::panicked().engine),
        utility_model: None,
        hub_configured: false,
        generated_at_ms: current_millis(),
    }
}

#[cfg(test)]
pub(crate) fn gather_specs() -> wire::MachineSpecsResponse {
    gather_specs_from(ResidentsRead::now())
}

pub(crate) fn gather_served_specs() -> wire::MachineSpecsResponse {
    gather_specs_from(served_engine_residents())
}

pub(crate) fn gather_specs_from(read: ResidentsRead) -> wire::MachineSpecsResponse {
    let ResidentsRead { residents, ram_free_for_ai_bytes: ram_free, read_at_ms } = read;
    let lms_unreachable = residents.unknown.is_some();
    let (engine, loaded_models, engine_servers) = (residents.engine, residents.models, residents.servers);
    let ram_total = darkmux_hardware::ram_installed_bytes();
    let cpu_brand = darkmux_hardware::cpu_brand().map(str::to_string);
    let machine_id = darkmux_flow::resolve_machine_id();
    // The hardware identity beside the renameable name, so the local machine recognizes itself. Why: #2814.
    // Best-effort and macOS-only: `null` elsewhere, and consumers keep the name path.
    let machine_uid = darkmux_hardware::machine_uid();
    // Only whether a hub is configured reaches the wire, never its URL. Why: #3072.
    let hub_configured = darkmux_flow::redis_url().is_some();

    // Observed state, not a hardcoded "resident"; the id matches namespaced or bare. Why: #1008, #2915.
    let utility_model = local_utility_model(&loaded_models);

    wire::MachineSpecsResponse {
        darkmux_version: env!("CARGO_PKG_VERSION").to_string(),
        flow_schema_version: darkmux_flow::FLOW_SCHEMA_VERSION.to_string(),
        machine_id,
        machine_uid: machine_uid.map(str::to_string),
        os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        ram_total_bytes: ram_total,
        ram_free_for_ai_bytes: ram_free,
        cpu_brand,
        loaded_models,
        engine_servers,
        lms_unreachable,
        engine: Some(engine),
        utility_model,
        hub_configured,
        generated_at_ms: read_at_ms,
    }
}

pub fn local_utility_model(loaded_models: &[darkmux_types::LoadedModel]) -> Option<wire::UtilityModel> {
    let lr = darkmux_profiles::profiles::load_registry(None).ok()?;
    let id = lr.registry.utility_model_id()?;
    Some(utility_model(id, lr.registry.utility_model_n_ctx(), loaded_models))
}

fn utility_model(id: &str, n_ctx: Option<u32>, loaded_models: &[darkmux_types::LoadedModel]) -> wire::UtilityModel {
    let loaded = loaded_models.iter().any(|m| m.identifier == id || m.model == id);
    wire::UtilityModel { id: id.to_string(), loaded, n_ctx }
}

/// Fleet-wide from Redis when reachable, else this machine's file; tail-from-now, no replay. Why: #270.
async fn flow_stream_handler(
    State(state): State<AppState>,
    Path(date_raw): Path<String>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: axum::http::HeaderMap,
) -> Result<Sse<futures::stream::BoxStream<'static, Result<Event, std::convert::Infallible>>>, (StatusCode, &'static str)> {
    let Some(date) = is_valid_date(&date_raw) else {
        return Err((StatusCode::BAD_REQUEST, "bad date format"));
    };
    let date_owned = date.to_string();
    // A reader that is neither this machine nor a token holder gets each event
    // line with host facts redacted (`redaction.rs`).
    let redaction: Option<Arc<redaction::Redaction>> =
        (!caller_is_local_or_holds_token(peer.map(|c| c.0), &headers)).then(|| Arc::new(redaction::Redaction::derive()));

    // Why: #925.
    let prev = state.sse_open.fetch_add(1, Ordering::SeqCst);
    if prev >= MAX_CONCURRENT_SSE {
        state.sse_open.fetch_sub(1, Ordering::SeqCst);
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "too many concurrent streams",
        ));
    }
    let slot = SseSlot(Arc::clone(&state.sse_open));

    // Probed once: a misconfigured URL degrades to the file tail, never a 500.
    let redis_url = darkmux_flow::redis_url();
    let redis_reachable = if let Some(url) = &redis_url {
        let probe_url = url.clone();
        tokio::task::spawn_blocking(move || {
            // Bounded by REDIS_CONNECT_TIMEOUT (#278) — Studio-offline
            // scenarios must not wedge the SSE-handler probe.
            redis::Client::open(probe_url.expose_for_probe())
                .ok()
                .and_then(|c| {
                    c.get_connection_with_timeout(darkmux_flow::REDIS_CONNECT_TIMEOUT)
                        .ok()
                })
                .is_some()
        })
        .await
        .unwrap_or(false)
    } else {
        false
    };

    use futures::stream::StreamExt;
    // Both sources yield flow-record lines; the one `redacted_events` below is
    // where a remote reader's lines are filtered, whichever source they came from.
    let lines: futures::stream::BoxStream<'static, String> = if redis_reachable {
        let url = redis_url.expect("redis_reachable implies url");
        // (#875, #2101) Both hub streams: work records and the machine
        // samples ride separate streams, and the live view needs both.
        let stream_names = vec![
            darkmux_types::config_access::redis_stream(),
            darkmux_types::config_access::redis_telemetry_stream(),
        ];
        // The URL is used only to open a client, never logged. Why: #661.
        let hub = redis_tail_lines(url.expose_for_probe().to_string(), stream_names, date_owned.clone());
        // What the hub never carries comes from this file, the hub's own records from the hub alone, so none arrives twice. Why: #3294.
        hub_then_local(Box::pin(hub), Box::pin(local_only_lines(&state.flows_dir, &date_owned).await))
    } else {
        if redis_url.is_some() {
            eprintln!(
                "darkmux serve: GET /flow/{date_owned}/stream Redis probe failed; \
                 falling back to file tail"
            );
        }
        let path = state.flows_dir.join(format!("{date_owned}.jsonl"));
        let start_offset = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
        Box::pin(tail_lines(path, start_offset))
    };
    let event_stream = redacted_events(lines, redaction.clone());

    // Named `live` events, so an older viewer ignores them and needs no second stream. Why: #2928.
    let event_stream = records_then_live(event_stream, live_hub::live_events(redaction));

    // Why: #925.
    let guarded = stream::unfold((event_stream, slot), |(mut s, slot)| async move {
        s.next().await.map(|item| (item, (s, slot)))
    });
    Ok(Sse::new(guarded.boxed()).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

type SseEvents = futures::stream::BoxStream<'static, Result<Event, std::convert::Infallible>>;

/// Ends when the records end, so the browser reconnects instead of showing a finished run as running. Why: #3122.
fn records_then_live(records: SseEvents, live: SseEvents) -> SseEvents {
    ending_with_first(records, live)
}

/// Why: #3122.
fn hub_then_local(
    hub: futures::stream::BoxStream<'static, String>,
    local: futures::stream::BoxStream<'static, String>,
) -> futures::stream::BoxStream<'static, String> {
    ending_with_first(hub, local)
}

fn ending_with_first<T: Send + 'static>(
    first: futures::stream::BoxStream<'static, T>,
    second: futures::stream::BoxStream<'static, T>,
) -> futures::stream::BoxStream<'static, T> {
    use futures::stream::StreamExt;
    // `first` arrives as `Some`, then one `None` marks its end; `second` is
    // always `Some`. The merged stream stops at that `None`.
    let first = first.map(Some).chain(futures::stream::once(async { None }));
    Box::pin(futures::stream::select(first, second.map(Some)).take_while(|e| std::future::ready(e.is_some())).filter_map(std::future::ready))
}

/// A missing day is an empty list, not a 404; `meta.sources.fleet` says where records came from. Why: #270, #3035.
async fn flow_handler(
    State(state): State<AppState>,
    Path(segment): Path<String>,
    Query(params): Query<FlowQuery>,
) -> impl IntoResponse {
    let Some(date) = is_valid_date(&segment) else {
        return (StatusCode::BAD_REQUEST, "bad date format").into_response();
    };
    let scan_start = std::time::Instant::now();
    let DayRead { mut records, fleet_state, cut } =
        aggregate_flow_records_for_date(date, &state.flows_dir).await;
    let records_scanned = records.len();
    let truncated = cut.local || cut.fleet;
    // Flow ts are uniform second-precision UTC, so a lexical `>=` is chronological. Why: #1173.
    if let Some(since) = params.since.as_deref().filter(|s| !s.is_empty()) {
        records.retain(|r| match r.get("ts").and_then(|v| v.as_str()) {
            Some(ts) => ts >= since,
            None => true,
        });
    }
    // Why: #3035.
    axum::Json(wire::FlowRecordsResponse {
        count: records.len(),
        records,
        truncated,
        generated_at_ms: current_millis(),
        meta: wire::RecordsMeta {
            coverage: source_state::coverage_meta(&fleet_state),
            scan_ms: scan_start.elapsed().as_millis() as u64,
            days_scanned: 1,
            records_scanned,
            cut: Some(cut),
        },
    })
    .into_response()
}

#[derive(serde::Deserialize)]
struct FlowQuery {
    #[serde(default)]
    since: Option<String>,
}

/// Disk-backed, unlike the live view's Redis window. Why: #691.
async fn flow_days_handler(State(state): State<AppState>) -> axum::Json<wire::FlowDaysResponse> {
    let dir = state.flows_dir.clone();
    let days = tokio::task::spawn_blocking(move || scan_flow_days(&dir))
        .await
        .unwrap_or_default();
    axum::Json(wire::FlowDaysResponse { days, generated_at_ms: current_millis() })
}

fn scan_flow_days(flows_dir: &std::path::Path) -> Vec<wire::FlowDay> {
    let mut days: Vec<wire::FlowDay> = day_index::DAY_INDEX
        .days(flows_dir)
        .into_iter()
        .map(|d| wire::FlowDay {
            date: d.date,
            records: d.summary.records,
            missions: d.summary.missions.iter().cloned().collect(),
            dispatches: d.summary.dispatches.len(),
        })
        .collect();
    days.reverse();
    days
}

// Disk-backed across day files, so a mission spanning midnight is one view. Why: #691.

/// Tied to `MAX_FLOW_FILE_RECORDS`, so the two caps cannot drift.
const MAX_CATALOG_RECORDS: usize = MAX_FLOW_FILE_RECORDS;

/// Filter values, never paths, but bounded so no control bytes reach a response.
fn is_valid_catalog_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

fn flow_day_files(flows_dir: &std::path::Path) -> Vec<(String, std::path::PathBuf)> {
    let Ok(entries) = std::fs::read_dir(flows_dir) else {
        return Vec::new();
    };
    let mut day_files: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Some(date) = name.strip_suffix(".jsonl") else {
            continue;
        };
        if is_valid_date(date).is_none() {
            continue;
        }
        day_files.push((date.to_string(), entry.path()));
    }
    day_files.sort_by(|a, b| a.0.cmp(&b.0));
    day_files
}

fn for_each_record_in_day_file(path: &std::path::Path, mut visit: impl FnMut(&serde_json::Value)) -> bool {
    use std::io::BufRead;
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { return false };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(v) = darkmux_flow::reader::parse_value(line) else {
            continue;
        };
        if v.get("_type").and_then(|t| t.as_str()) == Some("schema") {
            continue;
        }
        visit(&v);
    }
    true
}

/// Only the run's own days: scanning every file (108 files, 181 MB) pinned the daemon on a 5s poll. Why: #2436.
pub(crate) fn for_each_flow_record_in_day_range(
    flows_dir: &std::path::Path,
    from_day: &str,
    to_day: &str,
    mut visit: impl FnMut(&str, &serde_json::Value) -> std::ops::ControlFlow<()>,
) -> usize {
    use std::io::BufRead;
    let Ok(entries) = std::fs::read_dir(flows_dir) else {
        return 0;
    };
    let mut day_files: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Some(date) = name.strip_suffix(".jsonl") else {
            continue;
        };
        if is_valid_date(date).is_none() {
            continue;
        }
        if date < from_day || date > to_day {
            continue;
        }
        day_files.push((date.to_string(), entry.path()));
    }
    day_files.sort_by(|a, b| a.0.cmp(&b.0));
    let files_scanned = day_files.len();
    for (date, path) in day_files {
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some(v) = darkmux_flow::reader::parse_value(line) else {
                continue;
            };
            if v.get("_type").and_then(|t| t.as_str()) == Some("schema") {
                continue;
            }
            if visit(&date, &v).is_break() {
                return files_scanned;
            }
        }
    }
    files_scanned
}

async fn flow_missions_handler(State(state): State<AppState>) -> axum::Json<wire::FlowMissionsResponse> {
    let dir = state.flows_dir.clone();
    // Why: #1705.
    let (missions, fleet_state) = tokio::task::spawn_blocking(move || {
        let fleet = fleet_flow_records();
        (scan_flow_missions(&dir, &fleet.records), fleet.state)
    })
    .await
    .unwrap_or_else(|e| {
        // As in `/runs`: an empty catalog here would otherwise read as "this
        // fleet has never run a mission".
        eprintln!(
            "darkmux serve: GET /flow-missions aggregation task failed ({e}); serving no missions"
        );
        (
            Vec::new(),
            source_state::SourceState::Unavailable { detail: "the mission aggregation failed" },
        )
    });
    axum::Json(wire::FlowMissionsResponse {
        missions,
        generated_at_ms: current_millis(),
        meta: source_state::coverage_meta(&fleet_state),
    })
}

/// Why: #3428.
pub(crate) static MISSION_DAY_FILE_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Typed, with shared strings: a cut JSON value cost about 750 bytes a record. Why: #3428.
struct MissionMark {
    identity: RecordIdentity,
    mission_id: std::sync::Arc<str>,
    ts: Box<str>,
    dispatch: Option<Box<str>>,
    machine: Option<std::sync::Arc<str>>,
}

#[derive(Default)]
struct MarkStrings(std::collections::HashMap<String, std::sync::Arc<str>>);

impl MarkStrings {
    fn get(&mut self, s: &str) -> std::sync::Arc<str> {
        if let Some(shared) = self.0.get(s) {
            return shared.clone();
        }
        let shared: std::sync::Arc<str> = s.into();
        self.0.insert(s.to_string(), shared.clone());
        shared
    }
}

impl MissionMark {
    fn of(v: &serde_json::Value, identity: RecordIdentity, strings: &mut MarkStrings) -> Option<Self> {
        let mission_id = v.get("mission_id").and_then(|m| m.as_str()).filter(|m| !m.is_empty())?;
        let dispatch = (darkmux_flow::reader::action_of(v) == Some(darkmux_flow::FlowAction::DispatchStart))
            .then(|| darkmux_flow::reader::execution_id_of(v).map(|id| id.to_string().into_boxed_str()))
            .flatten();
        let machine = v.get("machine_id").and_then(|m| m.as_str()).filter(|m| !m.is_empty());
        Some(Self {
            identity,
            mission_id: strings.get(mission_id),
            ts: v.get("ts").and_then(|t| t.as_str()).unwrap_or("").into(),
            dispatch,
            machine: machine.map(|m| strings.get(m)),
        })
    }
}

/// Kept per file while unchanged, so a scan re-reads only today's; a partial read is never kept. Why: #3428.
fn day_mission_records(path: &std::path::Path) -> std::sync::Arc<Vec<MissionMark>> {
    type Marks = std::sync::Arc<Vec<MissionMark>>;
    type Cache = std::collections::HashMap<std::path::PathBuf, (u64, Option<std::time::SystemTime>, Marks)>;
    static CACHE: std::sync::Mutex<Option<Cache>> = std::sync::Mutex::new(None);
    let stamp = std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()));
    if let Some((len, modified)) = stamp {
        let cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((l, m, marks)) = cache.as_ref().and_then(|c| c.get(path)) {
            if (*l, *m) == (len, modified) {
                return marks.clone();
            }
        }
    }
    MISSION_DAY_FILE_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut marks = Vec::new();
    let mut strings = MarkStrings::default();
    let whole = for_each_record_in_day_file(path, |v| {
        marks.extend(MissionMark::of(v, RecordIdentity::of(v), &mut strings));
    });
    let marks: Marks = std::sync::Arc::new(marks);
    // Stamped as read before the read, so a write during it reads again next time.
    if let (true, Some((len, modified))) = (whole, stamp) {
        let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        cache.get_or_insert_with(Cache::new).insert(path.to_path_buf(), (len, modified, marks.clone()));
    }
    marks
}

/// Fleet first, and its records win the de-dup: this machine's records land in both sinks. Why: #1705.
fn scan_flow_missions(
    flows_dir: &std::path::Path,
    fleet: impl Into<FleetRecords>,
) -> Vec<wire::FlowMissionSummary> {
    use std::collections::{BTreeSet, HashMap};
    let fleet: FleetRecords = fleet.into();
    struct Agg {
        records: u64,
        dispatches: BTreeSet<String>,
        machines: BTreeSet<String>,
        first_ts: String,
        last_ts: String,
        first_date: String,
        last_date: String,
    }
    let mut by_mission: HashMap<String, Agg> = HashMap::new();

    // The per-record fold, shared by both sources so they cannot drift.
    let fold = |by_mission: &mut HashMap<String, Agg>, date: &str, mark: &MissionMark| {
        let ts = &*mark.ts;
        let e = by_mission.entry(mark.mission_id.to_string()).or_insert_with(|| Agg {
            records: 0,
            dispatches: BTreeSet::new(),
            machines: BTreeSet::new(),
            first_ts: ts.to_string(),
            last_ts: ts.to_string(),
            first_date: date.to_string(),
            last_date: date.to_string(),
        });
        e.records += 1;
        if !ts.is_empty() {
            if e.first_ts.is_empty() || ts < e.first_ts.as_str() {
                e.first_ts = ts.to_string();
            }
            if ts > e.last_ts.as_str() {
                e.last_ts = ts.to_string();
            }
        }
        if e.first_date.is_empty() || date < e.first_date.as_str() {
            e.first_date = date.to_string();
        }
        if date > e.last_date.as_str() {
            e.last_date = date.to_string();
        }
        e.dispatches.extend(mark.dispatch.as_deref().map(str::to_string));
        e.machines.extend(mark.machine.as_deref().map(str::to_string));
    };

    let mut fleet_seen: std::collections::HashSet<RecordIdentity> =
        std::collections::HashSet::with_capacity(fleet.len());
    let mut fleet_strings = MarkStrings::default();
    for r in fleet.iter() {
        let v = r.value();
        // A fleet record carries no day-file to name it, so its date comes
        // from its own `ts` (`YYYY-MM-DD` prefix of an ISO-8601 UTC stamp).
        let date = v
            .get("ts")
            .and_then(|t| t.as_str())
            .map(|t| t.chars().take(10).collect::<String>())
            .unwrap_or_default();
        fleet_seen.insert(r.identity());
        if let Some(mark) = MissionMark::of(v, r.identity(), &mut fleet_strings) {
            fold(&mut by_mission, &date, &mark);
        }
    }
    // Skips what the fleet already supplied; only a changed day file is re-read. Why: #1705, #3428.
    for (date, path) in flow_day_files(flows_dir) {
        day_mission_records(&path)
            .iter()
            .filter(|mark| !fleet_seen.contains(&mark.identity))
            .for_each(|mark| fold(&mut by_mission, &date, mark));
    }

    let mut out: Vec<wire::FlowMissionSummary> = by_mission
        .into_iter()
        .map(|(mid, a)| wire::FlowMissionSummary {
            mission_id: mid,
            records: a.records,
            dispatches: a.dispatches.len(),
            machines: a.machines.into_iter().collect(),
            first_ts: a.first_ts,
            last_ts: a.last_ts,
            first_date: a.first_date,
            last_date: a.last_date,
        })
        .collect();
    out.sort_by(|a, b| b.last_ts.cmp(&a.last_ts));
    out
}

async fn flow_mission_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    catalog_records_response(state, RecordKey::Mission, id).await
}

async fn flow_dispatch_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    catalog_records_response(state, RecordKey::Dispatch, id).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordKey {
    Mission,
    Dispatch,
}

impl RecordKey {
    /// Only a dispatch replay joins host samples. Why: #2101.
    fn fleet_scope(self) -> FleetScope {
        match self {
            RecordKey::Mission => FleetScope::Work,
            RecordKey::Dispatch => FleetScope::WithSamples,
        }
    }

    fn field(self) -> &'static str {
        match self {
            RecordKey::Mission => "mission_id",
            RecordKey::Dispatch => "session_id",
        }
    }
}

async fn catalog_records_response(
    state: AppState,
    key: RecordKey,
    id: String,
) -> axum::response::Response {
    if !is_valid_catalog_id(&id) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            "invalid id (alphanumeric + -_.: , <=128 chars)",
        )
            .into_response();
    }
    let dir = state.flows_dir.clone();
    let (records, truncated, fleet_state, scan_ms, days_scanned, records_scanned) =
        tokio::task::spawn_blocking(move || {
            // Scan cost is stamped in `meta`, so "cheap" is a claim the response proves.
            let scan_start = std::time::Instant::now();
            // The fleet half too, or a listed peer mission replays as zero records. Why: #1705, #1707.
            let fleet = fleet_flow_records_in(key.fleet_scope());
            let (mut records, truncated, mut records_scanned) =
                collect_records_by_field(&dir, &fleet.records, key.field(), &id);
            // Joins the machine-scoped host samples back in by time. Why: #2413.
            if key == RecordKey::Mission {
                mission_graph::stamp_session_steps(&mut records, &id);
            }
            let mut days_scanned = 0usize;
            if key == RecordKey::Dispatch {
                let join_stats =
                    join_host_samples_into_session_records(&dir, &fleet.records, &mut records, current_millis());
                days_scanned = join_stats.days_scanned;
                records_scanned += join_stats.records_scanned;
            }
            let scan_ms = scan_start.elapsed().as_millis() as u64;
            (records, truncated, fleet.state, scan_ms, days_scanned, records_scanned)
        })
        .await
        .unwrap_or_else(|e| {
            // The replay of a PEER's mission lives entirely in the fleet half, so
            // a degraded read here empties the exact view the operator opened.
            eprintln!("darkmux serve: catalog record collection failed ({e}); serving no records");
            (
                Vec::new(),
                false,
                source_state::SourceState::Unavailable { detail: "the record collection failed" },
                0,
                0,
                0,
            )
        });
    axum::Json(wire::FlowRecordsResponse {
        count: records.len(),
        records,
        truncated,
        generated_at_ms: current_millis(),
        meta: wire::RecordsMeta {
            coverage: source_state::coverage_meta(&fleet_state),
            scan_ms,
            days_scanned,
            records_scanned,
            cut: None,
        },
    })
    .into_response()
}

fn collect_records_by_field(
    flows_dir: &std::path::Path,
    fleet: impl Into<FleetRecords>,
    field: &str,
    id: &str,
) -> (Vec<serde_json::Value>, bool, usize) {
    let fleet: FleetRecords = fleet.into();
    let mut records: Vec<serde_json::Value> = Vec::new();
    let mut truncated = false;
    let mut records_scanned = 0usize;
    let mut fleet_seen: std::collections::HashSet<RecordIdentity> = std::collections::HashSet::new();
    for r in fleet.iter() {
        // `field` is a top-level id, held in the compact form; the route
        // serves the whole record (#3217).
        if r.value().get(field).and_then(|f| f.as_str()) != Some(id) {
            continue;
        }
        if records.len() >= MAX_CATALOG_RECORDS {
            truncated = true;
            break;
        }
        fleet_seen.insert(r.identity());
        records.push(r.full());
    }
    if !truncated {
        (truncated, records_scanned) = collect_local_records_by_field(flows_dir, field, id, &fleet_seen, &mut records);
    }
    // Two chronological sources interleave when concatenated, so the merged list is sorted.
    records.sort_by(|a, b| {
        let ts = |r: &serde_json::Value| {
            r.get("ts").and_then(|t| t.as_str()).unwrap_or_default().to_string()
        };
        ts(a).cmp(&ts(b))
    });
    (records, truncated, records_scanned)
}

fn collect_local_records_by_field(
    flows_dir: &std::path::Path,
    field: &str,
    id: &str,
    fleet_seen: &std::collections::HashSet<RecordIdentity>,
    records: &mut Vec<serde_json::Value>,
) -> (bool, usize) {
    let (mut truncated, mut scanned) = (false, 0usize);
    let days = day_index::DAY_INDEX.days(flows_dir).into_iter().filter(|d| d.summary.holds(field, id) != Some(false));
    for day in days {
        for_each_record_in_day_file(&day.path, |v| {
            scanned += 1;
            if truncated || v.get(field).and_then(|f| f.as_str()) != Some(id) {
                return;
            }
            if records.len() >= MAX_CATALOG_RECORDS {
                truncated = true;
            } else if fleet_seen.is_empty() || !fleet_seen.contains(&RecordIdentity::of(v)) {
                records.push(v.clone());
            }
        });
        if truncated {
            break;
        }
    }
    (truncated, scanned)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct HostSampleJoinStats {
    days_scanned: usize,
    records_scanned: usize,
}

/// Bounds the window to the session, never the samples: a concurrent dispatch's host activity is in it too. Why: #2413, #2647.
fn join_host_samples_into_session_records(
    flows_dir: &std::path::Path,
    fleet: impl Into<FleetRecords>,
    records: &mut Vec<serde_json::Value>,
    now_ms: u64,
) -> HostSampleJoinStats {
    use darkmux_flow::{Edge, FlowAction};
    let fleet: FleetRecords = fleet.into();
    let edge = |r: &serde_json::Value| darkmux_flow::reader::action_of(r).and_then(|a| a.bookend()).map(|b| b.edge);
    let is_start = |r: &serde_json::Value| edge(r) == Some(Edge::Start);
    let is_terminal = |r: &serde_json::Value| {
        edge(r).is_some_and(Edge::is_terminal) || darkmux_flow::reader::action_of(r) == Some(FlowAction::SessionEnd)
    };
    // `machine_uid` from the dispatch-start record, as the client gates on, never the first that has one. Why: #2436.
    let Some(machine_uid) = records
        .iter()
        .find(|r| is_start(r))
        .and_then(|r| r.get("machine_uid").and_then(|m| m.as_str()))
        .or_else(|| records.iter().find_map(|r| r.get("machine_uid").and_then(|m| m.as_str())))
        .map(str::to_string)
    else {
        return HostSampleJoinStats::default();
    };
    let ts_ms = |r: &serde_json::Value| -> Option<u64> {
        r.get("ts").and_then(|t| t.as_str()).and_then(runs::parse_flow_ts).map(|secs| secs.saturating_mul(1000))
    };
    let Some(start_ms) = records.iter().filter(|r| is_start(r)).filter_map(ts_ms).min() else {
        return HostSampleJoinStats::default();
    };
    // An open run's window ends at its last record plus the stale allowance; a run already stale gets none. Why: #2413, #2436.
    let end_ms = match records.iter().filter(|r| is_terminal(r)).filter_map(ts_ms).max() {
        Some(t) => t,
        None => {
            let last_own_ts = records.iter().filter_map(ts_ms).max().unwrap_or(start_ms);
            if now_ms.saturating_sub(last_own_ts) > runs::stale_after_ms() {
                last_own_ts
            } else {
                last_own_ts.saturating_add(runs::stale_after_ms())
            }
        }
    };
    let mut joined: Vec<serde_json::Value> = Vec::new();
    let mut seen: std::collections::HashSet<RecordIdentity> = std::collections::HashSet::new();
    let mut records_scanned = fleet.len();
    for r in fleet.iter() {
        // The sample's action, machine and `ts` are top-level, held in the
        // compact form; the join serves the whole sample (#3217).
        if runs::is_host_sample_in_window(r.value(), &machine_uid, start_ms, end_ms) {
            seen.insert(r.identity());
            joined.push(r.full());
        }
    }
    // Only the run's own days: scanning every file (108 files, 181 MB) pinned the daemon on a 5s poll. Why: #2436.
    let from_day = runs::day_string_from_epoch_ms(start_ms);
    let to_day = runs::day_string_from_epoch_ms(end_ms);
    let days_scanned = for_each_flow_record_in_day_range(flows_dir, &from_day, &to_day, |_date, v| {
        records_scanned += 1;
        if runs::is_host_sample_in_window(v, &machine_uid, start_ms, end_ms) && !seen.contains(&RecordIdentity::of(v)) {
            joined.push(v.clone());
        }
        std::ops::ControlFlow::Continue(())
    });
    if joined.is_empty() {
        return HostSampleJoinStats { days_scanned, records_scanned };
    }
    records.extend(joined);
    records.sort_by(|a, b| {
        let ts = |r: &serde_json::Value| r.get("ts").and_then(|t| t.as_str()).unwrap_or_default().to_string();
        ts(a).cmp(&ts(b))
    });
    HostSampleJoinStats { days_scanned, records_scanned }
}

struct SourceRead {
    records: Vec<serde_json::Value>,
    cut: bool,
}

struct DayRead {
    records: Vec<serde_json::Value>,
    fleet_state: source_state::SourceState,
    cut: wire::CutSources,
}

async fn aggregate_flow_records_for_date(
    date: &str,
    flows_dir: &std::path::Path,
) -> DayRead {
    // env(DARKMUX_REDIS_URL) > config-assembled (#661 Slice 5).
    if darkmux_flow::redis_url().is_none() {
        let local = read_flow_records_from_file(date, flows_dir).await;
        return DayRead {
            records: local.records,
            fleet_state: source_state::SourceState::Off,
            cut: wire::CutSources { local: local.cut, fleet: false },
        };
    }

    // Local-first, Redis concurrent and bounded: a degraded Redis degrades the view to local-only. Why: #1570.
    // The hub half comes from the shared fleet window; a failed refresh serves it stale. Why: #3431.
    let date_owned = date.to_string();
    let window_task = tokio::task::spawn_blocking(move || {
        hub_day(&date_owned, fleet_flow_records_in, || {
            let url = darkmux_flow::redis_url().ok_or_else(|| anyhow::anyhow!("no hub configured"))?;
            read_flow_records_from_redis(url.expose_for_probe(), Some(&date_owned), FleetScope::WithSamples)
        })
    });
    let (window, local_records) = tokio::join!(window_task, read_flow_records_from_file(date, flows_dir));

    match window {
        Ok((Some(day), state)) => DayRead {
            records: union_flow_records(day.records, local_records.records),
            fleet_state: state,
            cut: wire::CutSources { local: local_records.cut, fleet: day.cut },
        },
        Ok((None, state)) => DayRead {
            records: local_records.records,
            fleet_state: state,
            cut: wire::CutSources { local: local_records.cut, fleet: false },
        },
        Err(e) => {
            eprintln!(
                "darkmux serve: GET /flow/{date} blocking task join error ({e}); \
                 serving local file only"
            );
            DayRead {
                records: local_records.records,
                fleet_state: source_state::SourceState::Unavailable { detail: FLEET_READ_ERROR_DETAIL },
                cut: wire::CutSources { local: local_records.cut, fleet: false },
            }
        }
    }
}

/// Read from the hub directly when the window has nothing, so two requests on a cold window both get records. Why: #3431.
fn hub_day(
    date: &str,
    window: impl Fn(FleetScope) -> FleetRead,
    direct: impl FnOnce() -> anyhow::Result<SourceRead>,
) -> (Option<SourceRead>, source_state::SourceState) {
    let fleet = window(FleetScope::WithSamples);
    match fleet.state {
        source_state::SourceState::Off => (None, fleet.state),
        source_state::SourceState::Unavailable { .. } => match direct() {
            Ok(day) => (Some(day), source_state::SourceState::Ok),
            Err(e) => {
                eprintln!("darkmux serve: GET /flow/{date} Redis aggregation failed ({e}); serving local file only");
                (None, fleet.state)
            }
        },
        _ => {
            let work = window(FleetScope::Work);
            (Some(fleet_day_records(date, &fleet.records, &work.records)), fleet.state)
        }
    }
}

/// A union, not a replacement: Redis misses everything written during an outage. Why: #1570.
/// Sorted by `ts` here, since the route is its own contract; keyed like the viewer's `recKey`. Why: #2414.
fn union_flow_records(
    redis_records: Vec<serde_json::Value>,
    local_records: Vec<serde_json::Value>,
) -> Vec<serde_json::Value> {
    let seen: std::collections::HashSet<String> =
        redis_records.iter().map(flow_record_identity).collect();
    let mut out = redis_records;
    out.extend(local_records.into_iter().filter(|r| !seen.contains(&flow_record_identity(r))));
    out.sort_by(|a, b| {
        let ts = |r: &serde_json::Value| r.get("ts").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        ts(a).cmp(&ts(b))
    });
    out
}

pub(crate) use darkmux_flow::flow_record_identity;

/// A backward clock jump reports `u64::MAX`, never 0. Why: #2479.
fn wall_clock_age_ms_at(captured: std::time::SystemTime, now: std::time::SystemTime) -> u64 {
    now.duration_since(captured)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(u64::MAX)
}

/// A backward clock jump reads as not fresh. Why: #2479.
fn wall_clock_cache_is_fresh(
    captured: std::time::SystemTime,
    now: std::time::SystemTime,
    ttl: std::time::Duration,
) -> bool {
    now.duration_since(captured).map(|age| age < ttl).unwrap_or(false)
}

/// The state travels with the records, so a caller that drops it does so visibly. Why: #1665.
pub struct FleetRead {
    pub records: FleetRecords,
    pub state: source_state::SourceState,
}

/// `pub` with its state, so `run list` can tell an unreachable hub from a quiet fleet. Why: #1905.
/// Reads the daemon's snapshot first; any failure falls back to the live read. Why: #1914.
pub fn fleet_records_for_runs() -> FleetRead {
    if let Some(path) = std::env::var_os(FLEET_SNAPSHOT_ENV_VAR) {
        match read_fleet_snapshot_file(StdPath::new(&path)) {
            Some(read) => return read,
            None => {
                eprintln!(
                    "darkmux serve: {FLEET_SNAPSHOT_ENV_VAR} was set but the fleet snapshot \
                     could not be read — falling back to a live fleet read"
                );
            }
        }
    }
    fleet_flow_records()
}

/// Why: #1914.
pub(crate) const FLEET_SNAPSHOT_ENV_VAR: &str = "DARKMUX_FLEET_SNAPSHOT_FILE";

/// Never the real error, which can embed the URL; one literal so the snapshot can rebuild it. Why: #1914.
const FLEET_READ_ERROR_DETAIL: &str = "could not read the fleet stream from Redis";

/// `detail` is rebuilt from the shared literal; an older file shape falls back to a live read. Why: #1914, #3217.
#[derive(serde::Serialize)]
struct FleetSnapshotOut<'a> {
    kind: &'static str,
    age_ms: Option<u64>,
    compact_records: Vec<fleet_window::SnapshotRecordOut<'a>>,
}

#[derive(serde::Deserialize)]
struct FleetSnapshotFile {
    kind: String,
    age_ms: Option<u64>,
    compact_records: Vec<fleet_window::SnapshotRecordIn>,
}

impl<'a> FleetSnapshotOut<'a> {
    fn from_fleet_read(read: &'a FleetRead) -> Self {
        let (kind, age_ms) = match &read.state {
            source_state::SourceState::Ok => ("ok", None),
            source_state::SourceState::Stale { age_ms, .. } => ("stale", Some(*age_ms)),
            source_state::SourceState::Unavailable { .. } => ("unavailable", None),
            source_state::SourceState::Off => ("off", None),
        };
        FleetSnapshotOut { kind, age_ms, compact_records: read.records.to_snapshot() }
    }
}

impl FleetSnapshotFile {
    /// An unknown `kind` falls back to a live read, never the wrong state. Why: #1914.
    fn into_fleet_read(self) -> Option<FleetRead> {
        let state = match self.kind.as_str() {
            "ok" => source_state::SourceState::Ok,
            "stale" => source_state::SourceState::Stale {
                age_ms: self.age_ms.unwrap_or(0),
                detail: FLEET_READ_ERROR_DETAIL,
            },
            "unavailable" => {
                source_state::SourceState::Unavailable { detail: FLEET_READ_ERROR_DETAIL }
            }
            "off" => source_state::SourceState::Off,
            _ => return None,
        };
        Some(FleetRead { records: FleetRecords::from_snapshot(self.compact_records)?, state })
    }
}

/// Owner-only, and kept alive by the caller while the child runs: it holds real flow data. Why: #1914.
pub(crate) fn write_fleet_snapshot_file(read: &FleetRead) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let mut file = tempfile::Builder::new().prefix("darkmux-fleet-snapshot-").tempfile()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    {
        let mut out = std::io::BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut out, &FleetSnapshotOut::from_fleet_read(read))?;
        out.flush()?;
    }
    Ok(file)
}

fn read_fleet_snapshot_file(path: &StdPath) -> Option<FleetRead> {
    let bytes = std::fs::read(path).ok()?;
    let snapshot: FleetSnapshotFile = serde_json::from_slice(&bytes).ok()?;
    snapshot.into_fleet_read()
}

/// Empty, never an error, when Redis is down: a degraded fleet view degrades to local-only. Why: #1705, #3217.
pub(crate) fn fleet_flow_records() -> FleetRead {
    fleet_flow_records_in(FleetScope::Work)
}

/// Wall clock, not `Instant`: a window read before a lid-close must not serve as fresh on wake. Why: #1705, #2479.
fn fleet_flow_records_in(scope: FleetScope) -> FleetRead {
    static FLEET_CACHES: std::sync::OnceLock<FleetCaches> = std::sync::OnceLock::new();
    read_fleet_cached(FLEET_CACHES.get_or_init(FleetCaches::default), scope, std::time::SystemTime::now(), darkmux_flow::redis_url)
}

/// Bounds the setup replies too: a hub that accepted and never answered held a connect for good. Why: #3217.
/// Never interpolates `url` into the error: it can carry a password. Why: #661.
fn bounded_redis_connection(url: &str, what: &str) -> anyhow::Result<redis::Connection> {
    use anyhow::Context;
    let client = redis::Client::open(url).with_context(|| format!("opening Redis client for {what}"))?;
    // Bounded by REDIS_CONNECT_TIMEOUT (#278), the setup included: twice it,
    // wall clock.
    let conn = darkmux_flow::open_redis_connection_bounded(&client, darkmux_flow::REDIS_CONNECT_TIMEOUT)
        .with_context(|| format!("connecting to Redis for {what}"))?;
    // (#1570) The connect above is bounded; the reads after it were not.
    // This is the exact read that took 30s and 408'd the viewer.
    bound_redis_response(&conn);
    Ok(conn)
}

/// Without the response deadline a silent peer hangs past every local fallback. Why: #1570.
/// Best-effort: an unsupported deadline must not fail a working read.
fn bound_redis_response(conn: &redis::Connection) {
    let _ = conn.set_read_timeout(Some(darkmux_flow::REDIS_RESPONSE_TIMEOUT));
    let _ = conn.set_write_timeout(Some(darkmux_flow::REDIS_RESPONSE_TIMEOUT));
}

/// Read only when the fleet window has nothing; also the reference the window's tests hold it to. Why: #3431.
fn read_flow_records_from_redis(
    url: &str,
    date: Option<&str>,
    scope: FleetScope,
) -> Result<SourceRead, anyhow::Error> {
    use anyhow::Context;
    // `None` reads the whole capped stream, for the fleet-wide routes. Why: #1705.
    let date_label = date.unwrap_or("all");
    // Never interpolate `url` into a log or error: it may carry a password. Why: #661.
    let mut conn = bounded_redis_connection(url, &format!("/flow aggregation (date {date_label})"))?;
    let stream = darkmux_types::config_access::redis_stream(); // (#875)
    let telemetry_stream = darkmux_types::config_access::redis_telemetry_stream(); // (#2101)
    // Newest-first, so a cap cuts the oldest; both hub streams, so samples never evict work records. Why: #809, #2101.
    // Bookends can still fall below `COUNT` here (no server-side filter), unlike the file path. Why: #2409.
    let xrevrange = |stream: &str| {
        let mut cmd = redis::cmd("XREVRANGE");
        cmd.arg(stream).arg("+").arg("-").arg("COUNT")
            .arg(MAX_FLOW_FILE_RECORDS);
        cmd
    };
    let mut pipe = redis::pipe();
    pipe.add_command(xrevrange(&stream));
    if scope == FleetScope::WithSamples {
        pipe.add_command(xrevrange(&telemetry_stream));
    }
    let mut replies: Vec<redis::Value> = pipe
        .query(&mut conn)
        .with_context(|| format!("XREVRANGE on {stream} and {telemetry_stream}"))?;
    let raw_telemetry = (replies.len() > 1).then(|| replies.remove(1));
    let raw = replies.remove(0);
    let work = records_from_xrevrange(raw, date, darkmux_types::config_access::redis_maxlen())?;
    let telemetry_records = match raw_telemetry {
        Some(raw) => records_from_xrevrange(raw, date, darkmux_types::config_access::redis_telemetry_maxlen())?.records,
        None => Vec::new(),
    };
    // `cut` is the work stream's alone: the telemetry stream is a live-state
    // window by design, so its trimming never means a day's work is missing.
    Ok(SourceRead { records: merge_by_hub_id(work.records, telemetry_records), cut: work.cut })
}

fn hub_id_key(record: &serde_json::Value) -> Option<(u64, u64)> {
    let (ms, seq) = record.get("hub_id")?.as_str()?.split_once('-')?;
    Some((ms.parse().ok()?, seq.parse().ok()?))
}

/// Hub ids order records across both streams even where the writers' clocks disagree.
fn merge_by_hub_id(a: Vec<serde_json::Value>, b: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
    while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
        let take_a = hub_id_key(x) <= hub_id_key(y);
        out.extend(if take_a { a.next() } else { b.next() });
    }
    out.extend(a);
    out.extend(b);
    out
}

fn read_cuts_day(len: usize, oldest_ms: Option<u64>, date: &str, maxlen: usize) -> bool {
    let bound = if maxlen == 0 { MAX_FLOW_FILE_RECORDS } else { maxlen.min(MAX_FLOW_FILE_RECORDS) };
    len >= bound && day_start_ms(date).is_some_and(|start| oldest_ms.is_some_and(|oldest| oldest >= start))
}

/// From the fleet window, not a whole-window hub read per request (about 20 MB). Why: #3431.
fn fleet_day_records(date: &str, fleet: &FleetRecords, work: &FleetRecords) -> SourceRead {
    let records = fleet
        .iter()
        .filter(|r| r.value().get("ts").and_then(|t| t.as_str()).is_some_and(|ts| ts.starts_with(date)))
        .map(fleet_window::FleetRecord::full)
        .collect();
    let oldest_ms = work.values().next().and_then(hub_id_key).map(|(ms, _)| ms);
    SourceRead { records, cut: read_cuts_day(work.len(), oldest_ms, date, darkmux_types::config_access::redis_maxlen()) }
}

/// Cut only when the oldest entry is inside the date and a `COUNT` or trim bound was hit. Why: #3035.
fn records_from_xrevrange(raw: redis::Value, date: Option<&str>, maxlen: usize) -> Result<SourceRead> {
    let entries = match raw {
        redis::Value::Array(v) => v,
        other => {
            return Err(anyhow::anyhow!(
                "unexpected XRANGE response shape: {other:?}"
            ));
        }
    };
    let cut = date.is_some_and(|date| read_cuts_day(entries.len(), entries.last().and_then(entry_id_ms), date, maxlen));
    let mut records = Vec::with_capacity(entries.len().min(MAX_FLOW_FILE_RECORDS));
    for entry in entries {
        // Each entry is [id, [k, v, k, v, ...]]. Find the `record` field.
        let pairs = match entry {
            redis::Value::Array(v) if v.len() >= 2 => v,
            _ => continue,
        };
        let fields = match &pairs[1] {
            redis::Value::Array(f) => f,
            _ => continue,
        };
        let Some(json) = extract_record_field(fields) else { continue };
        if let Some(date) = date {
            if !record_ts_matches_date(json, date) {
                continue;
            }
        }
        let Some(mut parsed) = darkmux_flow::reader::parse_value(json) else {
            continue;
        };
        if let Some(id) = redis_value_as_str(&pairs[0]) {
            stamp_hub_id(&mut parsed, id);
        }
        records.push(parsed);
    }
    // Back to chronological, like the local-file path. Why: #809.
    records.reverse();
    Ok(SourceRead { records, cut })
}

/// The hub's receive id orders machines whose clocks disagree; a local-only line has none. Why: #3017.
fn stamp_hub_id(record: &mut serde_json::Value, id: &str) {
    if let Some(obj) = record.as_object_mut() {
        obj.insert("hub_id".to_string(), serde_json::Value::String(id.to_string()));
    }
}

fn stamp_hub_id_line(line: &str, id: Option<&str>) -> String {
    let Some(id) = id else { return line.to_string() };
    match serde_json::from_str::<serde_json::Value>(line) {
        Ok(mut v) if v.is_object() => {
            stamp_hub_id(&mut v, id);
            v.to_string()
        }
        _ => line.to_string(),
    }
}

fn entry_id_ms(entry: &redis::Value) -> Option<u64> {
    let redis::Value::Array(pair) = entry else { return None };
    redis_value_as_str(pair.first()?)?.split('-').next()?.parse().ok()
}

fn day_start_ms(date: &str) -> Option<u64> {
    let mut parts = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days since 1970-01-01 (the proleptic Gregorian civil-date algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400_000).ok()
}

/// Bookends (`run.*`, `dispatch.*`) are always kept, in their own ring under the same cap. Why: #900, #2409.
// Single-sourced in darkmux-flow, which doctor's near-maxlen warning reasons about. Why: #1715.
const MAX_FLOW_FILE_RECORDS: usize = darkmux_flow::FLOW_READ_CAP_RECORDS;

/// Streams into a bounded ring, with liveness bookends kept apart and merged by line index. Why: #900, #2409.
/// The Redis path keeps the bookend hole (see #2409).
async fn read_flow_records_from_file(
    date: &str,
    flows_dir: &std::path::Path,
) -> SourceRead {
    use tokio::io::AsyncReadExt;
    let path = flows_dir.join(format!("{date}.jsonl"));
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return SourceRead { records: Vec::new(), cut: false }, // missing file = empty (not an error)
    };
    let mut reader = tokio::io::BufReader::new(file);
    let mut ring: std::collections::VecDeque<(u64, serde_json::Value)> =
        std::collections::VecDeque::with_capacity(MAX_FLOW_FILE_RECORDS.min(1024));
    // A second ring, not a Vec: a crash-looping producer writes about 86k error bookends a day. Why: #2409, #2410.
    let mut bookends: std::collections::VecDeque<(u64, serde_json::Value)> =
        std::collections::VecDeque::new();
    let mut next_index: u64 = 0;
    // Set when either ring evicts a record: the day held more than the cap.
    let mut cut = false;

    // Bounded line read: an over-long line is drained, never allocated. Why: #925.
    let mut chunk = [0u8; 8192];
    let mut line: Vec<u8> = Vec::new();
    let mut over_cap = false;
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) => break, // EOF
            Ok(n) => n,
            Err(_) => break,
        };
        for &b in &chunk[..n] {
            if b == b'\n' {
                if !over_cap {
                    push_flow_line(&line, &mut ring, &mut bookends, &mut next_index, &mut cut);
                }
                line.clear();
                over_cap = false;
            } else if over_cap {
                // Draining an over-long line — discard until its newline.
            } else if line.len() >= MAX_FLOW_LINE_BYTES {
                eprintln!(
                    "darkmux serve: skipping a >{MAX_FLOW_LINE_BYTES}-byte line in {} \
                     (corrupt/adversarial flows file)",
                    path.display()
                );
                over_cap = true;
                line.clear();
            } else {
                line.push(b);
            }
        }
    }
    // A final line with no trailing newline.
    if !over_cap && !line.is_empty() {
        push_flow_line(&line, &mut ring, &mut bookends, &mut next_index, &mut cut);
    }
    SourceRead { records: merge_ring_and_bookends(ring, bookends), cut }
}

/// Why: #925, #2409.
fn push_flow_line(
    line: &[u8],
    ring: &mut std::collections::VecDeque<(u64, serde_json::Value)>,
    bookends: &mut std::collections::VecDeque<(u64, serde_json::Value)>,
    next_index: &mut u64,
    cut: &mut bool,
) {
    let s = match std::str::from_utf8(line) {
        Ok(s) => s.trim(),
        Err(_) => return,
    };
    if s.is_empty() {
        return;
    }
    let Some(v) = darkmux_flow::reader::parse_value(s) else {
        return;
    };
    // The schema header line is not a record. Why: #2436.
    if v.get("_type").and_then(|t| t.as_str()) == Some("schema") {
        return;
    }
    let index = *next_index;
    *next_index += 1;

    if darkmux_flow::reader::action_of(&v).and_then(|a| a.bookend()).is_some() {
        if bookends.len() >= MAX_FLOW_FILE_RECORDS {
            bookends.pop_front();
            *cut = true;
        }
        bookends.push_back((index, v));
        return;
    }

    if ring.len() == MAX_FLOW_FILE_RECORDS {
        ring.pop_front();
        *cut = true;
    }
    ring.push_back((index, v));
}

fn merge_ring_and_bookends(
    ring: std::collections::VecDeque<(u64, serde_json::Value)>,
    bookends: std::collections::VecDeque<(u64, serde_json::Value)>,
) -> Vec<serde_json::Value> {
    let mut out = Vec::with_capacity(ring.len() + bookends.len());
    let mut ring_iter = ring.into_iter().peekable();
    let mut bookend_iter = bookends.into_iter().peekable();
    loop {
        match (ring_iter.peek(), bookend_iter.peek()) {
            (Some((ri, _)), Some((bi, _))) => {
                if ri <= bi {
                    out.push(ring_iter.next().unwrap().1);
                } else {
                    out.push(bookend_iter.next().unwrap().1);
                }
            }
            (Some(_), None) => out.push(ring_iter.next().unwrap().1),
            (None, Some(_)) => out.push(bookend_iter.next().unwrap().1),
            (None, None) => break,
        }
    }
    out
}

fn tail_lines(
    path: PathBuf,
    start_offset: u64,
) -> impl Stream<Item = String> {
    let state = TailState { path, offset: start_offset, partial: Vec::new(), pending: VecDeque::new() };
    stream::unfold(state, move |mut s| async move {
        loop {
            if let Some(line) = s.pending.pop_front() {
                return Some((line, s));
            }

            tokio::time::sleep(Duration::from_millis(250)).await;
            let size = tokio::fs::metadata(&s.path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            s.read_new(size).await;
        }
    })
}

struct TailState {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    pending: VecDeque<String>,
}

impl TailState {
    /// The offset advances by the bytes read, never to `size`: an append after the stat would be sent twice. Why: #3534.
    async fn read_new(&mut self, size: u64) {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        // File rotated / truncated — reset offset.
        if size < self.offset {
            self.offset = 0;
            self.partial.clear();
        }
        if size <= self.offset {
            return;
        }
        let Ok(mut file) = tokio::fs::File::open(&self.path).await else { return };
        if file.seek(std::io::SeekFrom::Start(self.offset)).await.is_err() {
            return;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).await.is_err() {
            return;
        }
        self.offset += buf.len() as u64;
        self.partial.extend_from_slice(&buf);
        // Split as bytes and decoded whole, so a character split across two reads survives.
        let Some(end) = self.partial.iter().rposition(|b| *b == b'\n') else { return };
        let rest = self.partial.split_off(end + 1);
        let whole = std::mem::replace(&mut self.partial, rest);
        for line in whole[..end].split(|b| *b == b'\n') {
            if !line.is_empty() {
                self.pending.push_back(String::from_utf8_lossy(line).into_owned());
            }
        }
    }
}

async fn local_only_lines(flows_dir: &std::path::Path, date: &str) -> impl Stream<Item = String> + use<> {
    use futures::stream::StreamExt;
    let path = flows_dir.join(format!("{date}.jsonl"));
    let start_offset = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
    tail_lines(path, start_offset).filter(|line| {
        std::future::ready(darkmux_flow::reader::parse_value(line).is_some_and(|v| darkmux_flow::stays_off_hub(&v)))
    })
}

/// The one place either tail meets a reader; a non-JSON line never reaches a remote one. Why: #3072.
fn redacted_events(
    lines: futures::stream::BoxStream<'static, String>,
    redaction: Option<Arc<redaction::Redaction>>,
) -> futures::stream::BoxStream<'static, Result<Event, std::convert::Infallible>> {
    use futures::stream::StreamExt;
    lines
        .then(move |line| redaction::Redaction::for_reader_off_worker(redaction.clone(), line))
        .filter_map(|data| std::future::ready(data.map(|data| Ok(Event::default().data(data)))))
        .boxed()
}
/// Eager: the watermark is resolved at call time, or every XADD before the first poll slips below `$`. Why: #270.
/// Exits on receiver drop, or after `MAX_CONSECUTIVE_XREAD_FAILURES` with a synthetic `stream.error`. Why: #293.
fn redis_tail_lines(
    url: String,
    stream_names: Vec<String>,
    date_filter: String,
) -> impl Stream<Item = String> {
    // Bounded: a slow tab grew the daemon's RAM without limit; drop-newest when full. Why: #294.
    let (tx, rx) = tokio::sync::mpsc::channel::<String>(SSE_MPSC_CAPACITY);

    // Each hub stream keeps its own cursor and failure budget. Why: #2101.
    let mut tasks = tokio::task::JoinSet::new();
    for stream_name in stream_names {
        tasks.spawn(redis_tail_task(tx.clone(), url.clone(), stream_name, date_filter.clone()));
    }
    drop(tx);
    tokio::spawn(end_tail_when_any_task_ends(tasks));

    tokio_stream::wrappers::ReceiverStream::new(rx)
}

/// A tail alive on one stream only would look healthy while the other never arrived. Why: #2101.
async fn end_tail_when_any_task_ends(mut tasks: tokio::task::JoinSet<()>) {
    let _ = tasks.join_next().await;
    tasks.abort_all();
}

/// Named so tests can observe its exit. Why: #1596.
pub(crate) async fn redis_tail_task(
    tx: tokio::sync::mpsc::Sender<String>,
    url: String,
    stream_name: String,
    date_filter: String,
) {
    {
        let url_for_resolve = url.clone();
        let stream_for_resolve = stream_name.clone();
        let mut last_id = match tokio::task::spawn_blocking(move || {
            resolve_current_last_id(&url_for_resolve, &stream_for_resolve)
        })
        .await
        {
            Ok(Ok(id)) => id,
            Ok(Err(e)) => {
                eprintln!(
                    "darkmux serve: XINFO STREAM on {stream_name} failed ({e}); \
                     starting at 0-0"
                );
                "0-0".to_string()
            }
            Err(e) => {
                eprintln!(
                    "darkmux serve: XINFO blocking task join error ({e}); starting at 0-0"
                );
                "0-0".to_string()
            }
        };

        // Bounded retry: a permanent failure leaked the task and logged twice a second forever. Why: #293.
        let mut consecutive_failures: u32 = 0;
        let mut dropped_records: u64 = 0;
        // Kept across polls, dropped after any failure, so a stranded reply is never read as the next answer. Why: #3432.
        let mut kept: Option<redis::Connection> = None;

        loop {
            // Checked without producing: on a quiet stream a closed tab left a zombie connection forever. Why: #1596.
            if tx.is_closed() {
                return;
            }
            let url_call = url.clone();
            let stream_call = stream_name.clone();
            let last_id_call = last_id.clone();
            let date_filter_call = date_filter.clone();
            let conn_call = kept.take();
            let result = tokio::task::spawn_blocking(move || {
                poll_tail(conn_call, &url_call, &stream_call, &last_id_call, &date_filter_call)
            })
            .await
            .map(|(conn, read)| {
                kept = conn;
                read
            });
            match result {
                Ok(Ok((records, new_last_id))) => {
                    last_id = new_last_id;
                    consecutive_failures = 0; // recovered
                    for r in records {
                        match try_send_or_drop_newest(&tx, r) {
                            SendOutcome::Sent => {}
                            SendOutcome::Dropped => {
                                dropped_records += 1;
                                eprintln!(
                                    "{}",
                                    darkmux_types::style::warn(&format!(
                                        "darkmux serve: SSE channel full ({SSE_MPSC_CAPACITY}); \
                                         dropping newest record on stream `{stream_name}` \
                                         (total dropped: {dropped_records})"
                                    ))
                                );
                            }
                            SendOutcome::Closed => {
                                // Receiver dropped — consumer disconnected.
                                return;
                            }
                        }
                    }
                }
                Ok(Err(e)) => {
                    consecutive_failures += 1;
                    eprintln!(
                        "{}",
                        darkmux_types::style::warn(&format!(
                            "darkmux serve: XREAD on {stream_name} failed ({e}); \
                             backing off 500ms (attempt {consecutive_failures}/{MAX})",
                            MAX = MAX_CONSECUTIVE_XREAD_FAILURES
                        ))
                    );
                    if consecutive_failures >= MAX_CONSECUTIVE_XREAD_FAILURES {
                        let synthetic = synthetic_stream_error_record(
                            &stream_name,
                            consecutive_failures,
                            &format!("XREAD failed: {e}"),
                        );
                        // Logged separately when undeliverable, so the daemon log keeps the attempt. Why: #293, #294.
                        if let Err(e) = tx.try_send(synthetic) {
                            eprintln!(
                                "{}",
                                darkmux_types::style::error(&format!(
                                    "darkmux serve: stream-error synthetic not delivered \
                                     on stream `{stream_name}` ({e}); SSE consumer will see \
                                     silent stream close instead of explicit terminal record"
                                ))
                            );
                        }
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => {
                    consecutive_failures += 1;
                    eprintln!(
                        "{}",
                        darkmux_types::style::warn(&format!(
                            "darkmux serve: XREAD blocking task join error ({e}); \
                             backing off 500ms (attempt {consecutive_failures}/{MAX})",
                            MAX = MAX_CONSECUTIVE_XREAD_FAILURES
                        ))
                    );
                    if consecutive_failures >= MAX_CONSECUTIVE_XREAD_FAILURES {
                        let synthetic = synthetic_stream_error_record(
                            &stream_name,
                            consecutive_failures,
                            &format!("blocking task join error: {e}"),
                        );
                        // Logged separately when undeliverable, so the daemon log keeps the attempt. Why: #293, #294.
                        if let Err(e) = tx.try_send(synthetic) {
                            eprintln!(
                                "{}",
                                darkmux_types::style::error(&format!(
                                    "darkmux serve: stream-error synthetic not delivered \
                                     on stream `{stream_name}` ({e}); SSE consumer will see \
                                     silent stream close instead of explicit terminal record"
                                ))
                            );
                        }
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }
}

/// 10 at 500ms backoff: an outage surfaces in about 5s. Why: #293.
const MAX_CONSECUTIVE_XREAD_FAILURES: u32 = 10;


/// Drop-newest, not broadcast drop-oldest: the consumer that keeps up keeps arrival order. Why: #294.
const SSE_MPSC_CAPACITY: usize = 256;

#[derive(Debug, PartialEq)]
enum SendOutcome {
    Sent,
    Dropped,
    Closed,
}

fn try_send_or_drop_newest(
    tx: &tokio::sync::mpsc::Sender<String>,
    item: String,
) -> SendOutcome {
    use tokio::sync::mpsc::error::TrySendError;
    match tx.try_send(item) {
        Ok(()) => SendOutcome::Sent,
        Err(TrySendError::Full(_dropped_item)) => SendOutcome::Dropped,
        Err(TrySendError::Closed(_)) => SendOutcome::Closed,
    }
}

fn synthetic_stream_error_record(stream_name: &str, attempts: u32, reason: &str) -> String {
    // Values must match the FlowRecord enums, or a strict consumer such as `flow integrity-check` rejects it. Why: #293.
    let record = darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level: darkmux_flow::Level::Warn,
        category: darkmux_flow::Category::Audit,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Scope,
        action: darkmux_flow::FlowAction::StreamError,
        handle: "redis_tail_lines".to_string(),
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: None,
        model: None,
        reasoning: Some(format!(
            "redis tail exited after {attempts} consecutive failures on stream `{stream_name}`: {reason}"
        )),
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: None,
    };
    serde_json::to_string(&record).unwrap_or_default()
}

fn resolve_current_last_id(
    url: &str,
    stream_name: &str,
) -> Result<String, anyhow::Error> {
    use anyhow::Context as _;
    let client = redis::Client::open(url)
        .with_context(|| format!("opening Redis for XINFO on {stream_name}"))?;
    // Bounded by REDIS_CONNECT_TIMEOUT (#278).
    let mut conn = client
        .get_connection_with_timeout(darkmux_flow::REDIS_CONNECT_TIMEOUT)
        .with_context(|| format!("connecting to Redis for XINFO on {stream_name}"))?;
    bound_redis_response(&conn); // (#1570)
    let raw: redis::RedisResult<redis::Value> = redis::cmd("XINFO")
        .arg("STREAM")
        .arg(stream_name)
        .query(&mut conn);
    let items = match raw {
        Ok(redis::Value::Array(v)) => v,
        Ok(other) => return Err(anyhow::anyhow!("XINFO STREAM unexpected shape: {other:?}")),
        Err(e) if e.code() == Some("ERR") => {
            // Stream doesn't exist yet — "0-0" is the right watermark
            // (every future auto-id will sort above it).
            return Ok("0-0".to_string());
        }
        Err(e) => return Err(anyhow::anyhow!("XINFO STREAM {stream_name}: {e}")),
    };
    let mut i = 0;
    while i + 1 < items.len() {
        if redis_value_as_str(&items[i]) == Some("last-generated-id") {
            if let Some(id) = redis_value_as_str(&items[i + 1]) {
                return Ok(id.to_string());
            }
        }
        i += 2;
    }
    // Defensive: XINFO didn't surface last-generated-id — start fresh.
    Ok("0-0".to_string())
}

type TailPoll = (Option<redis::Connection>, Result<(Vec<String>, String), anyhow::Error>);

/// Kept only after a successful read: a deadline can leave a reply on the socket. Why: #3432.
fn poll_tail(
    kept: Option<redis::Connection>,
    url: &str,
    stream_name: &str,
    last_id: &str,
    date_filter: &str,
) -> TailPoll {
    let mut conn = match kept.map_or_else(|| tail_connection(url, stream_name), Ok) {
        Ok(conn) => conn,
        Err(e) => return (None, Err(e)),
    };
    let read = xread_block_once(&mut conn, stream_name, last_id, date_filter);
    (read.is_ok().then_some(conn), read)
}

fn tail_connection(url: &str, stream_name: &str) -> Result<redis::Connection, anyhow::Error> {
    use anyhow::Context as _;
    let client = redis::Client::open(url)
        .with_context(|| format!("opening Redis for XREAD on {stream_name}"))?;
    // Separate from the 500ms XREAD BLOCK budget. Why: #278.
    let conn = client
        .get_connection_with_timeout(darkmux_flow::REDIS_CONNECT_TIMEOUT)
        .with_context(|| format!("connecting to Redis for XREAD on {stream_name}"))?;
    // The 1s response deadline sits above the 500ms BLOCK, so only a silent server trips it. Why: #1570.
    bound_redis_response(&conn);
    Ok(conn)
}

fn xread_block_once(
    conn: &mut redis::Connection,
    stream_name: &str,
    last_id: &str,
    date_filter: &str,
) -> Result<(Vec<String>, String), anyhow::Error> {
    use anyhow::Context as _;
    let raw: redis::Value = redis::cmd("XREAD")
        .arg("BLOCK")
        .arg(500u64)
        .arg("COUNT")
        .arg(100u64)
        .arg("STREAMS")
        .arg(stream_name)
        .arg(last_id)
        .query(conn)
        .with_context(|| format!("XREAD BLOCK on {stream_name}"))?;

    parse_xread_reply(raw, last_id, date_filter)
}

/// Every entry advances the cursor, a filtered-out one included.
fn parse_xread_reply(raw: redis::Value, last_id: &str, date_filter: &str) -> Result<(Vec<String>, String), anyhow::Error> {
    let outer = match raw {
        redis::Value::Nil => return Ok((Vec::new(), last_id.to_string())),
        redis::Value::Array(v) => v,
        other => return Err(anyhow::anyhow!("XREAD: unexpected outer shape: {other:?}")),
    };
    let mut records = Vec::new();
    let mut new_last_id = last_id.to_string();
    for (id, record) in outer.iter().filter_map(xread_stream_entries).flatten().filter_map(xread_entry) {
        if let Some(id) = id {
            new_last_id = id.to_string();
        }
        if let Some(record_json) = record.filter(|r| record_ts_matches_date(r, date_filter)) {
            records.push(stamp_hub_id_line(record_json, id));
        }
    }
    Ok((records, new_last_id))
}

fn xread_stream_entries(block: &redis::Value) -> Option<&[redis::Value]> {
    match block {
        redis::Value::Array(pair) if pair.len() >= 2 => match &pair[1] {
            redis::Value::Array(entries) => Some(entries),
            _ => None,
        },
        _ => None,
    }
}

fn xread_entry(entry: &redis::Value) -> Option<(Option<&str>, Option<&str>)> {
    let redis::Value::Array(parts) = entry else { return None };
    if parts.len() < 2 {
        return None;
    }
    let record = match &parts[1] {
        redis::Value::Array(fields) => extract_record_field(fields),
        _ => None,
    };
    Some((redis_value_as_str(&parts[0]), record))
}

fn extract_record_field(fields: &[redis::Value]) -> Option<&str> {
    let mut i = 0;
    while i + 1 < fields.len() {
        let key = redis_value_as_str(&fields[i]);
        if key == Some("record") {
            return redis_value_as_str(&fields[i + 1]);
        }
        i += 2;
    }
    None
}

fn record_ts_matches_date(record_json: &str, date: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(record_json)
        .ok()
        .and_then(|v| v.get("ts").and_then(|t| t.as_str()).map(String::from))
        .map(|ts| ts.starts_with(date))
        .unwrap_or(false)
}

fn redis_value_as_str(v: &redis::Value) -> Option<&str> {
    match v {
        redis::Value::BulkString(b) => std::str::from_utf8(b).ok(),
        redis::Value::SimpleString(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Kills the registered children and marks the interrupt, so the post-wait `docker kill` fires too. Why: #2476.
/// Not `install_term()`, which would replace `shutdown_signal`; the bounded wait lets the runner react first.
pub(crate) fn reap_dispatch_children_on_shutdown() {
    darkmux_types::interrupt::mark_interrupted();
    darkmux_types::child_registry::kill_all(darkmux_types::child_registry::SIGKILL);
    wait_for_runner_quiescence(RUNNER_QUIESCE_TIMEOUT);
}

/// A fraction of the grace: it runs before axum drains, so it delays every Ctrl-C. Why: #2476.
const RUNNER_QUIESCE_TIMEOUT: Duration = Duration::from_millis(1500);

fn wait_for_runner_quiescence(timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while darkmux_fleet::dispatch_in_flight() {
        if std::time::Instant::now() >= deadline {
            eprintln!(
                "{}",
                darkmux_types::style::warn(
                    "darkmux serve: the fleet runner's dispatch did not quiesce within the \
                     shutdown window — its container (if any) may still be `Up`; `docker ps` \
                     after this process exits will confirm."
                )
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait for SIGINT or SIGTERM to trigger graceful shutdown. SIGTERM
/// matters under systemd / Docker / launchd where SIGINT isn't sent.
async fn shutdown_signal() {
    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sig) = signal(SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = term => {},
    }
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;

/// The realistic fleet stream the #3217 tests and measurements share.
#[cfg(test)]
#[path = "../tests/support/fleet_fixture.rs"]
mod fleet_fixture;
