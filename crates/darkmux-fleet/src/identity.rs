//! Which machine is on the other end of a connection, as the overlay network says, never as the sender
//! writes. "No node there" and "cannot answer" both refuse: #2916.

use crate::overlay::first_line;
use anyhow::{anyhow, bail, Context, Result};
use std::net::IpAddr;
use std::time::Duration;

/// One token list for `config set`, help, doctor and this factory: #2947.
pub const KNOWN_IDENTITY_PROVIDERS: &[&str] =
    <darkmux_types::config::IdentityProvider as darkmux_types::config_enum::ConfigEnum>::TOKENS;

/// Past this a call counts as "cannot answer"; one measured 25-41 ms.
const PROVIDER_CALL_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeIdentity {
    /// What an allow-list entry matches on. Never printed: #2916.
    pub node_id: String,
    /// The first label of its DNS name, lowercased.
    pub name: String,
    /// Without the trailing dot.
    pub dns_name: Option<String>,
    /// The node's own claim, so it never identifies the node: see [`NodeIdentity::answers_to`].
    pub host_name: Option<String>,
    pub addresses: Vec<IpAddr>,
    /// `None` when the provider does not say (the local node, a whois answer).
    pub online: Option<bool>,
    /// Shown by `machine trust`, so the operator sees whose node they trusted.
    pub owner: Option<String>,
    /// `UserProfile.LoginName`, as reported. `client serve` checks a tailnet request's user against it: #3560.
    pub login: Option<String>,
}

impl NodeIdentity {
    /// Only the names the network assigns. The OS host name is left out on purpose: a node reports its own, so
    /// any node could claim another's. Why: #3952.
    pub fn answers_to(&self, query: &str) -> bool {
        let q = query.trim().trim_end_matches('.').to_ascii_lowercase();
        if q.is_empty() {
            return false;
        }
        self.name == q || self.dns_name.as_deref().map(str::to_ascii_lowercase).as_deref() == Some(q.as_str())
    }
}

impl NodeIdentity {
    pub fn is_host(&self, host: &str) -> bool {
        self.answers_to(host) || host.trim().parse::<IpAddr>().is_ok_and(|ip| self.addresses.contains(&ip))
    }
}

/// A provider that cannot answer is "no": a machine hosts it only on evidence. Why: #3022.
pub fn host_reaches_this_machine(host: &str, local_node: impl FnOnce() -> Option<NodeIdentity>) -> bool {
    crate::roster::address_host_is_loopback(host) || local_node().is_some_and(|node| node.is_host(host))
}

pub trait IdentityProvider: Send + Sync {
    fn provider_name(&self) -> &str;
    /// `Ok(None)`: no node on the overlay has that address. `Err`: the provider could not answer.
    fn identify(&self, peer: IpAddr) -> Result<Option<NodeIdentity>>;
    /// Its overlay addresses are what the submission listener binds.
    fn local_node(&self) -> Result<NodeIdentity>;
    /// This machine included.
    fn nodes(&self) -> Result<Vec<NodeIdentity>>;
}

/// `bin` is `fleet.identity.bin`. An unknown value is an error, and with no provider everything is refused.
pub fn provider_for(value: &str, bin: Option<&str>) -> Result<Box<dyn IdentityProvider>> {
    match value.trim().to_ascii_lowercase().as_str() {
        "tailscale" => {
            let bin = match bin {
                Some(b) => b.to_string(),
                None => crate::overlay::tool_path(),
            };
            Ok(Box::new(WhoisCli::new("tailscale", &bin)))
        }
        other => bail!(
            "unknown identity provider `{other}` (fleet.identity.provider): valid: {}",
            KNOWN_IDENTITY_PROVIDERS.join(", ")
        ),
    }
}

/// The preflight runs first, so a bad enum value is refused before any provider is built: #2947.
pub fn configured_provider() -> Result<Box<dyn IdentityProvider>> {
    darkmux_types::config_enum::preflight(darkmux_types::config_enum::Scope::FleetSubmission)?;
    let value = darkmux_types::config_access::fleet_identity_provider()?;
    let bin = darkmux_types::config_access::fleet_identity_bin();
    provider_for(value.as_str(), bin.as_deref())
}

