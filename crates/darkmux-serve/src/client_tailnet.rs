//! Requests through `client serve`'s tailnet entry: the headers decide only which checks apply; a paired token plus the
//! recorded user and the device `whois` names decide what is allowed. Why: #3560.

use axum::http::{HeaderMap, StatusCode};
use darkmux_fleet::overlay::ServeEntry;
use darkmux_fleet::NodeIdentity;
use darkmux_types::client_code::ClientCode;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

/// (`clients.json` 1.3) The tailnet identity a device paired with, as
/// Tailscale names it on a request through the entry: on a paired client,
/// and on the pairing request it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TailnetIdentity {
    /// The tailnet user's login name, as `whois` and `status` give it
    /// (`Tailscale-User-Login` decoded once, as the request arrives: Tailscale
    /// Q-encodes one that is not ASCII), compared byte for byte.
    pub login: String,
    /// The device the pairing came from, as Tailscale's `whois` named the
    /// forwarded address then.
    pub device: TailnetDevice,
}

/// A tailnet device, as `tailscale whois` names the one at an address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TailnetDevice {
    /// Tailscale's stable node id: what a request is checked against. Never
    /// shown by darkmux's own surfaces.
    pub id: String,
    /// The device's tailnet name at pairing (first label of its MagicDNS
    /// name), for the operator; a rename does not change [`Self::id`].
    pub name: String,
    /// The host name the device's OS reported at pairing, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
}

/// `Ok(None)` when none is, `Err` when Tailscale could not answer.
pub type DeviceLookup = std::sync::Arc<dyn Fn(IpAddr) -> Result<Option<NodeIdentity>, String> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Arrival {
    Local,
    /// `login` is `None` when Tailscale named none, or more than one.
    Tailnet { login: Option<String>, from: IpAddr },
    Foreign,
}

const LOGIN: &str = "tailscale-user-login";

/// Another proxy's (`Forwarded`, `Via`, ...) and Funnel's marker: the request came some other way.
const NOT_TAILSCALE: &[&str] = &[
    "forwarded",
    "via",
    "x-real-ip",
    "x-forwarded-port",
    "x-forwarded-server",
    "cf-connecting-ip",
    "true-client-ip",
    "tailscale-funnel-request",
];

/// `entry` `None`: nothing arrives through one.
pub(crate) fn arrival(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    bound: Option<SocketAddr>,
    entry: Option<&ServeEntry>,
) -> Arrival {
    if crate::is_local_at(peer, headers, bound) {
        return Arrival::Local;
    }
    let loopback = peer.is_some_and(|p| p.ip().to_canonical().is_loopback());
    match (entry, forwarded_for(headers)) {
        (Some(entry), Some(from)) if loopback && forwarded_by(headers, entry) => Arrival::Tailnet {
            login: one(headers, LOGIN).filter(|l| !l.is_empty()).and_then(decoded_login),
            from,
        },
        _ => Arrival::Foreign,
    }
}

pub(crate) fn forwarded_for(headers: &HeaderMap) -> Option<IpAddr> {
    one(headers, "x-forwarded-for").and_then(|v| v.parse::<IpAddr>().ok())
}

/// A header that must be there is there exactly once.
pub(crate) fn forwarded_by(headers: &HeaderMap, entry: &ServeEntry) -> bool {
    let names_it = |h: &str| one(headers, h).is_some_and(|v| names_entry(v, entry));
    names_it(axum::http::header::HOST.as_str())
        && names_it("x-forwarded-host")
        && one(headers, "x-forwarded-proto") == Some("https")
        && forwarded_for(headers).is_some_and(is_tailnet_address)
        && !NOT_TAILSCALE.iter().any(|h| headers.contains_key(*h))
}

fn one<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (Some(v), None) => v.to_str().ok(),
        _ => None,
    }
}

/// The port may be left out only for 443, which a device does not send.
pub(crate) fn names_entry(value: &str, entry: &ServeEntry) -> bool {
    let full = format!("{}:{}", entry.host, entry.port);
    value.eq_ignore_ascii_case(&full)
        || (entry.port == 443 && value.eq_ignore_ascii_case(&entry.host))
}

