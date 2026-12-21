//! A paired device's preview through `client serve`'s tailnet entry, one per browser by session cookie.
//! The flow and what stays open: `docs/CLIENTS.md`. Why: #3560, #3596.

use axum::extract::{Request, State};
use axum::http::header::{
    AUTHORIZATION, CONNECTION, COOKIE as COOKIE_HEADER, HOST, LOCATION, ORIGIN, SET_COOKIE, UPGRADE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use darkmux_types::client_code::ClientCode;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use crate::client_pairing::{
    authenticate, err, hash_hex, internal, owned_workspace, previews_allowed, random_hex, refuse,
    secret_matches, whois, ApprovedClient, ClientPath, ClientServerState, Forwarded, Refused,
};
use crate::client_preview::Serving;
use crate::client_tailnet::{Arrival, TailnetIdentity};
use crate::client_wire::{PreviewLink, RequestVia};

/// `__Host-`: kept only when set over HTTPS with `Path=/` and no `Domain`, so no other host sets one. Why: #3596.
pub const COOKIE: &str = "__Host-darkmux_preview";

/// A link sits in browser history, so it lives no longer than the app takes to open it. Why: #3916.
pub const LINK_TTL_SECS: u64 = 60;

pub(crate) const LINK_ROUTE: &str = "/client/preview-link/:code";

/// Never `"cookies"`: the browser would clear the session this same answer sets. Why: #3916.
pub(crate) const CLEAR_SITE_DATA: &str = r#""cache", "storage", "executionContexts""#;

/// What a browser opens to one host over HTTP/1.1; HTTP/2 could open far more, against launchd's 256 open files.
/// Why: #3916.
pub const REQUESTS_PER_SESSION: usize = 6;

/// Vite's live-reload socket, plus its reconnect racing the close of the first. Why: #3916.
pub const UPGRADES_PER_SESSION: usize = 2;

/// The turn and the answer's head; the body may take as long as it takes. Why: #3596.
pub const PREVIEW_HEAD_WITHIN: std::time::Duration = crate::client_preview::READY_WITHIN;

/// Why: #3596.
pub const RECHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub(crate) client_id: String,
    pub(crate) workspace: String,
    pub(crate) identity: TailnetIdentity,
    pub(crate) serving: Serving,
}

impl Binding {
    fn same_preview(&self, other: &Binding) -> bool {
        self.client_id == other.client_id && self.workspace == other.workspace
    }
}

/// Its code's hash, never the code. Why: #3596.
struct Link {
    code_hash: String,
    binding: Binding,
    issued: u64,
}

/// Its cookie's hash, never the cookie. Dropping it closes `alive`, which its WebSockets wait on. Why: #3596.
struct Session {
    cookie_hash: String,
    binding: Binding,
    alive: tokio::sync::watch::Sender<()>,
    turns: Arc<Turns>,
}

pub(crate) struct Turns {
    requests: Arc<tokio::sync::Semaphore>,
    upgrades: Arc<tokio::sync::Semaphore>,
}

pub(crate) struct Found {
    pub(crate) key: String,
    pub(crate) binding: Binding,
    alive: tokio::sync::watch::Receiver<()>,
    turns: Arc<Turns>,
}

#[cfg(test)]
impl Found {
    pub(crate) fn alive_for_test(&self) -> tokio::sync::watch::Receiver<()> {
        self.alive.clone()
    }
}

pub struct PreviewSessions {
    links: Mutex<Vec<Link>>,
    sessions: Mutex<Vec<Session>>,
    /// Read at most once a second, however many requests. Why: #3596.
    switch: Mutex<Option<(u64, bool)>>,
    head_within: std::time::Duration,
}

