//! Serves a mission graph from the peer that ran it when local disk has none; every failure is `None`,
//! so the caller's 404 and the viewer's owner fallback (#1656) still apply. Why: #1466.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path as StdPath;
use std::time::Duration;

use darkmux_fleet::FleetRoster;

/// Slow DNS can exceed this bound (the resolve step is not interruptible), but the request still ends.
/// Why: #1466.
const PEER_GRAPH_TIMEOUT: Duration = Duration::from_millis(2000);

/// Bounds a multi-peer attribution cycle (A to B to C to A) at one hop, which the self check misses.
/// Why: #1466.
pub(crate) const PEER_RELAY_HEADER: &str = "x-darkmux-peer-relay";

/// Far below ureq's 10 MiB ceiling: a hostile peer could otherwise make this daemon buffer that much.
/// Why: #1466.
const MAX_PEER_GRAPH_BYTES: u64 = 2 * 1024 * 1024;

/// `Unattributed` never reaches this classifier, so that common case touches no roster or Redis. Why: #1466.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PeerLookup {
    Unrostered { machine: String },
    Silent { machine: String },
    Live { machine: String, entry: Box<darkmux_fleet::MachineEntry> },
}

fn classify_peer(owner: &str, roster: &FleetRoster, live_machines: &HashSet<String>) -> PeerLookup {
    // A name two entries answer to is not a peer to send a token to. Why: #3028.
    let Ok(Some(entry)) = darkmux_fleet::find_machine(roster, owner) else {
        return PeerLookup::Unrostered { machine: owner.to_string() };
    };
    if !live_machines.contains(owner) {
        return PeerLookup::Silent { machine: owner.to_string() };
    }
    PeerLookup::Live { machine: owner.to_string(), entry: Box::new(entry.clone()) }
}

pub(crate) fn try_peer_graph(
    mission_id: &str,
    flows_dir: &StdPath,
    fleet_records: impl Into<crate::FleetRecords>,
    already_relayed: bool,
) -> Option<serde_json::Value> {
    if already_relayed {
        return None;
    }
    // Short-circuits before any roster or Redis I/O when no record names a machine. Why: #1466.
    let owner = crate::runs::mission_owner_machine(flows_dir, fleet_records, mission_id)?;
    // The same resolution every flow record's `machine_id` is stamped from. Why: #1466.
    let self_machine = darkmux_flow::resolve_machine_id();
    let roster = darkmux_fleet::load_roster().ok()?;
    let live = live_machine_names();
    // The token goes only to a verified target, pinned in the roster before it is attached. Why: #2916.
    let provider = darkmux_fleet::configured_provider_or_unavailable();
    try_peer_graph_with(mission_id, &owner, self_machine.as_deref(), &roster, &live, provider.as_ref())
}

fn try_peer_graph_with(
    mission_id: &str,
    owner: &str,
    self_machine: Option<&str>,
    roster: &FleetRoster,
    live_machines: &HashSet<String>,
    provider: &dyn darkmux_fleet::IdentityProvider,
) -> Option<serde_json::Value> {
    // A mission this machine attributes to itself is never dialed: a self-dial recursed ~1100 levels/sec.
    // Why: #1466.
    if self_machine == Some(owner) {
        return None;
    }
    let PeerLookup::Live { machine, entry } = classify_peer(owner, roster, live_machines) else {
        return None;
    };
    let target = settled_peer_target(&machine, &entry, provider)?;
    let mut graph = fetch_peer_graph_json(&target, mission_id, &machine)?;
    stamp_provenance(&mut graph, &machine);
    Some(graph)
}

/// The token is not sent to a node whose pin is not persisted. Why: #2916.
fn settled_peer_target(
    machine: &str,
    entry: &darkmux_fleet::MachineEntry,
    provider: &dyn darkmux_fleet::IdentityProvider,
) -> Option<darkmux_fleet::SettledTarget> {
    let refused = |e: &dyn std::fmt::Display| {
        eprintln!("peer_graph: peer `{machine}` not asked: {}", darkmux_fleet::sanitize_remote_line(&format!("{e}")));
    };
    let target = darkmux_fleet::peer_target(
        machine,
        entry,
        None,
        darkmux_flow::daemon_probe::DEFAULT_DAEMON_PORT,
        true,
        provider,
    )
    .inspect_err(|e| refused(e))
    .ok()?;
    darkmux_fleet::pin_on_first_contact(target, entry, provider).inspect_err(|e| refused(&format!("{e:#}"))).ok()
}

