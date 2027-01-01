//! Where a sandbox that reaches only this machine dials a model endpoint elsewhere. Why: #3312.

use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};

/// `host:port=relay port` pairs, comma-separated; the host's darkmux carries each relay's bytes unread: #3312.
pub const RELAYS_ENV: &str = "DARKMUX_RUNTIME_ENDPOINT_RELAYS";

pub fn relayed(agent: ureq::AgentBuilder) -> ureq::AgentBuilder {
    match std::env::var(RELAYS_ENV) {
        Ok(relays) => agent.resolver(move |netloc: &str| address_of(&relays, netloc)),
        Err(_) => agent,
    }
}

fn address_of(relays: &str, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
    match relay_port(relays, netloc) {
        Some(port) => Ok(vec![(Ipv4Addr::LOCALHOST, port).into()]),
        None => netloc.to_socket_addrs().map(Iterator::collect),
    }
}

fn relay_port(relays: &str, netloc: &str) -> Option<u16> {
    let (host, port) = netloc.rsplit_once(':')?;
    let asked = format!("{}:{port}", host.strip_suffix('.').unwrap_or(host));
    relays.split(',').filter_map(|r| r.rsplit_once('=')).find(|(to, _)| to.eq_ignore_ascii_case(&asked))?.1.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_relayed_endpoint_is_dialed_here_and_any_other_as_named() {
        let relays = "api.example.com:443=5001,[2001:db8::1]:8080=5002";
        for (netloc, port) in [("api.example.com:443", 5001), ("API.example.com.:443", 5001), ("[2001:db8::1]:8080", 5002)] {
            assert_eq!(address_of(relays, netloc).unwrap(), [SocketAddr::from(([127, 0, 0, 1], port))], "{netloc}");
        }
        assert_eq!(address_of(relays, "127.0.0.1:443").unwrap(), [SocketAddr::from(([127, 0, 0, 1], 443))]);
        assert_eq!(relay_port(relays, "api.example.com:80"), None, "another port of the same host is not relayed");
    }

    /// Why: #3312. The request still names the endpoint: its server, and TLS, see the name the operator gave.
    #[test]
    #[serial_test::serial(endpoint_relays_env)]
    fn the_client_dials_the_relay_and_names_the_endpoint() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relays = format!("model.invalid:8080={}", server.local_addr().unwrap().port());
        let asked = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            let mut buf = [0; 4096];
            let n = s.read(&mut buf).unwrap();
            s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        unsafe { std::env::set_var(RELAYS_ENV, relays) };
        let client = crate::lmstudio::LmStudioClient::with_base_url("http://model.invalid:8080/v1");
        unsafe { std::env::remove_var(RELAYS_ENV) };
        let said = client.get_for_test("http://model.invalid:8080/v1/models");
        assert!(said.contains("503"), "{said}");
        assert!(asked.join().unwrap().contains("Host: model.invalid:8080\r\n"));
    }
}