/// The JSON field names it reads are the tool's own.
pub struct WhoisCli {
    provider: String,
    bin: String,
    timeout: Duration,
}

impl WhoisCli {
    pub fn new(provider: &str, bin: &str) -> Self {
        Self { provider: provider.to_string(), bin: bin.to_string(), timeout: PROVIDER_CALL_TIMEOUT }
    }

    /// For tests: macOS scans a freshly written executable on its first run, which can take seconds.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn run(&self, args: &[&str]) -> Result<(bool, Vec<u8>, String)> {
        run_with_timeout(&self.bin, args, self.timeout)
            .with_context(|| format!("running `{} {}`", self.bin, args.join(" ")))
    }

    fn status(&self) -> Result<(NodeIdentity, Vec<NodeIdentity>)> {
        let (ok, stdout, stderr) = self.run(&["status", "--json"])?;
        if !ok {
            bail!("`{} status --json` failed: {}", self.bin, first_line(&stderr));
        }
        parse_status_json(&stdout)
    }
}

impl IdentityProvider for WhoisCli {
    fn provider_name(&self) -> &str {
        &self.provider
    }

    fn identify(&self, peer: IpAddr) -> Result<Option<NodeIdentity>> {
        let peer = peer.to_canonical();
        let addr = peer.to_string();
        let (ok, stdout, stderr) = self.run(&["whois", "--json", &addr])?;
        if !ok {
            // The tool's wording for "no node has this address". Any other failure is "cannot answer", never "no".
            if stderr.to_ascii_lowercase().contains("not found") {
                return Ok(None);
            }
            bail!("`{} whois` failed: {}", self.bin, first_line(&stderr));
        }
        let node = parse_whois_json(&stdout)?;
        // An answer about some other address is no answer.
        if !node.addresses.contains(&peer) {
            bail!("the provider answered for a node that does not hold {addr}");
        }
        Ok(Some(node))
    }

    fn local_node(&self) -> Result<NodeIdentity> {
        Ok(self.status()?.0)
    }

    fn nodes(&self) -> Result<Vec<NodeIdentity>> {
        let (me, mut peers) = self.status()?;
        peers.insert(0, me);
        Ok(peers)
    }
}

fn run_with_timeout(bin: &str, args: &[&str], timeout: Duration) -> Result<(bool, Vec<u8>, String)> {
    crate::overlay::run_bounded(bin, args, timeout)
}

fn short_name(dns: &str) -> String {
    dns.trim_end_matches('.').split('.').next().unwrap_or("").to_ascii_lowercase()
}

fn parse_addr(s: &str) -> Option<IpAddr> {
    // whois reports prefixes (`100.64.0.1/32`), status bare addresses.
    s.split('/').next()?.parse::<IpAddr>().ok().map(|ip| ip.to_canonical())
}

fn str_field(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(str::to_string).filter(|s| !s.is_empty())
}

/// Parse `whois --json`: `{ "Node": { "StableID", "Name", "ComputedName",
/// "Addresses": ["<ip>/<bits>"], "Hostinfo": { "Hostname" } }, ... }`.
pub(crate) fn parse_whois_json(raw: &[u8]) -> Result<NodeIdentity> {
    let v: serde_json::Value = serde_json::from_slice(raw).context("parsing the provider's whois answer")?;
    let node = v.get("Node").ok_or_else(|| anyhow!("whois answer has no Node"))?;
    let node_id = str_field(node, "StableID").ok_or_else(|| anyhow!("whois answer has no stable node id"))?;
    let dns_name = str_field(node, "Name").map(|n| n.trim_end_matches('.').to_string());
    let name = dns_name
        .as_deref()
        .map(short_name)
        .filter(|s| !s.is_empty())
        .or_else(|| str_field(node, "ComputedName").map(|s| s.to_ascii_lowercase()))
        .ok_or_else(|| anyhow!("whois answer has no node name"))?;
    let addresses = node
        .get("Addresses")
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).filter_map(parse_addr).collect())
        .unwrap_or_default();
    let host_name = node.get("Hostinfo").and_then(|h| str_field(h, "Hostname"));
    let profile = v.get("UserProfile");
    let owner = profile.and_then(|u| str_field(u, "DisplayName").or_else(|| str_field(u, "LoginName")));
    let login = profile.and_then(|u| str_field(u, "LoginName"));
    Ok(NodeIdentity { node_id, name, dns_name, host_name, addresses, online: None, owner, login })
}