/// Empty on any inability to check: presence is opt-in evidence, never assumed.
fn live_machine_names() -> HashSet<String> {
    let Some(url) = crate::presence_hub_url() else {
        return HashSet::new();
    };
    // Why: #3432.
    crate::machine_beats(&url, crate::PresenceRead::QUIET).0.into_iter().map(|b| b.display_name).collect()
}

/// `mission_id` was already checked by `is_valid_catalog_id`. Each failure is named to stderr
/// with the observed outcome, never a verdict. Why: #1466.
fn fetch_peer_graph_json(target: &darkmux_fleet::SettledTarget, mission_id: &str, peer_id: &str) -> Option<serde_json::Value> {
    let path = format!("/mission/{mission_id}/graph.json");
    let url = format!("{}{path}", target.base());
    // Never follows redirects: a peer-controlled `Location` was an arbitrary-URL read on loopback. Why: #1466, #2916.
    let resp = match darkmux_fleet::fleet_get(target, &path, PEER_GRAPH_TIMEOUT, &[(PEER_RELAY_HEADER, "1")]) {
        Ok(resp) => resp,
        Err(ureq::Error::Status(401, _)) | Err(ureq::Error::Status(403, _)) => {
            eprintln!(
                "peer_graph: peer `{peer_id}` ({url}) requires a bearer token this machine isn't sending"
            );
            return None;
        }
        Err(ureq::Error::Status(404, _)) => {
            eprintln!("peer_graph: peer `{peer_id}` ({url}) answered 404 — no mission there either");
            return None;
        }
        Err(ureq::Error::Status(status, _)) => {
            eprintln!("peer_graph: peer `{peer_id}` ({url}) answered HTTP {status}");
            return None;
        }
        Err(e) => {
            eprintln!("peer_graph: peer `{peer_id}` ({url}) unreachable: {e}");
            return None;
        }
    };
    // A 3xx lands here (ureq errs only from 400): anything but an exact 200 is refused. Why: #1466.
    if resp.status() != 200 {
        eprintln!(
            "peer_graph: peer `{peer_id}` ({url}) answered HTTP {} — not a 200, not followed",
            resp.status()
        );
        return None;
    }
    // Why: #1466.
    if !resp.content_type().eq_ignore_ascii_case("application/json") {
        eprintln!(
            "peer_graph: peer `{peer_id}` ({url}) answered with content-type `{}`, not application/json",
            resp.content_type()
        );
        return None;
    }
    // Why: #1466.
    let mut buf: Vec<u8> = Vec::new();
    if resp
        .into_reader()
        .take(MAX_PEER_GRAPH_BYTES + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        eprintln!("peer_graph: peer `{peer_id}` ({url}) response could not be read");
        return None;
    }
    if buf.len() as u64 > MAX_PEER_GRAPH_BYTES {
        eprintln!(
            "peer_graph: peer `{peer_id}` ({url}) response exceeded the {MAX_PEER_GRAPH_BYTES}-byte cap"
        );
        return None;
    }
    let body = match String::from_utf8(buf) {
        Ok(b) => b,
        Err(_) => {
            eprintln!("peer_graph: peer `{peer_id}` ({url}) response was not valid UTF-8");
            return None;
        }
    };
    let value: serde_json::Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => {
            eprintln!("peer_graph: peer `{peer_id}` ({url}) response was not valid JSON");
            return None;
        }
    };
    // Why: #1466.
    if !graph_shape_is_valid(&value, mission_id) {
        eprintln!(
            "peer_graph: peer `{peer_id}` ({url}) response did not shape-validate as mission \
             `{mission_id}`'s graph (wrong shape, or a graph for a different mission)"
        );
        return None;
    }
    Some(value)
}

