//! The fleet roster and its reachability probes.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Matches `daemon_probe::PROBE_TIMEOUT_MS`, so a slow machine reads the same everywhere.
const REACHABILITY_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

/// For another machine's roster address with no port. Deliberately not this machine's `serve.port`, which
/// would quietly redirect traffic aimed at a peer. Why: #2765.
pub(crate) const DEFAULT_DAEMON_PORT: u16 = 8765;

/// The system resolver has no timeout, so a wedged DNS server could stall the probe: #255.
const DNS_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(2);

/// Hand-edited. Fields this binary does not know are kept in `extras` and written back. Why: #2924.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MachineEntry {
    /// The key the operator wrote; `current_name` is what the machine goes by now.
    pub id: String,

    /// Prefer the DNS name: a peer behind `tailscale serve` answers 404 to a bare IP (#1849).
    /// With no `:port`, 8765 is assumed.
    pub address: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Set on the first add and kept by later edits.
    pub added_unix_ms: u64,

    /// `None` means unknown identity, never equal to some name, and can be permanent: do not fall back to
    /// comparing ids. Why: #2768.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_uid: Option<String>,

    /// Added with `--allow-loopback` (a same-host test fleet), so doctor does not warn about it: #2924.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub loopback_intended: bool,

    /// The node this address reached when it was pinned; every token-bearing request checks it before anything
    /// is sent. Cleared when the address changes. Never printed. Why: #3016.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,

    /// What the peer's own card last said it goes by; `@<name>` resolves against this or `id`. Why: #3028.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_name: Option<String>,

    /// Fields this binary does not know, kept on every rewrite.
    #[serde(flatten)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// Operator-owned, hand-edited JSON. An empty roster is right for a single machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetRoster {
    /// Advisory: never read or checked, unlike the wire's `WORK_JOB_SCHEMA_VERSION`. Why: #590.
    #[serde(default = "default_roster_version")]
    pub version: String,

    /// A `BTreeMap`, so the file's key order is stable across edits.
    #[serde(default)]
    pub machines: BTreeMap<String, MachineEntry>,

    /// As [`MachineEntry::extras`]. Why: #3035.
    #[serde(flatten)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

impl Default for FleetRoster {
    fn default() -> Self {
        // Agrees with what serde gives a `{}`.
        Self {
            version: default_roster_version(),
            machines: BTreeMap::new(),
            extras: BTreeMap::new(),
        }
    }
}

fn default_roster_version() -> String {
    "2".to_string()
}

/// `DARKMUX_FLEET_FILE`, else `dirs.fleet_file`, else `<darkmux root>/fleet.json`.
pub fn roster_path() -> PathBuf {
    darkmux_types::config_access::fleet_file()
}

/// Empty when there is no file; an error when it does not parse.
pub fn load_roster() -> Result<FleetRoster> {
    let path = roster_path();
    if !path.exists() {
        return Ok(FleetRoster::default());
    }
    let bytes =
        fs::read(&path).with_context(|| format!("reading fleet roster from {}", path.display()))?;
    let roster: FleetRoster = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing fleet roster JSON at {}", path.display()))?;
    Ok(roster)
}

/// The whole load-modify-save holds a lock on `<roster>.lock`, so concurrent writers drop nothing: #255.
/// Unix only: elsewhere the race remains.
pub fn mutate_roster<F, T>(f: F) -> Result<T>
where
    F: FnOnce(&mut FleetRoster) -> Result<T>,
{
    let path = roster_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating fleet roster directory {}", parent.display()))?;
    }

    #[cfg(unix)]
    {
        // Open-coded, not `with_locked_file`, so it is visible that the lock outlives the atomic rename.
        let lock_path = path.with_extension("json.lock");
        let guard = darkmux_types::flock::lock_exclusive(&lock_path)?;

        let mut roster = load_roster()?;
        let result = f(&mut roster)?;
        save_roster(&roster)?;
        // Held until the atomic rename has landed.
        drop(guard);
        Ok(result)
    }

    #[cfg(not(unix))]
    {
        let mut roster = load_roster()?;
        let result = f(&mut roster)?;
        save_roster(&roster)?;
        Ok(result)
    }
}