fn status_node(v: &serde_json::Value, users: Option<&serde_json::Value>) -> Option<NodeIdentity> {
    let node_id = str_field(v, "ID")?;
    let dns_name = str_field(v, "DNSName").map(|n| n.trim_end_matches('.').to_string());
    let host_name = str_field(v, "HostName");
    let name = dns_name
        .as_deref()
        .map(short_name)
        .filter(|s| !s.is_empty())
        .or_else(|| host_name.as_deref().map(|h| h.to_ascii_lowercase().replace(' ', "-")))?;
    let addresses = v
        .get("TailscaleIPs")
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).filter_map(parse_addr).collect())
        .unwrap_or_default();
    let online = v.get("Online").and_then(|o| o.as_bool());
    let user = v
        .get("UserID")
        .map(|id| id.to_string())
        .and_then(|id| users.and_then(|u| u.get(id.as_str())));
    let owner = user.and_then(|u| str_field(u, "DisplayName").or_else(|| str_field(u, "LoginName")));
    let login = user.and_then(|u| str_field(u, "LoginName"));
    Some(NodeIdentity { node_id, name, dns_name, host_name, addresses, online, owner, login })
}

/// `{ "BackendState", "Self": {..}, "Peer": { k: {..} } }`. A backend that is not running is an error.
pub(crate) fn parse_status_json(raw: &[u8]) -> Result<(NodeIdentity, Vec<NodeIdentity>)> {
    let v: serde_json::Value = serde_json::from_slice(raw).context("parsing the provider's status answer")?;
    if let Some(state) = v.get("BackendState").and_then(|s| s.as_str()) {
        if state != "Running" {
            bail!("the overlay network is not running on this machine (state: {state})");
        }
    }
    let users = v.get("User");
    let me = v
        .get("Self")
        .and_then(|n| status_node(n, users))
        .ok_or_else(|| anyhow!("the provider's status has no usable Self node"))?;
    let mut peers: Vec<NodeIdentity> = v
        .get("Peer")
        .and_then(|p| p.as_object())
        .map(|m| m.values().filter_map(|n| status_node(n, users)).collect())
        .unwrap_or_default();
    peers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((me, peers))
}

/// Answers every question with why it could not be built, so a caller that never asks (loopback) never fails.
pub struct UnavailableProvider(pub String);

impl IdentityProvider for UnavailableProvider {
    fn provider_name(&self) -> &str {
        "unavailable"
    }
    fn identify(&self, _peer: IpAddr) -> Result<Option<NodeIdentity>> {
        bail!("{}", self.0)
    }
    fn local_node(&self) -> Result<NodeIdentity> {
        bail!("{}", self.0)
    }
    fn nodes(&self) -> Result<Vec<NodeIdentity>> {
        bail!("{}", self.0)
    }
}

pub fn configured_provider_or_unavailable() -> Box<dyn IdentityProvider> {
    configured_provider().unwrap_or_else(|e| Box::new(UnavailableProvider(format!("{e:#}"))))
}

/// For tests only: no config value builds one.
#[cfg(any(test, feature = "test-support"))]
pub struct StaticIdentityProvider {
    pub local: NodeIdentity,
    pub peers: Vec<NodeIdentity>,
    /// The error every call fails with, when set.
    pub down: Option<String>,
}