impl Default for PreviewSessions {
    fn default() -> Self {
        PreviewSessions {
            links: Mutex::default(),
            sessions: Mutex::default(),
            switch: Mutex::default(),
            head_within: PREVIEW_HEAD_WITHIN,
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub(crate) fn link_in_time(issued: u64, now: u64) -> bool {
    now.saturating_sub(issued) < LINK_TTL_SECS
}

/// Every one compared in constant time, the first match kept. Why: #3596.
fn matching<'a>(hashes: impl Iterator<Item = &'a str>, presented: &str) -> Option<usize> {
    hashes
        .enumerate()
        .filter(|(_, h)| secret_matches(h, presented))
        .fold(None, |hit, (i, _)| hit.or(Some(i)))
}

impl PreviewSessions {
    pub(crate) fn issue(&self, binding: Binding, now: u64) -> anyhow::Result<String> {
        let code = random_hex(32)?;
        let mut links = lock(&self.links);
        links.retain(|l| link_in_time(l.issued, now) && !l.binding.same_preview(&binding));
        links.push(Link {
            code_hash: hash_hex(&code),
            binding,
            issued: now,
        });
        Ok(code)
    }

    /// A presented code is removed whether or not it is still in time. Why: #3596.
    pub(crate) fn redeem(&self, code: &str, now: u64) -> Option<Binding> {
        let mut links = lock(&self.links);
        let at = matching(links.iter().map(|l| l.code_hash.as_str()), code)?;
        let link = links.swap_remove(at);
        link_in_time(link.issued, now).then_some(link.binding)
    }

    pub(crate) fn open(&self, binding: Binding) -> anyhow::Result<String> {
        let cookie = random_hex(32)?;
        let mut sessions = lock(&self.sessions);
        sessions.retain(|s| !s.binding.same_preview(&binding));
        let turns = Turns {
            requests: Arc::new(tokio::sync::Semaphore::new(REQUESTS_PER_SESSION)),
            upgrades: Arc::new(tokio::sync::Semaphore::new(UPGRADES_PER_SESSION)),
        };
        sessions.push(Session {
            cookie_hash: hash_hex(&cookie),
            binding,
            alive: tokio::sync::watch::channel(()).0,
            turns: Arc::new(turns),
        });
        Ok(cookie)
    }

    pub(crate) fn find(&self, presented: &[String]) -> Option<Found> {
        let sessions = lock(&self.sessions);
        let hit = presented
            .iter()
            .find_map(|p| matching(sessions.iter().map(|s| s.cookie_hash.as_str()), p))?;
        let s = &sessions[hit];
        Some(Found {
            key: s.cookie_hash.clone(),
            binding: s.binding.clone(),
            alive: s.alive.subscribe(),
            turns: s.turns.clone(),
        })
    }

    pub(crate) fn end(&self, key: &str) {
        lock(&self.sessions).retain(|s| s.cookie_hash != key);
    }

    pub fn end_all(&self) {
        lock(&self.sessions).clear();
        lock(&self.links).clear();
    }

    /// Read again only in a later second; a failure is not kept. Why: #3596.
    pub(crate) fn previews_on(
        &self,
        read: &crate::client_pairing::PreviewSwitch,
        now: u64,
    ) -> Result<bool, String> {
        let mut switch = lock(&self.switch);
        if let Some((at, on)) = *switch {
            if at == now {
                return Ok(on);
            }
        }
        let on = read()?;
        *switch = Some((now, on));
        Ok(on)
    }

    #[cfg(test)]
    pub(crate) fn with_head_within(mut self, within: std::time::Duration) -> Self {
        self.head_within = within;
        self
    }
}

// ─── Which way a request goes ─────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Door {
    Darkmux,
    Preview { login: Option<String>, from: IpAddr },
}

/// Only a request the tailnet entry forwarded reaches a preview, and never on `/client` or below. Why: #3596.
pub(crate) fn door(arrival: Arrival, path: &str) -> Door {
    match arrival {
        Arrival::Tailnet { login, from } if !is_darkmux_path(path) => Door::Preview { login, from },
        _ => Door::Darkmux,
    }
}

pub(crate) fn is_darkmux_path(path: &str) -> bool {
    path == "/client" || path.starts_with("/client/")
}

// ─── Cookies and headers ──────────────────────────────────────────────────

/// Any case: a name a browser might read as ours is never left to the preview. Why: #3596.
fn is_ours(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(COOKIE)
}

fn cookie_pairs(headers: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    headers
        .get_all(COOKIE_HEADER)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.split_once('='))
}