/// Temp file, fsync, rename, directory fsync, so a power loss cannot lose the roster (#255). To change a
/// loaded roster use [`mutate_roster`]: two saves at once race on the temp path.
pub(crate) fn save_roster(roster: &FleetRoster) -> Result<()> {
    let path = roster_path();
    let parent = path.parent().map(|p| p.to_path_buf());
    if let Some(parent) = parent.as_ref() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating fleet roster directory {}", parent.display()))?;
    }
    let mut tmp = path.clone();
    tmp.set_extension("tmp");
    let json = serde_json::to_string_pretty(roster).context("serializing fleet roster")?;
    write_owner_only(&tmp, json.as_bytes())
        .with_context(|| format!("writing fleet roster temp file {}", tmp.display()))?;
    fs::rename(&tmp, &path)
        .with_context(|| format!("atomic-renaming {} → {}", tmp.display(), path.display()))?;
    if let Some(parent) = parent {
        fsync_dir(&parent)
            .with_context(|| format!("fsync parent directory {}", parent.display()))?;
    }
    Ok(())
}

/// Fsynced before the handle drops, so the caller's rename is durable.
fn write_owner_only(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("opening {} for owner-only write", path.display()))?;
        // `mode` applies only on creation, and a crashed save can leave the temp file behind.
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, perms)
            .with_context(|| format!("setting 0o600 on {}", path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("writing bytes to {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("fsync {}", path.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
    }
}

/// Makes a rename inside it durable. A no-op off Unix.
fn fsync_dir(dir: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        let f =
            fs::File::open(dir).with_context(|| format!("open dir {} for fsync", dir.display()))?;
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

/// Re-adding an id updates it. A `None` uid keeps the one on record for the same address, so a plain re-add
/// never erases it: a peer's hardware cannot be read from here. Why: #2768.
pub fn add_machine(
    roster: &mut FleetRoster,
    id: &str,
    address: &str,
    description: Option<&str>,
    uid: Option<&str>,
) -> Result<()> {
    if id.trim().is_empty() {
        return Err(anyhow!("machine id must be non-empty"));
    }
    // An id reaches argv from the console, so a flag-shaped one (`--all`) must never be stored: #3071.
    if let Some(problem) = darkmux_types::profile_address::machine_name_problem(id) {
        return Err(anyhow!("machine id {id:?} is not a legal machine name: {problem}"));
    }
    if address.trim().is_empty() {
        return Err(anyhow!("machine address must be non-empty"));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_else(|_| {
            // 0 doubles as a sentinel, so warn. Why: #906.
            eprintln!("darkmux: system clock is before the Unix epoch — stamping added_unix_ms=0");
            0
        });
    let existing = roster.machines.get(id);
    let existing_added_at = existing.map(|m| m.added_unix_ms);
    // What a card taught belongs to the address it was read at: #3028.
    let same_address = existing.filter(|m| m.address == address);
    let existing_uid = same_address.and_then(|m| m.machine_uid.clone());
    let existing_extras = existing.map(|m| m.extras.clone()).unwrap_or_default();
    // A pin belongs to the address it was made for.
    let existing_node = same_address.and_then(|m| m.node_id.clone());
    let entry = MachineEntry {
        id: id.to_string(),
        address: address.to_string(),
        description: description.map(String::from),
        added_unix_ms: existing_added_at.unwrap_or(now),
        machine_uid: uid.map(String::from).or(existing_uid),
        loopback_intended: false,
        node_id: existing_node,
        current_name: same_address.and_then(|m| m.current_name.clone()),
        extras: existing_extras,
    };
    roster.machines.insert(id.to_string(), entry);
    Ok(())
}

/// Ids only, never a learned name: `machine add` and `remove` edit the key the operator wrote. Two keys
/// differing only in case are an error, never a pick. Why: #2916.
pub fn find_machine_key(roster: &FleetRoster, name: &str) -> Result<Option<String>> {
    if roster.machines.contains_key(name) {
        return Ok(Some(name.to_string()));
    }
    let hits: Vec<&String> = roster.machines.keys().filter(|k| k.eq_ignore_ascii_case(name)).collect();
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        many => Err(anyhow!(
            "the roster has several entries for `{name}` differing only in case ({}); machine names \
             are case-insensitive, so remove all but one with `darkmux machine remove <exact name>`",
            many.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// The one resolver for a `@name` address, by id or learned name. Two entries answering to one name are an
/// error naming both, never a guess. Why: #3028.
pub fn find_machine<'a>(roster: &'a FleetRoster, name: &str) -> Result<Option<&'a MachineEntry>> {
    let by_id = find_machine_key(roster, name)?;
    let by_name: Vec<&String> = roster
        .machines
        .iter()
        .filter(|(k, e)| {
            Some(*k) != by_id.as_ref()
                && e.current_name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .map(|(k, _)| k)
        .collect();
    match (by_id, by_name.as_slice()) {
        (None, []) => Ok(None),
        (Some(id), []) => Ok(roster.machines.get(&id)),
        (None, [one]) => Ok(roster.machines.get(*one)),
        (id, others) => {
            let mut names: Vec<&str> = id.iter().map(String::as_str).collect();
            names.extend(others.iter().map(|k| k.as_str()));
            Err(anyhow!(
                "the roster has several entries that answer to `{name}` ({}); machine names are \
                 case-insensitive and an entry also answers to the name its machine goes by now, so \
                 remove the stale one with `darkmux machine remove <exact name>`",
                names.join(", ")
            ))
        }
    }
}

/// Bounded like every roster lookup; empty when it does not resolve.
pub fn resolve_host_addrs(address: &str) -> Vec<std::net::IpAddr> {
    let Some(host) = address_host(address) else { return Vec::new() };
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return vec![ip.to_canonical()];
    }
    use std::net::ToSocketAddrs;
    let (tx, rx) = std::sync::mpsc::channel();
    let q = format!("{host}:0");
    let _ = std::thread::Builder::new().name("darkmux-dns-resolve".into()).spawn(move || {
        let r: Vec<std::net::IpAddr> =
            q.to_socket_addrs().map(|it| it.map(|a| a.ip().to_canonical()).collect()).unwrap_or_default();
        let _ = tx.send(r);
    });
    let mut ips = rx.recv_timeout(DNS_RESOLUTION_TIMEOUT).unwrap_or_default();
    ips.dedup();
    ips
}

pub fn remove_machine(roster: &mut FleetRoster, id: &str) -> Option<MachineEntry> {
    roster.machines.remove(id)
}

/// Any error reads as unreachable.
pub fn probe_reachability(address: &str) -> ReachabilityResult {
    let parsed = parse_address(address);
    let socket_addr = match parsed {
        Ok(a) => a,
        Err(_) => {
            return ReachabilityResult {
                reachable: false,
                resolved_address: address.to_string(),
                elapsed_ms: 0,
                error: Some(format!("unparseable address: {address}")),
            };
        }
    };
    let start = std::time::Instant::now();
    let result = std::net::TcpStream::connect_timeout(&socket_addr, REACHABILITY_PROBE_TIMEOUT);
    let elapsed_ms = start.elapsed().as_millis() as u64;
    match result {
        Ok(_) => ReachabilityResult {
            reachable: true,
            resolved_address: socket_addr.to_string(),
            elapsed_ms,
            error: None,
        },
        Err(e) => ReachabilityResult {
            reachable: false,
            resolved_address: socket_addr.to_string(),
            elapsed_ms,
            error: Some(format!("{e}")),
        },
    }
}

/// Behind `tailscale serve` such an address answers 404 though the daemon is healthy, so a 404 can say so.
/// Loopback never goes through it, so it is excluded. Why: #1849.
pub fn address_host_is_bare_ip(address: &str) -> bool {
    let trimmed = address.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let without_scheme = without_scheme.trim_end_matches('/');
    // Parsed whole first: a bare v6 literal's colons would read as a port separator.
    let unbracketed = without_scheme
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(without_scheme);
    // An IP literal with a trailing dot is still that IP.
    let unbracketed = unbracketed.strip_suffix('.').unwrap_or(unbracketed);
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        return !ip.to_canonical().is_loopback();
    }
    match without_scheme.rsplit_once(':') {
        Some((host, _port)) => {
            let host = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            let host = host.strip_suffix('.').unwrap_or(host);
            host.parse::<std::net::IpAddr>()
                .map(|ip| !ip.to_canonical().is_loopback())
                .unwrap_or(false)
        }
        None => false,
    }
}

/// Other machines read a roster, and there such an address names the reader, not the entry. Why: #2924.
pub fn address_host_is_loopback(address: &str) -> bool {
    let trimmed = address.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let without_scheme = without_scheme.trim_end_matches('/');
    let unbracketed = without_scheme
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(without_scheme);
    let unbracketed = unbracketed.strip_suffix('.').unwrap_or(unbracketed);
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        return ip_reaches_only_reader(ip);
    }
    let host_is_local = |host: &str| {
        let host = host.strip_suffix('.').unwrap_or(host);
        if short_ipv4_reaches_only_reader(host) {
            return true;
        }
        let host = host.to_ascii_lowercase();
        host == "localhost" || host.ends_with(".localhost")
    };
    match without_scheme.rsplit_once(':') {
        Some((host, _port)) => {
            let host = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            let host = host.strip_suffix('.').unwrap_or(host);
            host.parse::<std::net::IpAddr>()
                .map(ip_reaches_only_reader)
                .unwrap_or_else(|_| host_is_local(host))
        }
        None => host_is_local(without_scheme),
    }
}

/// Loopback, the unspecified address (dialed, it reaches the local host), or either one v4-mapped in v6.
fn ip_reaches_only_reader(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
    }
}

/// The short forms the resolver accepts without DNS (`127.1`, `0`). Literal parsing only.
fn short_ipv4_reaches_only_reader(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() > 4 || parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    let Ok(nums) = parts.iter().map(|p| p.parse::<u32>()).collect::<Result<Vec<_>, _>>() else {
        return false;
    };
    (nums.len() >= 2 && nums[0] == 127) || nums.iter().all(|n| *n == 0)
}

/// The viewer daemon's port and scheme are dropped; the listener is this host on `fleet.listener.port`: #2916.
pub fn address_host(address: &str) -> Option<String> {
    let trimmed = address.trim();
    let rest = trimmed.split_once("://").map(|(_, r)| r).unwrap_or(trimmed);
    let rest = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(inner) = rest.strip_prefix('[') {
        inner.split(']').next().unwrap_or(inner)
    } else if rest.parse::<std::net::IpAddr>().is_ok() {
        // A bare v6 literal contains colons that are not a port separator.
        rest
    } else {
        rest.rsplit_once(':').map(|(h, _)| h).unwrap_or(rest)
    };
    let host = host.trim_end_matches('.');
    (!host.is_empty()).then(|| host.to_string())
}

/// A bare IP, `host:port` or a DNS name; the port defaults to `DEFAULT_DAEMON_PORT`.
pub(crate) fn parse_address(address: &str) -> Result<std::net::SocketAddr> {
    let trimmed = address.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty address"));
    }
    // Before any DNS: a bare v6 literal holds colons, so the default-port fallback below never fires: #1600.
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        return Ok(std::net::SocketAddr::new(ip, DEFAULT_DAEMON_PORT));
    }
    // Covers `host:port`, `ip:port` and `[v6]:port`.
    if let Some(a) = resolve_with_timeout(trimmed)? {
        return Ok(a);
    }
    // A DNS name with no port.
    if !trimmed.contains(':') {
        let with_port = format!("{trimmed}:{DEFAULT_DAEMON_PORT}");
        if let Some(a) = resolve_with_timeout(&with_port)? {
            return Ok(a);
        }
    }
    Err(anyhow!("could not resolve address: {address}"))
}