#[cfg(any(test, feature = "test-support"))]
impl IdentityProvider for StaticIdentityProvider {
    fn provider_name(&self) -> &str {
        "static"
    }
    fn identify(&self, peer: IpAddr) -> Result<Option<NodeIdentity>> {
        if let Some(d) = &self.down {
            bail!("{d}");
        }
        let peer = peer.to_canonical();
        Ok(std::iter::once(&self.local)
            .chain(self.peers.iter())
            .find(|n| n.addresses.contains(&peer))
            .cloned())
    }
    fn local_node(&self) -> Result<NodeIdentity> {
        if let Some(d) = &self.down {
            bail!("{d}");
        }
        Ok(self.local.clone())
    }
    fn nodes(&self) -> Result<Vec<NodeIdentity>> {
        if let Some(d) = &self.down {
            bail!("{d}");
        }
        Ok(std::iter::once(self.local.clone()).chain(self.peers.iter().cloned()).collect())
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn test_node(node_id: &str, name: &str, addr: &str) -> NodeIdentity {
    NodeIdentity {
        node_id: node_id.to_string(),
        name: name.to_string(),
        dns_name: Some(format!("{name}.tailnet-example.ts.net")),
        host_name: None,
        addresses: vec![addr.parse().unwrap()],
        online: Some(true),
        owner: Some("operator".to_string()),
        login: None,
    }
}

#[cfg(test)]
mod tests {
    /// Why: #3022.
    #[test]
    fn a_redis_host_reaches_this_machine_only_on_evidence() {
        let me = || Some(test_node("n1", "hub", "100.64.0.1"));
        for own in ["127.0.0.1", "localhost", "::1", "hub", "HUB.tailnet-example.ts.net", "100.64.0.1"] {
            assert!(host_reaches_this_machine(own, me), "{own} reaches this machine");
        }
        for other in ["100.64.0.2", "studio", "studio.tailnet-example.ts.net", "hubby"] {
            assert!(!host_reaches_this_machine(other, me), "{other} is not this machine");
        }
        assert!(!host_reaches_this_machine("hub", || None), "an unidentifiable node is not evidence");
        assert!(host_reaches_this_machine("127.0.0.1", || panic!("loopback never asks the provider")));
    }

    /// Why: #2947.
    #[serial_test::serial]
    #[test]
    fn configured_provider_refuses_an_unregistered_provider_value() {
        let cfg = darkmux_types::config::DarkmuxConfig {
            fleet: Some(darkmux_types::config::FleetConfig {
                identity: Some(darkmux_types::config::FleetIdentityConfig {
                    provider: Some("zz-bad-provider".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let _g = darkmux_types::config_access::set_config_for_test(cfg);
        let err = match configured_provider() {
            Ok(_) => panic!("an unknown provider built a provider"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("fleet work submission: refusing to start: bad config"), "{err}");
        assert!(err.contains("`zz-bad-provider`") && err.contains("fleet.identity.provider"), "{err}");
        for t in KNOWN_IDENTITY_PROVIDERS {
            assert!(err.contains(t), "{err}");
        }
    }

    use super::*;

    const WHOIS: &str = r#"{"Node":{"ID":123,"StableID":"nSTABLE1","Name":"laptop.tailnet-example.ts.net.",
        "ComputedName":"laptop","Addresses":["100.64.0.7/32","fd7a:115c:a1e0::7/128"],
        "Hostinfo":{"Hostname":"MacBook Pro"}},"UserProfile":{"LoginName":"x"},"CapMap":{}}"#;

    const STATUS: &str = r#"{"BackendState":"Running",
        "Self":{"ID":"nSELF","DNSName":"studio.tailnet-example.ts.net.","HostName":"Studio",
                "TailscaleIPs":["100.64.0.2","fd7a:115c:a1e0::2"],"Online":true},
        "User":{"7":{"LoginName":"op@example.com","DisplayName":"Op Erator"}},
        "Peer":{"nodekey:a":{"ID":"nSTABLE1","UserID":7,"DNSName":"laptop.tailnet-example.ts.net.","HostName":"MacBook Pro",
                "TailscaleIPs":["100.64.0.7"],"Online":false},
                "nodekey:b":{"ID":"nPHONE","DNSName":"peer.tailnet-example.ts.net.","HostName":"phone","TailscaleIPs":["100.64.0.9"]}}}"#;

    #[test]
    fn whois_answer_parses_to_the_stable_id_and_short_name() {
        let n = parse_whois_json(WHOIS.as_bytes()).unwrap();
        assert_eq!(n.node_id, "nSTABLE1", "the STABLE id, not the numeric one");
        assert_eq!(n.name, "laptop");
        assert_eq!(n.dns_name.as_deref(), Some("laptop.tailnet-example.ts.net"));
        assert_eq!(n.host_name.as_deref(), Some("MacBook Pro"));
        assert!(n.addresses.contains(&"100.64.0.7".parse().unwrap()));
        assert!(n.addresses.contains(&"fd7a:115c:a1e0::7".parse().unwrap()));
        assert_eq!(n.login.as_deref(), Some("x"), "(#3560) the account's login name, exactly");
    }

    #[test]
    fn whois_answer_without_a_stable_id_is_an_error() {
        let raw = r#"{"Node":{"ID":1,"Name":"host.tailnet-example.ts.net.","Addresses":[]}}"#;
        assert!(parse_whois_json(raw.as_bytes()).is_err());
    }

    #[test]
    fn status_parses_self_and_peers() {
        let (me, peers) = parse_status_json(STATUS.as_bytes()).unwrap();
        assert_eq!(me.name, "studio");
        assert_eq!(me.addresses[0], "100.64.0.2".parse::<IpAddr>().unwrap());
        assert_eq!(peers.len(), 2);
        let mbp = peers.iter().find(|p| p.node_id == "nSTABLE1").unwrap();
        assert_eq!(mbp.online, Some(false));
        assert!(mbp.answers_to("laptop"));
        assert!(mbp.answers_to("LAPTOP"), "case-insensitively");
        assert!(!mbp.answers_to("MacBook Pro"), "never the self-reported OS host name");
        assert_eq!(mbp.owner.as_deref(), Some("Op Erator"), "the owner from the status's User map");
        assert_eq!(mbp.login.as_deref(), Some("op@example.com"), "(#3560) and its login name");
        assert_eq!(me.login, None, "a node whose user the status does not name has no login");
        assert!(mbp.answers_to("laptop.tailnet-example.ts.net."));
        assert!(!mbp.answers_to("lap"));
    }

    #[test]
    fn a_stopped_backend_is_an_error_not_an_empty_network() {
        let raw = r#"{"BackendState":"Stopped","Self":{"ID":"n","DNSName":"a.b.","TailscaleIPs":[]}}"#;
        let err = parse_status_json(raw.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("not running"), "{err}");
    }


    #[test]
    fn an_unknown_provider_value_builds_nothing() {
        let err = provider_for("wireguard-magic", None).err().unwrap();
        assert!(err.to_string().contains("unknown identity provider"), "{err}");
        assert!(provider_for("tailscale", None).is_ok());
        assert!(provider_for(" Tailscale ", None).is_ok(), "the value is compared trimmed and case-insensitively");
    }

    #[test]
    fn a_missing_tool_cannot_answer() {
        let p = WhoisCli::new("tailscale", "/nonexistent/darkmux-test-no-such-tool");
        assert!(p.identify("100.64.0.7".parse().unwrap()).is_err());
        assert!(p.local_node().is_err());
    }

    #[test]
    fn whois_not_found_is_none_and_other_failures_are_errors() {
        let dir = tempfile::TempDir::new().unwrap();
        let script = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p.to_string_lossy().into_owned()
        };
        let nf = script("nf", "echo '2026/09/27 01:05:12 peer not found' >&2; exit 1");
        assert_eq!(WhoisCli::new("t", &nf).with_timeout(Duration::from_secs(60)).identify("100.64.0.7".parse().unwrap()).unwrap(), None);
        let down = script("down", "echo 'failed to connect to local daemon' >&2; exit 1");
        assert!(WhoisCli::new("t", &down).with_timeout(Duration::from_secs(60)).identify("100.64.0.7".parse().unwrap()).is_err());
        let other = script("other", &format!("cat <<'EOF'\n{WHOIS}\nEOF"));
        assert!(WhoisCli::new("t", &other).with_timeout(Duration::from_secs(60)).identify("100.64.0.99".parse().unwrap()).is_err());
        assert_eq!(
            WhoisCli::new("t", &other).with_timeout(Duration::from_secs(60)).identify("100.64.0.7".parse().unwrap()).unwrap().unwrap().node_id,
            "nSTABLE1"
        );
        let hang = script("hang", "sleep 30");
        let start = std::time::Instant::now();
        let r = run_with_timeout(&hang, &[], Duration::from_millis(300));
        assert!(r.is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