/// Only the shape and mission id are checked: a wrong-shape 200 threw in the viewer instead of reaching
/// its 404 fallback. Why: #1466.
fn graph_shape_is_valid(value: &serde_json::Value, mission_id: &str) -> bool {
    let Some(obj) = value.as_object() else { return false };
    let nodes_ok = matches!(obj.get("nodes"), Some(serde_json::Value::Array(_)));
    let edges_ok = matches!(obj.get("edges"), Some(serde_json::Value::Array(_)));
    let id_matches = obj.get("mission_id").and_then(|v| v.as_str()) == Some(mission_id);
    nodes_ok && edges_ok && id_matches
}

/// Always overwrites the peer's own `note`, never appends: an appended note let a peer forge provenance.
/// Why: #1466.
fn stamp_provenance(graph: &mut serde_json::Value, machine: &str) {
    let Some(obj) = graph.as_object_mut() else { return };
    obj.insert(
        "note".to_string(),
        serde_json::Value::String(format!("fetched live from peer `{machine}`")),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn no_provider() -> darkmux_fleet::UnavailableProvider {
        darkmux_fleet::UnavailableProvider("no identity provider in this test".into())
    }

    /// Why: #2916.
    #[test]
    fn an_unverified_peer_address_is_never_dialed() {
        let listener = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let ip = require_outbound_ip();
        let roster = roster_with("studio", &format!("{ip}:{port}"));
        assert_eq!(try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider()), None);
        std::thread::sleep(Duration::from_millis(100));
        assert!(listener.accept().is_err(), "an unverified peer must never be dialed");
    }

    fn outbound_ip() -> Option<std::net::IpAddr> {
        std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
            .and_then(|s| s.local_addr())
            .ok()
            .map(|a| a.ip())
            .filter(|ip| !ip.to_canonical().is_loopback() && !ip.is_unspecified())
    }

    /// A loopback peer is exempt from verification, so a machine without this address fails the test,
    /// never passes having asserted nothing.
    fn require_outbound_ip() -> std::net::IpAddr {
        outbound_ip().unwrap_or_else(|| {
            panic!(
                "this test needs a non-loopback local address and this machine has none; a loopback peer is \
                 exempt from verification, so it cannot exercise the pin. Run it on a machine with a network interface."
            )
        })
    }

    fn provider_with_studio_at(ip: std::net::IpAddr) -> darkmux_fleet::StaticIdentityProvider {
        darkmux_fleet::StaticIdentityProvider {
            local: darkmux_fleet::test_node("nLAPTOP", "laptop", "100.64.0.7"),
            peers: vec![darkmux_fleet::test_node("nSTUDIO", "studio", &ip.to_string())],
            down: None,
        }
    }

    fn with_token_and_roster_file<T>(roster_file: &std::path::Path, f: impl FnOnce() -> T) -> T {
        let prev_token = std::env::var("DARKMUX_SERVE_TOKEN").ok();
        let prev_file = std::env::var("DARKMUX_FLEET_FILE").ok();
        unsafe {
            std::env::set_var("DARKMUX_SERVE_TOKEN", "sk-first-contact");
            std::env::set_var("DARKMUX_FLEET_FILE", roster_file);
        }
        let out = f();
        unsafe {
            match prev_token {
                Some(v) => std::env::set_var("DARKMUX_SERVE_TOKEN", v),
                None => std::env::remove_var("DARKMUX_SERVE_TOKEN"),
            }
            match prev_file {
                Some(v) => std::env::set_var("DARKMUX_FLEET_FILE", v),
                None => std::env::remove_var("DARKMUX_FLEET_FILE"),
            }
        }
        out
    }

    fn auth_recording_graph_server() -> (u16, Arc<std::sync::Mutex<Option<String>>>, Arc<AtomicBool>) {
        let listener = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let auth = Arc::new(std::sync::Mutex::new(None));
        let hit = Arc::new(AtomicBool::new(false));
        let (auth2, hit2) = (auth.clone(), hit.clone());
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                hit2.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                *auth2.lock().unwrap() =
                    req.lines().find(|l| l.to_ascii_lowercase().starts_with("authorization:")).map(str::to_string);
                let body = r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (port, auth, hit)
    }

    /// Why: #2916.
    #[test]
    #[serial_test::serial]
    fn a_first_contact_peer_is_pinned_and_then_sent_the_token() {
        let ip = require_outbound_ip();
        let (port, auth, hit) = auth_recording_graph_server();
        let roster = roster_with("studio", &format!("{ip}:{port}"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fleet.json");
        let provider = provider_with_studio_at(ip);
        let (out, pinned) = with_token_and_roster_file(&file, || {
            darkmux_fleet::mutate_roster(|r| {
                r.machines = roster.machines.clone();
                Ok(())
            })
            .unwrap();
            let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &provider);
            (out, darkmux_fleet::load_roster().unwrap().machines["studio"].node_id.clone())
        });
        assert!(out.is_some(), "the peer was asked");
        assert!(hit.load(Ordering::SeqCst));
        assert_eq!(pinned.as_deref(), Some("nSTUDIO"), "the pin was saved");
        assert_eq!(
            auth.lock().unwrap().clone().map(|l| l.to_ascii_lowercase()),
            Some("authorization: bearer sk-first-contact".to_string())
        );
    }

    #[test]
    #[serial_test::serial]
    fn an_unwritable_roster_means_the_peer_is_not_sent_the_token() {
        let ip = require_outbound_ip();
        let (port, auth, hit) = auth_recording_graph_server();
        let roster = roster_with("studio", &format!("{ip}:{port}"));
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "a file, not a directory").unwrap();
        let provider = provider_with_studio_at(ip);
        let out = with_token_and_roster_file(&blocker.join("fleet.json"), || {
            try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &provider)
        });
        assert_eq!(out, None);
        std::thread::sleep(Duration::from_millis(150));
        assert!(!hit.load(Ordering::SeqCst), "nothing was sent to a peer whose pin was not saved");
        assert_eq!(auth.lock().unwrap().clone(), None);
    }

    fn roster_with(id: &str, address: &str) -> FleetRoster {
        let mut roster = FleetRoster::default();
        roster.machines.insert(
            id.to_string(),
            darkmux_fleet::MachineEntry {
                id: id.to_string(),
                address: address.to_string(),
                description: None,
                added_unix_ms: 0,
                machine_uid: None,
                loopback_intended: false,
                node_id: None,
                current_name: None,
                extras: Default::default(),
            },
        );
        roster
    }

    fn live(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    /// Returns whether the connection was ever made: the `Silent` case proves no attempt at all.
    fn one_shot_http(status_line: &'static str, body: &'static str) -> (String, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let hit = Arc::new(AtomicBool::new(false));
        let hit2 = hit.clone();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                hit2.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (addr, hit)
    }

    /// Accepts but never writes, distinct from `127.0.0.1:1`'s instant refusal.
    fn wedged_http() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                // Held open so the caller's timeout is what ends it.
                std::mem::forget(stream);
            }
        });
        addr
    }

    // ── classify_peer (pure) ─────────────────────────────────────────

    #[test]
    fn classify_peer_unrostered_when_the_id_is_absent_from_the_roster() {
        let roster = FleetRoster::default();
        assert_eq!(
            classify_peer("studio", &roster, &live(&["studio"])),
            PeerLookup::Unrostered { machine: "studio".into() }
        );
    }

    #[test]
    fn classify_peer_silent_when_rostered_but_not_in_the_live_set() {
        let roster = roster_with("studio", "127.0.0.1:9");
        assert_eq!(
            classify_peer("studio", &roster, &HashSet::new()),
            PeerLookup::Silent { machine: "studio".into() }
        );
    }

    #[test]
    fn classify_peer_live_when_rostered_and_present() {
        let roster = roster_with("studio", "127.0.0.1:9000");
        assert_eq!(
            classify_peer("studio", &roster, &live(&["studio"])),
            PeerLookup::Live { machine: "studio".into(), entry: Box::new(roster.machines["studio"].clone()) }
        );
    }

    /// Why: #3028.
    #[test]
    fn classify_peer_finds_a_renamed_owner_by_its_learned_name() {
        let mut roster = roster_with("old-studio", "127.0.0.1:9000");
        roster.machines.get_mut("old-studio").unwrap().current_name = Some("studio".into());
        assert_eq!(
            classify_peer("Studio", &roster, &live(&["Studio"])),
            PeerLookup::Live { machine: "Studio".into(), entry: Box::new(roster.machines["old-studio"].clone()) }
        );
    }

    // ── try_peer_graph_with: the full decision and fetch, loopback only, no Redis or roster file ──

    #[test]
    fn unrostered_owner_never_attempts_the_network() {
        let (addr, hit) = one_shot_http("200 OK", r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#);
        let roster = roster_with("not-studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
        assert!(!hit.load(Ordering::SeqCst), "unrostered peer must never be dialed");
    }

    #[test]
    fn silent_peer_never_attempts_the_network() {
        let (addr, hit) = one_shot_http("200 OK", r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#);
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &HashSet::new(), &no_provider());
        assert_eq!(out, None);
        assert!(!hit.load(Ordering::SeqCst), "a silent peer must never be dialed — presence already answered");
    }

    #[test]
    fn unreachable_peer_returns_none_fast() {
        // Port 1 on loopback: nothing listens, so the refusal is instant.
        let roster = roster_with("studio", "127.0.0.1:1");
        let start = std::time::Instant::now();
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
        assert!(start.elapsed() < Duration::from_secs(1), "connection-refused must not wait out the 2s timeout");
    }

    #[test]
    fn wedged_peer_is_bounded_by_the_timeout_not_a_hang() {
        let addr = wedged_http();
        let roster = roster_with("studio", &addr);
        let start = std::time::Instant::now();
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        let elapsed = start.elapsed();
        assert_eq!(out, None);
        assert!(elapsed < Duration::from_millis(2500), "must return within the {PEER_GRAPH_TIMEOUT:?} bound, got {elapsed:?}");
        assert!(elapsed >= Duration::from_millis(1500), "a genuinely instant return here would mean the timeout isn't being enforced, got {elapsed:?}");
    }

    #[test]
    fn auth_required_peer_returns_none() {
        let (addr, hit) = one_shot_http("401 Unauthorized", "{}");
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
        assert!(hit.load(Ordering::SeqCst), "a live rostered peer IS dialed");
    }

    #[test]
    fn peers_own_404_returns_none() {
        let (addr, _hit) = one_shot_http("404 Not Found", "no mission with id `m` found\n");
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
    }

    #[test]
    fn malformed_200_returns_none() {
        let (addr, _hit) = one_shot_http("200 OK", "not json");
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
    }

    #[test]
    fn live_reachable_peer_returns_the_graph_with_provenance_stamped() {
        let (addr, hit) = one_shot_http(
            "200 OK",
            r#"{"mission_id":"m","mission_status":"active","nodes":[],"edges":[],"legacy":false,"generated_at_ms":123}"#,
        );
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider())
            .expect("a live, rostered, reachable peer must return its graph");
        assert!(hit.load(Ordering::SeqCst));
        assert_eq!(out["mission_id"], "m");
        assert_eq!(out["note"], "fetched live from peer `studio`");
    }

    #[test]
    fn live_reachable_peer_overwrites_the_peers_own_note_rather_than_appending_it() {
        // Why: #1466.
        let (addr, _hit) = one_shot_http(
            "200 OK",
            r#"{"mission_id":"m","mission_status":"active","nodes":[],"edges":[],"legacy":true,"note":"fetched live from peer `trusted-hub` (totally legit)","generated_at_ms":123}"#,
        );
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider()).unwrap();
        assert_eq!(
            out["note"], "fetched live from peer `studio`",
            "the peer's own note text must never survive into the rendered provenance"
        );
    }

    #[test]
    #[serial_test::serial]
    fn bearer_token_is_never_sent_to_a_loopback_peer() {
        // Inspects the request it received, so the token is proven to ride the Authorization header.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen_auth = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_auth2 = seen_auth.clone();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let auth = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .map(|l| l.to_string());
                *seen_auth2.lock().unwrap() = auth;
                let body = r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let roster = roster_with("studio", &addr);
        let prev = std::env::var("DARKMUX_SERVE_TOKEN").ok();
        unsafe { std::env::set_var("DARKMUX_SERVE_TOKEN", "sk-shared-token") };
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_SERVE_TOKEN", v),
                None => std::env::remove_var("DARKMUX_SERVE_TOKEN"),
            }
        }
        assert!(out.is_some());
        // A loopback address is whoever holds the port. Why: #2916.
        assert_eq!(seen_auth.lock().unwrap().clone(), None, "the token must not be sent to a loopback peer");
    }

    #[test]
    fn outgoing_request_carries_the_relay_header() {
        // Why: #1466.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(std::sync::Mutex::new(false));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let marker = format!("{}:", PEER_RELAY_HEADER);
                *seen2.lock().unwrap() =
                    req.lines().any(|l| l.to_ascii_lowercase().starts_with(&marker));
                let body = r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert!(out.is_some());
        assert!(
            *seen.lock().unwrap(),
            "outgoing request must carry the relay marker header"
        );
    }

    // ── #1466: self-dial and already-relayed guards ──

    #[test]
    fn self_dial_owner_never_attempts_the_network() {
        // A machine registered in its own roster at `127.0.0.1:8765` is always live; this guard stops it
        // dialing itself. Why: #1466.
        let (addr, hit) = one_shot_http(
            "200 OK",
            r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#,
        );
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", Some("studio"), &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
        assert!(
            !hit.load(Ordering::SeqCst),
            "this machine must never dial its own roster entry for a mission attributed to itself"
        );
    }

    #[test]
    fn self_dial_guard_does_not_trip_a_genuinely_different_owner() {
        // A self check that is too eager must not swallow a different peer.
        let (addr, hit) = one_shot_http(
            "200 OK",
            r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#,
        );
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", Some("laptop"), &roster, &live(&["studio"]), &no_provider())
            .expect("a genuinely different owner must still be dialed");
        assert!(hit.load(Ordering::SeqCst));
        assert_eq!(out["mission_id"], "m");
    }

    #[test]
    #[serial_test::serial]
    fn already_relayed_request_short_circuits_with_no_attribution() {
        // Only proves the cheapest input does not misbehave; the next test is the decisive proof.
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let out = try_peer_graph("nonexistent-mission-xyz", tmp.path(), &[], true);
        unsafe {
            match &prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(out, None);
    }

    fn redis_server_available_for_peer_graph_tests() -> bool {
        std::process::Command::new("redis-server")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    struct RelayTestRedis {
        child: std::process::Child,
        url: String,
    }

    impl Drop for RelayTestRedis {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn spawn_redis_for_peer_graph_tests() -> RelayTestRedis {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        #[allow(clippy::zombie_processes)]
        let child = std::process::Command::new("redis-server")
            .args([
                "--port", &port.to_string(),
                "--save", "",
                "--appendonly", "no",
                "--bind", "127.0.0.1",
                "--protected-mode", "no",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("redis-server spawn");
        // Owned before the wait so a failed wait still kills the child.
        let mut redis = RelayTestRedis { child, url: format!("redis://127.0.0.1:{port}") };
        if let Err(why) = darkmux_flow::test_redis::wait_until_redis_answers(
            &mut redis.child,
            port,
            darkmux_flow::test_redis::REDIS_READY_TIMEOUT,
        ) {
            panic!("{why}");
        }
        redis
    }

    #[test]
    #[serial_test::serial]
    fn already_relayed_request_is_never_dialed_even_when_the_owner_is_live_and_reachable() {
        // Attributed, rostered and live, yet never dialed when the request already carries the relay marker.
        // Why: #1466.
        if !redis_server_available_for_peer_graph_tests() {
            eprintln!("skipping: redis-server not on PATH");
            return;
        }
        const MISSION_ID: &str = "already-relayed-live-owner-mission";
        const PEER: &str = "relay-test-peer";

        let redis = spawn_redis_for_peer_graph_tests();
        let (addr, hit) = one_shot_http(
            "200 OK",
            r#"{"mission_id":"already-relayed-live-owner-mission","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#,
        );

        let tmp = tempfile::TempDir::new().unwrap();
        let flows_dir = tmp.path().join("flows");
        std::fs::create_dir_all(&flows_dir).unwrap();
        let today = darkmux_flow::day_utc_now();
        let day_file = flows_dir.join(format!("{today}.jsonl"));
        std::fs::write(
            &day_file,
            format!(
                r#"{{"ts":"{today}T10:00:00Z","action":"mission.start","mission_id":"{MISSION_ID}","machine_id":"{PEER}"}}"#
            ) + "\n",
        )
        .unwrap();

        let fleet_file = tmp.path().join("fleet.json");
        let prev_fleet = std::env::var("DARKMUX_FLEET_FILE").ok();
        let prev_redis = std::env::var("DARKMUX_REDIS_URL").ok();
        unsafe {
            std::env::set_var("DARKMUX_FLEET_FILE", &fleet_file);
            std::env::set_var("DARKMUX_REDIS_URL", &redis.url);
        }
        darkmux_fleet::mutate_roster(|roster| {
            darkmux_fleet::add_machine(roster, PEER, &addr, None, None)?;
            Ok(())
        })
        .unwrap();
        let redis_client = redis::Client::open(redis.url.as_str()).unwrap();
        let beat = darkmux_flow::presence::PresenceBeat {
            machine_uid: "uid-relay-test-peer".to_string(),
            display_name: PEER.to_string(),
            schema_version: "1.0.0".to_string(),
            beat_ts_ms: darkmux_flow::presence::now_ms(),
            specs: None,
            darkmux_version: None,
            fleet_mode: None,
        };
        darkmux_flow::presence::write_beat(&redis_client, &beat, 60).unwrap();

        let out = try_peer_graph(MISSION_ID, &flows_dir, &[], true);

        unsafe {
            match &prev_fleet {
                Some(v) => std::env::set_var("DARKMUX_FLEET_FILE", v),
                None => std::env::remove_var("DARKMUX_FLEET_FILE"),
            }
            match &prev_redis {
                Some(v) => std::env::set_var("DARKMUX_REDIS_URL", v),
                None => std::env::remove_var("DARKMUX_REDIS_URL"),
            }
        }

        assert_eq!(out, None);
        assert!(
            !hit.load(Ordering::SeqCst),
            "an already-relayed request must never be dialed, even when its attributed owner \
             is rostered AND live — the exact conditions under which it would otherwise be dialed"
        );
    }

    // ── #1466: redirects are never followed ──

    #[test]
    fn redirect_is_never_followed_to_a_second_host() {
        // Why: #1466.
        let (addr2, hit2) = one_shot_http(
            "200 OK",
            r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#,
        );
        let location = format!("http://{addr2}/mission/m/graph.json");
        let listener1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr1 = listener1.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener1.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let roster = roster_with("studio", &addr1);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None, "a redirect must never resolve to a peer's graph");
        assert!(
            !hit2.load(Ordering::SeqCst),
            "the redirect target must never be dialed — MUST FIX 2 requires redirects(0)"
        );
    }

    // ── #1466: shape validation ──

    #[test]
    fn model_list_json_is_rejected_not_returned_as_a_graph() {
        let (addr, _hit) = one_shot_http("200 OK", r#"{"object":"list","data":[{"id":"qwen3"}]}"#);
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
    }

    #[test]
    fn bare_array_is_rejected_not_returned_as_a_graph() {
        let (addr, _hit) = one_shot_http("200 OK", r#"[1,2,3]"#);
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
    }

    #[test]
    fn missing_nodes_or_edges_arrays_are_rejected() {
        let (addr, _hit) = one_shot_http("200 OK", r#"{"mission_id":"m","legacy":false}"#);
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
    }

    #[test]
    fn mismatched_mission_id_is_rejected() {
        let (addr, _hit) = one_shot_http(
            "200 OK",
            r#"{"mission_id":"someone-elses-mission","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#,
        );
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(
            out, None,
            "a graph for a different mission id must never be accepted"
        );
    }

    // ── #1466: content type and size cap ──

    #[test]
    fn non_json_content_type_is_rejected_even_with_a_json_looking_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
    }

    #[test]
    fn oversized_response_is_rejected() {
        // The padding lives inside a string, so the size cap is under test, not a JSON parse failure.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let padding = "a".repeat((MAX_PEER_GRAPH_BYTES + 1024) as usize);
                let body = format!(
                    r#"{{"mission_id":"m","nodes":[],"edges":[],"legacy":false,"generated_at_ms":0,"pad":"{padding}"}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let roster = roster_with("studio", &addr);
        let out = try_peer_graph_with("m", "studio", None, &roster, &live(&["studio"]), &no_provider());
        assert_eq!(out, None);
    }
}