pub(crate) fn is_tailnet_address(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 100 && (b & 0xc0) == 64
        }
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// `url` is the entry's, for the remedy.
pub(crate) fn identity_checked<'a>(
    recorded: Option<&'a TailnetIdentity>,
    login: Option<&str>,
    url: &str,
) -> Result<&'a TailnetIdentity, (ClientCode, String)> {
    let Some(recorded) = recorded else {
        return Err((
            ClientCode::NotPairedRemotely,
            format!(
                "this device's token was paired on this Mac, with no tailnet identity, so it is answered only there: \
                 pair the device over the tailnet (through {url}) to use it from another device"
            ),
        ));
    };
    let Some(login) = login else {
        return Err((
            ClientCode::RemoteIdentityMissing,
            "Tailscale named no tailnet user for this request (a device logged in with a tag has none, and a login \
             that is not valid UTF-8 is sent empty), so it cannot be checked against the user this device paired as: \
             log the device in to Tailscale as that user, not with a tag"
                .to_string(),
        ));
    };
    if login != recorded.login {
        return Err(identity_mismatch(login));
    }
    Ok(recorded)
}

fn identity_mismatch(login: &str) -> (ClientCode, String) {
    (
        ClientCode::RemoteIdentityMismatch,
        format!(
            "this request comes from tailnet user {login}, not the one this device paired as: log the device in to \
             Tailscale as that user, or pair it again over the tailnet as this one"
        ),
    )
}

pub(crate) fn pairing_login(login: Option<&str>) -> Result<String, (ClientCode, String)> {
    login.map(str::to_string).ok_or_else(|| {
        (
            ClientCode::RemoteIdentityMissing,
            "Tailscale named no tailnet user for this request (a device logged in with a tag has none, and a login \
             that is not valid UTF-8 is sent empty), so there is no identity to pair it as: log the device in to \
             Tailscale as a user, not with a tag, then pair again"
                .to_string(),
        )
    })
}

/// Fail closed: no device named, or no answer, is a refusal.
pub(crate) fn device_named(found: Result<Option<NodeIdentity>, String>, login: &str) -> Result<TailnetDevice, (ClientCode, String)> {
    match found {
        Ok(Some(node)) if node.login.as_deref() == Some(login) => {
            Ok(TailnetDevice { id: node.node_id, name: node.name, host_name: node.host_name })
        }
        Ok(Some(node)) => Err(unconfirmed(&node, login)),
        // Why `whois` failed names this Mac's tool and state, so it is not sent to the device.
        Ok(None) | Err(_) => Err((
            ClientCode::RemoteDeviceUnknown,
            "Tailscale on this Mac could not say which tailnet device this request came from, so it cannot be \
             checked or recorded: run `tailscale status` on the Mac, then try again"
                .to_string(),
        )),
    }
}

/// Any process on this Mac can send the header and any address; only `whois` is Tailscale's word.
fn unconfirmed(node: &NodeIdentity, login: &str) -> (ClientCode, String) {
    let who = node.login.as_deref().unwrap_or("no user (a tagged device)");
    (
        ClientCode::RemoteIdentityUnconfirmed,
        format!(
            "Tailscale's record of the device at this request's address ({}) names {who}, not {login} as the request \
             says, so it did not come through Tailscale from {login}: send it from a device logged in to Tailscale \
             as {login}",
            node.name
        ),
    )
}

pub(crate) fn device_refusal(recorded: &TailnetDevice, found: Result<Option<NodeIdentity>, String>, login: &str) -> Option<(ClientCode, String)> {
    match device_named(found, login) {
        Err(refused) => Some(refused),
        Ok(device) if device.id == recorded.id => None,
        Ok(device) => Some(device_mismatch(&device)),
    }
}

fn device_mismatch(device: &TailnetDevice) -> (ClientCode, String) {
    (
        ClientCode::RemoteDeviceMismatch,
        format!(
            "this request comes from tailnet device {}, not the one this device paired from: use the device that \
             paired, or pair this one over the tailnet",
            device.name
        ),
    )
}