/// `Ok(None)`: no address, or not a `host:port`. On its own thread, since the resolver has no timeout: #255.
pub(crate) fn resolve_with_timeout(input: &str) -> Result<Option<std::net::SocketAddr>> {
    use std::net::ToSocketAddrs;
    use std::sync::mpsc;
    let owned = input.to_string();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("darkmux-dns-resolve".to_string())
        .spawn(move || {
            let result: Result<Option<std::net::SocketAddr>, std::io::Error> =
                owned.to_socket_addrs().map(|mut iter| iter.next());
            // The receiver may have timed out already.
            let _ = tx.send(result);
        })
        .map_err(|e| anyhow!("spawning DNS-resolution thread: {e}"))?;

    match rx.recv_timeout(DNS_RESOLUTION_TIMEOUT) {
        Ok(Ok(Some(addr))) => {
            let _ = handle.join();
            Ok(Some(addr))
        }
        Ok(Ok(None)) => {
            let _ = handle.join();
            Ok(None)
        }
        Ok(Err(e)) => {
            let _ = handle.join();
            // Not a `host:port` shape: the caller's default-port fallback runs.
            if e.kind() == std::io::ErrorKind::InvalidInput {
                Ok(None)
            } else {
                Err(anyhow!("DNS resolution failed for {input}: {e}"))
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // The thread is leaked until the OS resolver returns.
            Err(anyhow!(
                "DNS resolution timed out for {input} after {}ms — \
                 check resolver health (`scutil --dns` on macOS, \
                 `resolvectl status` on systemd Linux)",
                DNS_RESOLUTION_TIMEOUT.as_millis()
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(anyhow!(
            "DNS resolution thread panicked or exited without sending result for {input}"
        )),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReachabilityResult {
    pub reachable: bool,
    pub resolved_address: String,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

#[cfg(test)]
mod parse_address_tests {
    use super::*;

    /// Why: #1600.
    #[test]
    fn bare_ipv6_gets_the_default_port() {
        let a = parse_address("fd7a:115c:a1e0::1234").unwrap();
        assert_eq!(a.ip().to_string(), "fd7a:115c:a1e0::1234");
        assert_eq!(a.port(), DEFAULT_DAEMON_PORT);
        let l = parse_address("::1").unwrap();
        assert_eq!(l.port(), DEFAULT_DAEMON_PORT);
    }

    #[test]
    fn bracketed_ipv6_without_port_is_normalized() {
        // Brackets without a port are noise, not an error.
        let a = parse_address("[fd7a:115c:a1e0::1234]").unwrap();
        assert_eq!(a.port(), DEFAULT_DAEMON_PORT);
    }

    #[test]
    fn bracketed_ipv6_with_port_keeps_its_port() {
        let a = parse_address("[fd7a:115c:a1e0::1234]:9999").unwrap();
        assert_eq!(a.port(), 9999);
    }

    #[test]
    fn bare_ipv4_and_ipv4_with_port_still_work() {
        let a = parse_address("100.64.0.2").unwrap();
        assert_eq!(a.port(), DEFAULT_DAEMON_PORT);
        let b = parse_address("100.64.0.2:8765").unwrap();
        assert_eq!(b.port(), 8765);
    }

    #[test]
    fn empty_address_errors() {
        assert!(parse_address("  ").is_err());
    }
}

#[cfg(test)]
mod address_host_is_bare_ip_tests {
    use super::*;

    #[test]
    fn bare_ipv4_is_a_bare_ip() {
        assert!(address_host_is_bare_ip("100.64.0.5"));
    }

    #[test]
    fn ipv4_with_port_is_a_bare_ip() {
        assert!(address_host_is_bare_ip("100.64.0.5:8765"));
    }

    #[test]
    fn an_ipv4_mapped_loopback_is_loopback_not_a_bare_ip() {
        assert!(!address_host_is_bare_ip("::ffff:127.0.0.1"));
        assert!(!address_host_is_bare_ip("[::ffff:127.0.0.1]:8765"));
        assert!(address_host_is_bare_ip("[::ffff:100.64.0.5]:8765"), "a mapped tailnet address is still bare");
    }

    #[test]
    fn bare_ipv6_is_a_bare_ip() {
        assert!(address_host_is_bare_ip("fd7a:115c:a1e0::1234"));
    }

    #[test]
    fn bracketed_ipv6_with_port_is_a_bare_ip() {
        assert!(address_host_is_bare_ip("[fd7a:115c:a1e0::1234]:9999"));
    }

    #[test]
    fn scheme_prefixed_ip_is_still_a_bare_ip() {
        assert!(address_host_is_bare_ip("http://100.64.0.5:8765"));
    }

    #[test]
    fn dns_name_is_not_a_bare_ip() {
        assert!(!address_host_is_bare_ip("studio"));
        assert!(!address_host_is_bare_ip("studio:8765"));
        assert!(!address_host_is_bare_ip("studio.tailnet.ts.net"));
        assert!(!address_host_is_bare_ip("studio.tailnet.ts.net:8765"));
        assert!(!address_host_is_bare_ip("http://studio.tailnet.ts.net:8765"));
    }

    // Why: #1849.
    #[test]
    fn loopback_ipv4_is_not_a_bare_ip() {
        assert!(!address_host_is_bare_ip("127.0.0.1"));
        assert!(!address_host_is_bare_ip("127.0.0.1:8765"));
        assert!(!address_host_is_bare_ip("http://127.0.0.1:8765"));
        // All of 127.0.0.0/8 is loopback.
        assert!(!address_host_is_bare_ip("127.5.5.5:8765"));
    }

    #[test]
    fn loopback_ipv6_is_not_a_bare_ip() {
        assert!(!address_host_is_bare_ip("::1"));
        assert!(!address_host_is_bare_ip("[::1]:8765"));
    }

    #[test]
    fn non_loopback_bare_ip_is_still_a_bare_ip_after_the_loopback_exclusion() {
        assert!(address_host_is_bare_ip("100.64.0.5"));
        assert!(address_host_is_bare_ip("100.64.0.5:8765"));
        assert!(address_host_is_bare_ip("fd7a:115c:a1e0::1234"));
    }

    #[test]
    fn trailing_dot_ip_is_still_a_bare_ip() {
        assert!(address_host_is_bare_ip("100.64.0.2."));
        assert!(address_host_is_bare_ip("100.64.0.2.:8765"));
    }
}

#[cfg(test)]
mod address_host_is_loopback_tests {
    use super::*;

    #[test]
    fn bare_loopback_v4_is_loopback() {
        assert!(address_host_is_loopback("127.0.0.1"));
        assert!(address_host_is_loopback("127.0.0.1:8765"));
        assert!(address_host_is_loopback("http://127.0.0.1:8765"));
        assert!(address_host_is_loopback("127.5.5.5:8765"));
    }

    #[test]
    fn loopback_v6_is_loopback() {
        assert!(address_host_is_loopback("::1"));
        assert!(address_host_is_loopback("[::1]:8765"));
    }

    #[test]
    fn non_loopback_bare_ip_is_not_loopback() {
        assert!(!address_host_is_loopback("100.64.0.5"));
        assert!(!address_host_is_loopback("100.64.0.5:8765"));
        assert!(!address_host_is_loopback("fd7a:115c:a1e0::1234"));
    }

    #[test]
    fn a_peer_dns_name_is_not_loopback() {
        assert!(!address_host_is_loopback("studio"));
        assert!(!address_host_is_loopback("studio.tailnet.ts.net:8765"));
        assert!(!address_host_is_loopback("mylocalhost.example"));
    }

    // Why: #2924.
    #[test]
    fn localhost_names_are_loopback() {
        assert!(address_host_is_loopback("localhost"));
        assert!(address_host_is_loopback("localhost:8765"));
        assert!(address_host_is_loopback("http://LocalHost:8765/"));
        assert!(address_host_is_loopback("localhost."));
        assert!(address_host_is_loopback("studio.localhost:8765"));
    }

    // Why: #2924.
    #[test]
    fn unspecified_mapped_and_short_loopback_literals_are_loopback() {
        for a in [
            "0.0.0.0", "0.0.0.0:8765", "[::]:8765", "::",
            "::ffff:127.0.0.1", "[::ffff:127.0.0.1]:8765", "[::ffff:0.0.0.0]:8765",
            "127.1", "127.1:8765", "127.0.1", "http://127.1:8765/",
            "0", "0:8765",
        ] {
            assert!(address_host_is_loopback(a), "{a} must read as loopback");
        }
        for a in ["::ffff:100.64.0.2", "[::ffff:100.64.0.2]:8765", "128.1", "10.1", "1270.0.0.1", "127.example.com", "127", "0.1", "0.0.0.1:8765"] {
            assert!(!address_host_is_loopback(a), "{a} must not read as loopback");
        }
    }

    #[test]
    fn trailing_dot_loopback_ip_is_still_loopback() {
        assert!(address_host_is_loopback("127.0.0.1."));
        assert!(address_host_is_loopback("127.0.0.1.:8765"));
    }
}

#[cfg(test)]
mod machine_id_shape_tests {
    use super::*;

    /// Why: #3071.
    #[test]
    fn add_machine_refuses_an_id_that_is_not_a_machine_name() {
        for bad in ["--all", "-x", "a b", "studio.local", "a/b"] {
            let mut r = FleetRoster::default();
            let err = add_machine(&mut r, bad, "host.tailnet.example", None, None).unwrap_err();
            assert!(format!("{err:#}").contains("not a legal machine name"), "{bad}: {err:#}");
            assert!(r.machines.is_empty(), "{bad} must not be stored");
        }
        let mut r = FleetRoster::default();
        add_machine(&mut r, "MacBook-Pro_2", "host.tailnet.example", None, None).unwrap();
    }
}