pub(crate) fn session_cookies(headers: &HeaderMap) -> Vec<String> {
    cookie_pairs(headers)
        .filter(|(name, _)| is_ours(name))
        .map(|(_, value)| value.trim().to_string())
        .collect()
}

/// A cookie header that is not text is dropped whole: which cookies it carries is unknown. Why: #3596.
fn other_cookies(headers: &HeaderMap) -> Option<HeaderValue> {
    let kept: Vec<String> = cookie_pairs(headers)
        .filter(|(name, _)| !is_ours(name))
        .map(|(name, value)| format!("{}={}", name.trim(), value.trim()))
        .collect();
    (!kept.is_empty())
        .then(|| HeaderValue::from_str(&kept.join("; ")).ok())
        .flatten()
}

fn withheld(name: &str) -> bool {
    let rewritten = [
        AUTHORIZATION.as_str(),
        COOKIE_HEADER.as_str(),
        HOST.as_str(),
        ORIGIN.as_str(),
    ];
    rewritten.contains(&name) || name.starts_with("tailscale-") || name.starts_with("x-forwarded-")
}

/// Model-written code in the preview must never get what would let it act as the device. Why: #3596.
pub(crate) fn upstream_headers(headers: &HeaderMap, port: u16) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers.iter().filter(|(name, _)| !withheld(name.as_str())) {
        out.append(name.clone(), value.clone());
    }
    if let Some(cookies) = other_cookies(headers) {
        out.insert(COOKIE_HEADER, cookies);
    }
    out.insert(
        HOST,
        HeaderValue::from_str(&format!("127.0.0.1:{port}"))
            .expect("a loopback address is a header value"),
    );
    if headers.contains_key(ORIGIN) {
        out.insert(
            ORIGIN,
            HeaderValue::from_str(&format!("http://127.0.0.1:{port}"))
                .expect("a loopback origin is a header value"),
        );
    }
    out
}

/// Ours by name or as a nameless `=<value>` (sent as its bare value), and any `Domain` (`ts.net` is a public suffix).
/// Why: #3596.
fn cookie_refused(value: &HeaderValue) -> bool {
    let text = String::from_utf8_lossy(value.as_bytes());
    let mut parts = text.split(';');
    let pair = parts.next().unwrap_or_default().trim();
    let name = pair
        .strip_prefix('=')
        .unwrap_or(pair)
        .split('=')
        .next()
        .unwrap_or_default();
    is_ours(name)
        || parts.any(|attr| {
            attr.split('=')
                .next()
                .is_some_and(|a| a.trim().eq_ignore_ascii_case("domain"))
        })
}

/// Previews share one origin, so nothing one served may answer for the next. Why: #3596.
pub(crate) fn answer_headers(headers: &mut HeaderMap) {
    let kept: Vec<HeaderValue> = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter(|v| !cookie_refused(v))
        .cloned()
        .collect();
    headers.remove(SET_COOKIE);
    for value in kept {
        headers.append(SET_COOKIE, value);
    }
    headers.remove("service-worker-allowed");
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
}

pub(crate) fn entry_origin(entry: &darkmux_fleet::overlay::ServeEntry) -> String {
    entry.url().trim_end_matches('/').to_string()
}

fn says(headers: &HeaderMap, name: &str, values: &[&str]) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            values
                .iter()
                .any(|want| v.trim().eq_ignore_ascii_case(want))
        })
}

/// A service worker outlives its preview; another tailnet host is "same site" (`ts.net` is a public suffix).
/// Why: #3596.
pub(crate) fn browser_refusal(headers: &HeaderMap, origin: &str) -> Option<&'static str> {
    if says(headers, "service-worker", &["script"])
        || says(headers, "sec-fetch-dest", &["serviceworker"])
    {
        return Some("a preview may not register a service worker: it would outlive this preview");
    }
    let site_ok = |v: &HeaderValue| {
        v.to_str().is_ok_and(|v| {
            ["none", "same-origin"]
                .iter()
                .any(|ok| v.trim().eq_ignore_ascii_case(ok))
        })
    };
    if !headers.get_all("sec-fetch-site").iter().all(site_ok) {
        return Some("a request from another site never reaches a preview");
    }
    let foreign = headers
        .get_all(ORIGIN)
        .iter()
        .any(|v| !v.to_str().is_ok_and(|o| o.eq_ignore_ascii_case(origin)));
    foreign.then_some("a request from another origin never reaches a preview")
}