pub(crate) fn owner_refusal(login: &str, own: &Result<Option<String>, String>) -> Option<(StatusCode, ClientCode, String)> {
    match own {
        Ok(Some(own)) if own == login => None,
        Ok(Some(own)) => Some((
            StatusCode::FORBIDDEN,
            ClientCode::RemoteUserNotOwner,
            format!(
                "only devices of {own}, the tailnet user this Mac is logged in to Tailscale as, may pair over the \
                 tailnet, not {login}: log the device in to Tailscale as {own}"
            ),
        )),
        // Why the read failed names this Mac's tool and state.
        Ok(None) | Err(_) => Some((
            StatusCode::SERVICE_UNAVAILABLE,
            ClientCode::Unavailable,
            "Tailscale on this Mac could not say which tailnet user it is logged in as, so no device can pair over \
             the tailnet now: run `tailscale status` on the Mac, then try again"
                .to_string(),
        )),
    }
}

/// Why: #3560.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TailnetStatus {
    pub own_login: Option<String>,
    pub peers: Vec<IpAddr>,
}

pub type StatusLookup = std::sync::Arc<dyn Fn() -> Result<TailnetStatus, String> + Send + Sync>;

pub struct StatusCache {
    ttl: std::time::Duration,
    slot: std::sync::Mutex<Option<(std::time::Instant, TailnetStatus)>>,
}

impl StatusCache {
    pub fn new(ttl: std::time::Duration) -> Self {
        Self { ttl, slot: std::sync::Mutex::new(None) }
    }
    pub(crate) fn get(&self, now: std::time::Instant) -> Option<TailnetStatus> {
        let slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        slot.as_ref().filter(|(at, _)| now.duration_since(*at) < self.ttl).map(|(_, s)| s.clone())
    }
    pub(crate) fn put(&self, status: TailnetStatus, now: std::time::Instant) {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some((now, status));
    }
}

/// One Tailscale call at a time, off the async workers; only an answer is kept, never a failure.
pub(crate) async fn tailnet_status(
    lookup: &StatusLookup,
    cache: &StatusCache,
    calls: &tokio::sync::Semaphore,
) -> Result<TailnetStatus, String> {
    if let Some(status) = cache.get(std::time::Instant::now()) {
        return Ok(status);
    }
    let _turn = calls.acquire().await.map_err(|e| e.to_string())?;
    let ask = lookup.clone();
    let answer = tokio::task::spawn_blocking(move || ask()).await.unwrap_or_else(|e| Err(e.to_string()));
    if let Ok(status) = &answer {
        cache.put(status.clone(), std::time::Instant::now());
    }
    answer
}

/// Non-ASCII arrives as `mime.QEncoding.Encode` writes it (RFC 2047); `None` for a malformed one: no identity.
pub(crate) fn decoded_login(header: &str) -> Option<String> {
    if !header.starts_with("=?") {
        return Some(header.to_string());
    }
    let mut bytes = Vec::new();
    for word in header.split(' ') {
        q_word(word, &mut bytes)?;
    }
    String::from_utf8(bytes).ok().filter(|login| !login.is_empty())
}

/// `None` for any other shape (another charset, `b` encoding, no text).
fn q_word(word: &str, out: &mut Vec<u8>) -> Option<()> {
    let body = word.strip_prefix("=?")?.strip_suffix("?=")?;
    let (charset, rest) = body.split_once('?')?;
    let (encoding, text) = rest.split_once('?')?;
    let utf8_q = charset.eq_ignore_ascii_case("utf-8") && encoding.eq_ignore_ascii_case("q");
    (utf8_q && !text.is_empty()).then_some(())?;
    q_text(text.as_bytes(), out)
}

fn q_text(text: &[u8], out: &mut Vec<u8>) -> Option<()> {
    let mut i = 0;
    while i < text.len() {
        let (byte, used) = match text[i] {
            b'_' => (b' ', 1),
            b'=' => (hex_byte(text.get(i + 1..i + 3)?)?, 3),
            b => (b, 1),
        };
        out.push(byte);
        i += used;
    }
    Some(())
}

