//! Carries the runtime's bytes to a model endpoint on another machine, for a sandbox that reaches only this one.
//! Why: #3312.

use anyhow::{Context, Result};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Of one endpoint's `host:port`, TLS and all, while it is held. Unread: the key and the brief pass through as sent.
pub(crate) struct EndpointRelay {
    pub to: String,
    pub port: u16,
    stopped: Arc<AtomicBool>,
}

impl EndpointRelay {
    pub(crate) fn start(to: &str) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).with_context(|| format!("opening the way to the model endpoint {to}"))?;
        let port = listener.local_addr()?.port();
        let stopped = Arc::new(AtomicBool::new(false));
        let (seen, endpoint) = (stopped.clone(), to.to_string());
        std::thread::spawn(move || serve(&listener, &endpoint, &seen));
        Ok(EndpointRelay { to: to.to_string(), port, stopped })
    }
}

impl Drop for EndpointRelay {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        // Wakes the accept.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

fn serve(listener: &TcpListener, to: &str, stopped: &AtomicBool) {
    for client in listener.incoming() {
        if stopped.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(client) = client {
            let to = to.to_string();
            std::thread::spawn(move || carry(client, &to));
        }
    }
}

fn carry(client: TcpStream, to: &str) {
    match connect(to) {
        Ok(server) => both_ways(client, server),
        Err(e) => eprintln!("darkmux: the model endpoint {to} cannot be reached: {e}"),
    }
}

fn connect(to: &str) -> std::io::Result<TcpStream> {
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "its name has no address");
    for at in to.to_socket_addrs()? {
        match TcpStream::connect_timeout(&at, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn both_ways(client: TcpStream, server: TcpStream) {
    let _ = (client.set_nodelay(true), server.set_nodelay(true));
    let (Ok(from_client), Ok(to_server)) = (client.try_clone(), server.try_clone()) else { return };
    let sending = std::thread::spawn(move || copy(from_client, to_server));
    copy(server, client);
    let _ = sending.join();
}

/// An end of `from` is passed on, so a reply that ends with the connection ends there too.
fn copy(mut from: TcpStream, mut to: TcpStream) {
    let _ = std::io::copy(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_relay_carries_both_ways_and_ends_when_dropped() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = server.local_addr().unwrap().to_string();
        let relay = EndpointRelay::start(&to).unwrap();
        let echo = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            let mut said = String::new();
            s.read_to_string(&mut said).unwrap();
            s.write_all(format!("heard {said}").as_bytes()).unwrap();
        });
        let mut c = TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
        c.write_all(b"hello").unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        let mut back = String::new();
        c.read_to_string(&mut back).unwrap();
        echo.join().unwrap();
        assert_eq!(back, "heard hello");

        let port = relay.port;
        drop(relay);
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            TcpStream::connect(("127.0.0.1", port)).is_err()
        });
        assert!(gone, "the relay still listens after its run");
    }

    /// The runtime reads an ended connection as a transport error, so the run ends as an unreachable server does.
    #[test]
    fn an_endpoint_that_cannot_be_reached_ends_the_connection() {
        let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let relay = EndpointRelay::start(&free).unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", relay.port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut back = Vec::new();
        assert_eq!(c.read_to_end(&mut back).unwrap(), 0);
    }
}