pub(crate) fn session_set_cookie(cookie: &str) -> String {
    format!("{COOKIE}={cookie}; HttpOnly; Secure; SameSite=Strict; Path=/")
}

pub(crate) fn wants_upgrade(headers: &HeaderMap) -> bool {
    let connection = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok());
    headers.contains_key(UPGRADE)
        && connection
            .flat_map(|v| v.split(','))
            .any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
}

// ─── Whether a session still stands ──────────────────────────────────────

pub(crate) fn still_stands(
    binding: &Binding,
    clients: &[ApprovedClient],
    serving: Option<&Serving>,
) -> bool {
    let paired = clients
        .iter()
        .any(|c| c.id == binding.client_id && c.tailnet.as_ref() == Some(&binding.identity));
    paired && serving == Some(&binding.serving)
}

/// Previews turned off end every session; the store is peeked, never locked for writing. Why: #3596.
fn stands_now(state: &ClientServerState, binding: &Binding) -> Result<bool, Refused> {
    let unreadable =
        |e: String| refuse(StatusCode::SERVICE_UNAVAILABLE, ClientCode::Unavailable, e);
    let on = state
        .preview_sessions
        .previews_on(&state.preview_enabled, (state.now)())
        .map_err(unreadable)?;
    let clients = state
        .store
        .peek()
        .map_err(|e| Box::new(internal(e)))?
        .clients;
    Ok(on
        && still_stands(
            binding,
            &clients,
            state.previews.serving(&binding.workspace).as_ref(),
        ))
}

/// The user first, then the device `whois` names there; fail closed. Why: #3596.
async fn same_device(
    state: &ClientServerState,
    binding: &Binding,
    (login, from): (Option<&str>, IpAddr),
) -> Result<(), Refused> {
    let forbidden = |(code, why): (ClientCode, String)| refuse(StatusCode::FORBIDDEN, code, why);
    let url = state
        .tailnet_entry
        .as_ref()
        .map(darkmux_fleet::overlay::ServeEntry::url)
        .unwrap_or_default();
    let identity = crate::client_tailnet::identity_checked(Some(&binding.identity), login, &url)
        .map_err(forbidden)?;
    let found = whois(state, from).await;
    crate::client_tailnet::device_refusal(&identity.device, found, &identity.login)
        .map_or(Ok(()), |r| Err(forbidden(r)))
}

// ─── Refusals ─────────────────────────────────────────────────────────────

fn no_session() -> Refused {
    refuse(
        StatusCode::FORBIDDEN,
        ClientCode::NoPreviewSession,
        "no preview session in this browser, or it has ended (its preview stopped or restarted, its device was \
         unpaired, previews were turned off, or darkmux client serve restarted): open the preview from the app again",
    )
}

fn tailnet_only() -> Refused {
    refuse(
        StatusCode::FORBIDDEN,
        ClientCode::TailnetOnly,
        "a preview link is for a device paired over the tailnet, asked for and opened through the tailnet entry; \
         an app on this Mac opens the preview's own loopback address",
    )
}

fn unknown_link() -> Refused {
    refuse(
        StatusCode::NOT_FOUND,
        ClientCode::NotFound,
        format!(
            "this preview link is unknown, already used, or older than {LINK_TTL_SECS} seconds: open the preview \
             from the app again"
        ),
    )
}

fn no_longer_stands() -> Refused {
    refuse(
        StatusCode::CONFLICT,
        ClientCode::Conflict,
        "since this link was made, its preview stopped or restarted, or its device was unpaired: open the preview \
         from the app again",
    )
}

fn stopping() -> Refused {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        ClientCode::Unavailable,
        "darkmux client serve is stopping",
    )
}

// ─── Asking for a link ────────────────────────────────────────────────────

/// Never from this Mac (`tailnet_only`). Why: #3596.
pub(crate) async fn link_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    via: Option<Extension<RequestVia>>,
    headers: HeaderMap,
) -> Response {
    let via = via.map_or(RequestVia::Local, |v| v.0);
    answer(
        authenticate(&state, &headers)
            .and_then(|client| issued(&state, client, &name, via))
            .map(Json),
    )
}

