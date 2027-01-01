//! Carries the runtime's bytes to a model endpoint on another machine, for a sandbox that reaches only this one.
//! Why: #3312.

use anyhow::{Context, Result};
use darkmux_platform::Platform;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A run has two clients, each with one call at a time and a few idle connections.
const MAX_CARRIED: usize = 16;
/// How long a connection waits for its sandbox's launcher to be known.
const LAUNCH_BOUND: Duration = Duration::from_secs(5);

/// Of `(the caller's end, the relay's)`: whether it may pass.
type Admits = Arc<dyn Fn(SocketAddr, SocketAddr) -> bool + Send + Sync>;

/// One run's relays, held until the run ends.
#[derive(Default)]
pub(crate) struct Relays {
    all: Vec<EndpointRelay>,
    launcher: Arc<OnceLock<u32>>,
    notices: Option<tempfile::TempDir>,
}

/// What the sandbox is given of them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Given {
    /// `(host:port, relay port)`.
    pub ports: Vec<(String, u16)>,
    /// Holds a file named by a relay's port while that relay cannot reach its endpoint, saying why.
    pub notices: Option<PathBuf>,
}

impl Relays {
    pub(crate) fn to(endpoints: &[String]) -> Result<Self> {
        if endpoints.is_empty() {
            return Ok(Self::default());
        }
        let (launcher, notices) = (Arc::new(OnceLock::new()), tempfile::tempdir().context("making the folder of the endpoints' notices")?);
        let admits = only_the_runtime_of(launcher.clone());
        let all = endpoints.iter().map(|to| EndpointRelay::start(to, admits.clone(), notices.path())).collect::<Result<_>>()?;
        Ok(Relays { all, launcher, notices: Some(notices) })
    }

    pub(crate) fn given(&self) -> Given {
        Given { ports: self.all.iter().map(|r| (r.to.clone(), r.port)).collect(), notices: self.notices.as_ref().map(|d| d.path().to_path_buf()) }
    }

    /// Nothing passes before this: the sandbox's launcher, as spawned.
    pub(crate) fn launched_by(&self, pid: u32) {
        let _ = self.launcher.set(pid);
    }
}

fn only_the_runtime_of(launcher: Arc<OnceLock<u32>>) -> Admits {
    Arc::new(move |caller, relay| known_within(&launcher, LAUNCH_BOUND).is_some_and(|pid| is_the_runtimes(darkmux_platform::current(), pid, caller, relay)))
}

fn known_within(launcher: &OnceLock<u32>, bound: Duration) -> Option<u32> {
    let started = Instant::now();
    while launcher.get().is_none() && started.elapsed() < bound {
        std::thread::sleep(Duration::from_millis(5));
    }
    launcher.get().copied()
}

/// The runtime is its launcher's own child. Every command of the model's is the runtime's, or an orphan the system took.
/// Why not a secret sent first: #3312 (the HTTP client has no such hook).
fn is_the_runtimes(platform: &dyn Platform, launcher: u32, caller: SocketAddr, relay: SocketAddr) -> bool {
    let children = platform.child_processes(launcher).unwrap_or_default();
    children.iter().any(|pid| platform.tcp_ends_held_by(*pid, relay).unwrap_or_default().contains(&caller))
}

/// Of one endpoint's `host:port`, TLS and all, while it is held. Unread: the key and the brief pass through as sent.
struct EndpointRelay {
    to: String,
    port: u16,
    stopped: Arc<AtomicBool>,
}

struct Endpoint {
    to: String,
    notice: PathBuf,
}

impl EndpointRelay {
    fn start(to: &str, admits: Admits, notices: &Path) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).with_context(|| format!("opening the way to the model endpoint {to}"))?;
        let port = listener.local_addr()?.port();
        let stopped = Arc::new(AtomicBool::new(false));
        let (seen, endpoint) = (stopped.clone(), Arc::new(Endpoint { to: to.to_string(), notice: notices.join(port.to_string()) }));
        std::thread::spawn(move || serve(&listener, &endpoint, &admits, &seen));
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

fn serve(listener: &TcpListener, endpoint: &Arc<Endpoint>, admits: &Admits, stopped: &AtomicBool) {
    let carried = Arc::new(AtomicUsize::new(0));
    for client in listener.incoming() {
        if stopped.load(Ordering::SeqCst) {
            return;
        }
        // Judged here, one at a time: what may not pass never holds more than one connection.
        let Some(client) = client.ok().filter(|c| may_pass(c, admits) && carried.load(Ordering::SeqCst) < MAX_CARRIED) else { continue };
        let (endpoint, held) = (endpoint.clone(), Held::one_more(&carried));
        std::thread::spawn(move || {
            carry(client, &endpoint);
            drop(held);
        });
    }
}

fn may_pass(client: &TcpStream, admits: &Admits) -> bool {
    matches!((client.peer_addr(), client.local_addr()), (Ok(caller), Ok(relay)) if admits(caller, relay))
}

struct Held(Arc<AtomicUsize>);

impl Held {
    fn one_more(carried: &Arc<AtomicUsize>) -> Self {
        carried.fetch_add(1, Ordering::SeqCst);
        Held(carried.clone())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn carry(client: TcpStream, endpoint: &Endpoint) {
    match connect(&endpoint.to) {
        Ok(server) => {
            let _ = std::fs::remove_file(&endpoint.notice);
            both_ways(client, server);
        }
        // Written before the connection closes, so the runtime finds it.
        Err(e) => {
            let _ = std::fs::write(&endpoint.notice, format!("the model endpoint {} cannot be reached: {e}", endpoint.to));
        }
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

/// An end of `from` is passed on as an end, and a break as a break: half an answer must not read as a whole one.
fn copy(mut from: TcpStream, mut to: TcpStream) {
    if std::io::copy(&mut from, &mut to).is_err() {
        break_off(&to);
        break_off(&from);
        return;
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// Its last close sends a reset. The shutdown ends the other direction's read.
fn break_off(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let now = libc::linger { l_onoff: 1, l_linger: 0 };
    let size = std::mem::size_of::<libc::linger>() as libc::socklen_t;
    // SAFETY: `now` is a live `linger` of the size given, and the borrowed socket is open.
    unsafe { libc::setsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, std::ptr::from_ref(&now).cast(), size) };
    let _ = stream.shutdown(Shutdown::Read);
}

#[cfg(test)]
#[path = "endpoint_relay_tests.rs"]
mod tests;