fn hex_byte(digits: &[u8]) -> Option<u8> {
    let hex = |d: u8| (d as char).to_digit(16);
    Some((hex(digits[0])? * 16 + hex(digits[1])?) as u8)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PollRefusal {
    /// As if the request did not exist.
    NotFound,
    Coded(ClientCode, String),
}

/// `None`: this Mac.
pub(crate) fn poll_refusal(asked: Option<&TailnetIdentity>, polling: Option<&TailnetIdentity>) -> Option<PollRefusal> {
    match (asked, polling) {
        (None, None) => None,
        (Some(_), None) => Some(PollRefusal::NotFound),
        (None, Some(_)) => Some(PollRefusal::Coded(
            ClientCode::NotPairedRemotely,
            "this pairing was asked for by an app on this Mac, so only that app collects it there".to_string(),
        )),
        (Some(asked), Some(polling)) => same_identity(asked, polling),
    }
}

fn same_identity(asked: &TailnetIdentity, polling: &TailnetIdentity) -> Option<PollRefusal> {
    if polling.login != asked.login {
        let (code, why) = identity_mismatch(&polling.login);
        return Some(PollRefusal::Coded(code, why));
    }
    (polling.device.id != asked.device.id).then(|| {
        let (code, why) = device_mismatch(&polling.device);
        PollRefusal::Coded(code, why)
    })
}

/// A device that names itself at length cannot push the rest of a line off screen. Why: #3626.
pub const NAME_COLUMNS: usize = 40;

/// Display-safe, one line, cut in the middle at a `…` so start and end both show. Why: #3626.
pub fn shown_name(name: &str) -> String {
    darkmux_flow::hooks::bounded_for_display(&darkmux_platform::display_safe(name), NAME_COLUMNS)
}

pub fn described(identity: &TailnetIdentity) -> String {
    let device = &identity.device;
    let host = device.host_name.as_deref().map(|h| format!(" ({})", shown_name(h))).unwrap_or_default();
    format!("tailnet user {}, device {}{host}", shown_name(&identity.login), shown_name(&device.name))
}

/// One Tailscale call at a time, off the async workers; only an answer that named a device is kept.
pub(crate) async fn device_at(
    lookup: &DeviceLookup,
    cache: &crate::fleet_listener::IdentityCache,
    calls: &tokio::sync::Semaphore,
    ip: IpAddr,
) -> Result<Option<NodeIdentity>, String> {
    if let Some(node) = cache.get(ip, std::time::Instant::now()) {
        return Ok(Some(node));
    }
    let _turn = calls.acquire().await.map_err(|e| e.to_string())?;
    let now = std::time::Instant::now();
    if let Some(node) = cache.get(ip, now) {
        return Ok(Some(node));
    }
    let ask = lookup.clone();
    let answer = tokio::task::spawn_blocking(move || ask(ip)).await.unwrap_or_else(|e| Err(e.to_string()));
    if let Ok(Some(node)) = &answer {
        cache.put(ip, node.clone(), now);
    }
    answer
}

pub(crate) fn not_from_here(entry: Option<&ServeEntry>) -> (StatusCode, ClientCode, String) {
    match entry {
        None => (
            StatusCode::FORBIDDEN,
            ClientCode::NotLocal,
            "darkmux client serve answers only apps on this machine (a loopback connection naming this listener, \
             through no proxy)"
                .to_string(),
        ),
        Some(entry) => (
            StatusCode::FORBIDDEN,
            ClientCode::NotForwarded,
            format!(
                "darkmux client serve answers apps on this machine, and paired devices through its tailnet entry {} \
                 only; this request came through neither (another proxy, or a Host other than {}:{}): use {}",
                entry.url(),
                entry.host,
                entry.port,
                entry.url()
            ),
        ),
    }
}

#[cfg(test)]
#[path = "client_tailnet_tests.rs"]
mod tests;