fn answer(result: Result<impl IntoResponse, Refused>) -> Response {
    result.map_or_else(|r| *r, IntoResponse::into_response)
}

pub(crate) fn link_asker<'a>(
    entry: Option<&'a darkmux_fleet::overlay::ServeEntry>,
    via: RequestVia,
    paired: Option<&TailnetIdentity>,
) -> Option<(&'a darkmux_fleet::overlay::ServeEntry, TailnetIdentity)> {
    let entry = entry.filter(|_| via == RequestVia::Tailnet)?;
    paired.map(|identity| (entry, identity.clone()))
}

fn issued(
    state: &ClientServerState,
    client: ApprovedClient,
    name: &str,
    via: RequestVia,
) -> Result<PreviewLink, Refused> {
    let (entry, identity) = link_asker(state.tailnet_entry.as_ref(), via, client.tailnet.as_ref())
        .ok_or_else(tailnet_only)?;
    let serving = ready_preview(state, &client, name)?;
    let device = crate::client_tailnet::described(&identity);
    let binding = Binding {
        client_id: client.id,
        workspace: name.to_string(),
        identity,
        serving,
    };
    let code = state
        .preview_sessions
        .issue(binding, (state.now)())
        .map_err(|e| Box::new(internal(e)))?;
    // The code is the link's secret: never logged. Why: #3596.
    eprintln!("darkmux client serve: preview {name}: link → issued for {device}");
    Ok(PreviewLink {
        url: format!("{}client/preview-link/{code}", entry.url()),
        expires_in_secs: LINK_TTL_SECS,
    })
}

fn ready_preview(
    state: &ClientServerState,
    client: &ApprovedClient,
    name: &str,
) -> Result<Serving, Refused> {
    let not_ready = || {
        refuse(
            StatusCode::CONFLICT,
            ClientCode::Conflict,
            format!("{name} has no ready preview: start it, and ask for a link once it is ready"),
        )
    };
    previews_allowed(state)
        .and_then(|()| owned_workspace(state, client, name))
        .and_then(|_| state.previews.serving(name).ok_or_else(not_ready))
}

// ─── Opening a link ───────────────────────────────────────────────────────

/// The code is used up even when refused, except when refused from this Mac (`tailnet_only`). Why: #3596.
pub(crate) async fn open_handler(
    State(state): State<ClientServerState>,
    ClientPath(code): ClientPath<String>,
    forwarded: Option<Extension<Forwarded>>,
) -> Response {
    let Some(Extension(f)) = forwarded else {
        return *tailnet_only();
    };
    answer(
        opened(&state, &code, &f)
            .await
            .map(|cookie| see_other(&cookie)),
    )
}

async fn opened(state: &ClientServerState, code: &str, f: &Forwarded) -> Result<String, Refused> {
    let binding = state
        .preview_sessions
        .redeem(code, (state.now)())
        .ok_or_else(unknown_link)?;
    same_device(state, &binding, (Some(&f.login), f.from)).await?;
    new_session(state, binding)
}

fn new_session(state: &ClientServerState, binding: Binding) -> Result<String, Refused> {
    let workspace = binding.workspace.clone();
    standing(state, &binding, no_longer_stands)
        .and_then(|()| {
            state
                .preview_sessions
                .open(binding)
                .map_err(|e| Box::new(internal(e)))
        })
        .inspect(|_| eprintln!("darkmux client serve: preview {workspace}: link → opened"))
}

fn standing(
    state: &ClientServerState,
    binding: &Binding,
    refused: fn() -> Refused,
) -> Result<(), Refused> {
    stands_now(state, binding)?
        .then_some(())
        .ok_or_else(refused)
}

/// Kept out of caches, and the link's URL is never sent on as a referrer. Why: #3596.
fn see_other(cookie: &str) -> Response {
    let mut res = StatusCode::SEE_OTHER.into_response();
    let headers = res.headers_mut();
    headers.insert(LOCATION, HeaderValue::from_static("/"));
    headers.insert(
        SET_COOKIE,
        HeaderValue::from_str(&session_set_cookie(cookie)).expect("hex is a header value"),
    );
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    headers.insert(
        axum::http::header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert("clear-site-data", HeaderValue::from_static(CLEAR_SITE_DATA));
    res
}

// ─── The proxy ────────────────────────────────────────────────────────────

pub(crate) async fn front_door(
    State(state): State<ClientServerState>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    match door(arrival_of(&state, &req), req.uri().path()) {
        Door::Darkmux => next.run(req).await,
        Door::Preview { login, from } => proxied(&state, req, (login.as_deref(), from)).await,
    }
}

fn arrival_of(state: &ClientServerState, req: &Request) -> Arrival {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0);
    crate::client_tailnet::arrival(
        peer,
        req.headers(),
        state.bound,
        state.tailnet_entry.as_ref(),
    )
}

async fn proxied(
    state: &ClientServerState,
    req: Request,
    caller: (Option<&str>, IpAddr),
) -> Response {
    match admitted(state, req.headers(), caller).await {
        Ok(found) => forward(state, found, req).await,
        Err(r) => *r,
    }
}

/// Headers and cookie first, so a request with neither asks Tailscale nothing; one let through counts as viewing.
/// Why: #3596.
async fn admitted(
    state: &ClientServerState,
    headers: &HeaderMap,
    caller: (Option<&str>, IpAddr),
) -> Result<Found, Refused> {
    let origin = state
        .tailnet_entry
        .as_ref()
        .map(entry_origin)
        .unwrap_or_default();
    browser_refusal(headers, &origin).map_or(Ok(()), |why| {
        Err(refuse(StatusCode::FORBIDDEN, ClientCode::Forbidden, why))
    })?;
    let found = live_session(state, headers)?;
    same_device(state, &found.binding, caller).await?;
    state.previews.viewed(&found.binding.workspace);
    (!state.previews.stopping())
        .then_some(found)
        .ok_or_else(stopping)
}

fn live_session(state: &ClientServerState, headers: &HeaderMap) -> Result<Found, Refused> {
    let found = state
        .preview_sessions
        .find(&session_cookies(headers))
        .ok_or_else(no_session)?;
    let ended = |found: &Found| {
        state.preview_sessions.end(&found.key);
        no_session()
    };
    match stands_now(state, &found.binding)? {
        true => Ok(found),
        false => Err(ended(&found)),
    }
}

#[derive(Debug)]
enum Upstream {
    Busy,
    Late,
    Unreachable(String),
}

impl Upstream {
    fn refusal(self, port: u16) -> Response {
        match self {
            Upstream::Busy => err(
                StatusCode::TOO_MANY_REQUESTS,
                ClientCode::TooManyRequests,
                format!("this preview session has {UPGRADES_PER_SESSION} WebSockets open already"),
            ),
            Upstream::Late => err(
                StatusCode::GATEWAY_TIMEOUT,
                ClientCode::Unavailable,
                "the preview did not begin to answer in time: check its status in the app",
            ),
            Upstream::Unreachable(why) => {
                eprintln!(
                    "darkmux client serve: preview on 127.0.0.1:{port}: not answering ({why})"
                );
                err(
                    StatusCode::BAD_GATEWAY,
                    ClientCode::Unavailable,
                    "the preview is not answering: check its status in the app",
                )
            }
        }
    }
}

async fn forward(state: &ClientServerState, found: Found, mut req: Request) -> Response {
    let port = found.binding.serving.port;
    let browser = wants_upgrade(req.headers()).then(|| hyper::upgrade::on(&mut req));
    let head = answer_head(&found.turns, browser.is_some(), port, req);
    match tokio::time::timeout(state.preview_sessions.head_within, head).await {
        Ok(Ok((res, turn))) => answered(state, found, res, browser, turn),
        Ok(Err(why)) => why.refusal(port),
        Err(_) => Upstream::Late.refusal(port),
    }
}

async fn answer_head(
    turns: &Turns,
    upgrade: bool,
    port: u16,
    req: Request,
) -> Result<
    (
        axum::http::Response<hyper::body::Incoming>,
        tokio::sync::OwnedSemaphorePermit,
    ),
    Upstream,
> {
    let turn = match upgrade {
        true => turns
            .upgrades
            .clone()
            .try_acquire_owned()
            .map_err(|_| Upstream::Busy)?,
        false => turns
            .requests
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Upstream::Busy)?,
    };
    let res = send(port, upstream_request(req, port))
        .await
        .map_err(Upstream::Unreachable)?;
    Ok((res, turn))
}

fn upstream_request(req: Request, port: u16) -> Request {
    let (parts, body) = req.into_parts();
    let mut out = Request::new(body);
    *out.method_mut() = parts.method;
    *out.uri_mut() = parts
        .uri
        .path_and_query()
        .map_or(Uri::from_static("/"), |pq| Uri::from(pq.clone()));
    *out.headers_mut() = upstream_headers(&parts.headers, port);
    out
}

async fn send(
    port: u16,
    req: Request,
) -> Result<axum::http::Response<hyper::body::Incoming>, String> {
    let stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|e| e.to_string())?;
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(conn.with_upgrades());
    sender.send_request(req).await.map_err(|e| e.to_string())
}

fn answered(
    state: &ClientServerState,
    found: Found,
    mut res: axum::http::Response<hyper::body::Incoming>,
    browser: Option<hyper::upgrade::OnUpgrade>,
    turn: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    answer_headers(res.headers_mut());
    match (res.status(), browser) {
        (StatusCode::SWITCHING_PROTOCOLS, Some(browser)) => {
            let preview = hyper::upgrade::on(&mut res);
            tokio::spawn(joined(state.clone(), found, (browser, preview), turn));
            res.map(axum::body::Body::new)
        }
        _ => {
            let ended = Box::pin(session_ended(state.clone(), found));
            res.map(|body| {
                axum::body::Body::new(Held {
                    body,
                    ended,
                    _turn: turn,
                })
            })
        }
    }
}

/// A body still streaming when its session ends fails, so the connection is cut as a WebSocket's is. Why: #3658.
struct Held {
    body: hyper::body::Incoming,
    ended: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    _turn: tokio::sync::OwnedSemaphorePermit,
}

impl hyper::body::Body for Held {
    type Data = <hyper::body::Incoming as hyper::body::Body>::Data;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        if std::future::Future::poll(self.ended.as_mut(), cx).is_ready() {
            return std::task::Poll::Ready(Some(Err("the preview session ended".into())));
        }
        std::pin::Pin::new(&mut self.body)
            .poll_frame(cx)
            .map_err(Into::into)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

async fn joined(
    state: ClientServerState,
    found: Found,
    (browser, preview): (hyper::upgrade::OnUpgrade, hyper::upgrade::OnUpgrade),
    _turn: tokio::sync::OwnedSemaphorePermit,
) {
    let (Ok(b), Ok(p)) = tokio::join!(browser, preview) else {
        return;
    };
    let (mut b, mut p) = (
        hyper_util::rt::TokioIo::new(b),
        hyper_util::rt::TokioIo::new(p),
    );
    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut b, &mut p) => {}
        () = session_ended(state, found) => {}
    }
}

/// The first look is one [`RECHECK_EVERY`] in: the request was just admitted, so a short answer costs none.
/// Why: #3658.
async fn session_ended(state: ClientServerState, mut found: Found) {
    let mut every =
        tokio::time::interval_at(tokio::time::Instant::now() + RECHECK_EVERY, RECHECK_EVERY);
    loop {
        tokio::select! {
            changed = found.alive.changed() => if changed.is_err() { return },
            _ = every.tick() => if !still_open(&state, &found) { return },
        }
    }
}

/// An unreadable store or setting ends it: fail closed. Why: #3596.
fn still_open(state: &ClientServerState, found: &Found) -> bool {
    let open = stands_now(state, &found.binding).unwrap_or(false) && !state.previews.stopping();
    match open {
        true => state.previews.viewed(&found.binding.workspace),
        false => state.preview_sessions.end(&found.key),
    }
    open
}

// Tests: `client_preview_proxy_tests.rs`, a module of `client_pairing`'s tests, for their harness.
