//! Bounded serving for every listener: caps per listener and per peer address, a header deadline, and a judged share of this
//! machine's slots that contained work cannot take. Why: #3658, #3666.

use crate::fleet_listener::{KeySlot, KeySlots};
use axum::extract::ConnectInfo;
use axum::Router;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

pub(crate) struct Admission {
    label: &'static str,
    max_conns: usize,
    permits: Arc<tokio::sync::Semaphore>,
    per_ip: Arc<KeySlots<IpAddr>>,
    /// This machine's connections before its next is judged first.
    open_share: usize,
    /// The fleet listener does not: it counts every peer address apart and reads nothing more on accept.
    judging: bool,
}

pub(crate) struct Slots {
    _conn: tokio::sync::OwnedSemaphorePermit,
    _ip: KeySlot<IpAddr>,
    held: Option<crate::local_peer::HeldEnd>,
}

/// Hold `slots` for as long as it is served.
pub(crate) struct Admitted {
    pub(crate) stream: tokio::net::TcpStream,
    pub(crate) peer: SocketAddr,
    pub(crate) slots: Slots,
    /// Read on accept only by a listener that judges.
    pub(crate) local: Option<SocketAddr>,
    pub(crate) judge_first: bool,
}

pub(crate) async fn stopped(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|v| *v).await;
}

impl Admission {
    pub(crate) fn new(label: &'static str, max_conns: usize, per_ip: usize) -> Self {
        Admission {
            label,
            max_conns,
            permits: Arc::new(tokio::sync::Semaphore::new(max_conns)),
            per_ip: Arc::new(KeySlots::new(per_ip)),
            open_share: per_ip,
            judging: false,
        }
    }

    pub(crate) fn with_judged_share(mut self, judged_share: usize) -> Self {
        self.open_share = self.open_share.saturating_sub(judged_share);
        self.judging = judged_share > 0;
        self
    }

    /// A connection past a cap is closed at once; a failed accept is logged and tried again after 100 ms.
    pub(crate) async fn next(
        &self,
        listener: &tokio::net::TcpListener,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Option<Admitted> {
        loop {
            let (stream, peer) = tokio::select! {
                r = listener.accept() => match r {
                    Ok(x) => x,
                    Err(e) => {
                        eprintln!("{}: accept failed ({e}); pausing 100ms", self.label);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                },
                () = stopped(shutdown) => return None,
            };
            if let Some(admitted) = self.admit(stream, peer) {
                return Some(admitted);
            }
        }
    }

    fn admit(&self, stream: tokio::net::TcpStream, peer: SocketAddr) -> Option<Admitted> {
        let local = self.judging.then(|| stream.local_addr().ok()).flatten();
        let here = self.judging && from_this_machine(peer, local);
        let Some((ip, held)) = self.per_ip.try_take_counted(counted_as(peer, here)) else {
            return refused(stream);
        };
        let Ok(conn) = self.permits.clone().try_acquire_owned() else {
            return refused(stream);
        };
        Some(Admitted {
            stream,
            peer,
            slots: Slots {
                _conn: conn,
                _ip: ip,
                held: None,
            },
            local,
            judge_first: here && held >= self.open_share,
        })
    }

    pub(crate) async fn drained(&self) {
        let all = u32::try_from(self.max_conns).unwrap_or(u32::MAX);
        let _ = self.permits.acquire_many(all).await;
    }
}

/// Any source address a loopback-bound listener's peer chose (a LAN address, Linux's 127.0.0.2) is this machine.
pub(crate) fn from_this_machine(peer: SocketAddr, local: Option<SocketAddr>) -> bool {
    let ip = peer.ip().to_canonical();
    ip.is_loopback()
        || local.is_some_and(|l| {
            let l = l.ip().to_canonical();
            l.is_loopback() || l == ip
        })
}

/// One address for all of this machine, so a process cannot add an open share per source address it binds.
pub(crate) fn counted_as(peer: SocketAddr, here: bool) -> IpAddr {
    if here {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        peer.ip().to_canonical()
    }
}

/// A reset, never a close: the closer keeps TIME_WAIT, so a peer refused fast could tie up the ports the operator's
/// browser needs. Why: #3658.
pub(crate) fn refused<T>(stream: tokio::net::TcpStream) -> Option<T> {
    let _ = stream.set_zero_linger();
    None
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct KeptAliveLimits {
    pub label: &'static str,
    pub max_conns: usize,
    pub per_ip: usize,
    /// Contained work holds at most the open share; the rest stays for the operator and peers this user cannot see. Why: #3666.
    pub judged_share: usize,
    /// From the connection's start, then from each answer's end, so an idle connection closes after it.
    pub header_read_timeout: Duration,
}

/// Its soft open-file limit is raised to 10240; `per_ip` is half, since `tailscale serve` and the browser share 127.0.0.1. Why: #3658.
pub(crate) const VIEWER: KeptAliveLimits = KeptAliveLimits {
    label: "darkmux serve",
    max_conns: 256,
    per_ip: 128,
    judged_share: 64,
    header_read_timeout: Duration::from_secs(10),
};

/// Loopback only, so `per_ip` is the whole; two descriptors per proxied request fit in half of launchd's 256. Why: #3658.
pub(crate) const CLIENT: KeptAliveLimits = KeptAliveLimits {
    label: "darkmux client serve",
    max_conns: 64,
    per_ip: 64,
    judged_share: 32,
    header_read_timeout: Duration::from_secs(10),
};

/// Kept alive, WebSocket upgrades and SSE; a loopback connection is judged before any request reaches a route.
/// On `shutdown`, each connection finishes its answer; returns once the last (an upgraded one too) has closed.
pub(crate) async fn serve_kept_alive(
    listener: tokio::net::TcpListener,
    app: Router,
    limits: KeptAliveLimits,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let rounds = crate::local_peer::this_machine();
    serve_kept_alive_reading(listener, app, limits, rounds, shutdown).await;
}

pub(crate) async fn serve_kept_alive_reading(
    listener: tokio::net::TcpListener,
    app: Router,
    limits: KeptAliveLimits,
    rounds: Arc<crate::local_peer::Rounds>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut shutdown = shutdown;
    let app = crate::local_peer::judged(app);
    let admission = Admission::new(limits.label, limits.max_conns, limits.per_ip)
        .with_judged_share(limits.judged_share);
    while let Some(conn) = admission.next(&listener, &mut shutdown).await {
        if refused_on_accept(&rounds, darkmux_platform::current(), &conn).await {
            refused::<()>(conn.stream);
            continue;
        }
        let mut conn = conn;
        conn.slots.held = conn.local.map(|local| rounds.holding(conn.peer, local));
        tokio::spawn(kept_alive(
            conn,
            app.clone(),
            rounds.clone(),
            limits.header_read_timeout,
            shutdown.clone(),
        ));
    }
    drop(listener);
    admission.drained().await;
}

/// Asked on accept, so a container's next connections queue in the kernel's backlog, not in this listener's slots. Why: #3666.
async fn refused_on_accept(
    rounds: &Arc<crate::local_peer::Rounds>,
    platform: &'static dyn darkmux_platform::Platform,
    conn: &Admitted,
) -> bool {
    let Some(local) = conn.local else {
        return false;
    };
    let reset = matches!(conn.stream.take_error(), Ok(Some(_)));
    if !conn.judge_first || reset {
        rounds.take_end(conn.peer, local);
        return conn.judge_first;
    }
    rounds
        .held_by_a_known_forwarder(platform, conn.peer, local)
        .await
}

/// One that must be judged first and is contained work is closed unserved.
async fn kept_alive(
    conn: Admitted,
    app: Router,
    rounds: Arc<crate::local_peer::Rounds>,
    header_read_timeout: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    use hyper_util::rt::{TokioIo, TokioTimer};
    let Admitted {
        stream,
        peer,
        slots,
        local,
        judge_first,
    } = conn;
    let local = local.or_else(|| stream.local_addr().ok());
    let this_conn = crate::local_peer::PeerConn::new(peer, local, rounds);
    if judge_first && !judged_in_time(&this_conn, &stream, &mut shutdown).await {
        refused::<()>(stream);
        return;
    }
    let served = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_read_timeout)
        .serve_connection(
            TokioIo::new(SlotHeld {
                io: stream,
                _slots: slots,
            }),
            connection_service(app, ConnectInfo(this_conn)),
        )
        .with_upgrades();
    tokio::pin!(served);
    tokio::select! {
        _ = served.as_mut() => return,
        () = stopped(&mut shutdown) => served.as_mut().graceful_shutdown(),
    }
    let _ = served.await;
}

/// Not once `shutdown` says stop, nor once its peer hung up, so a stop never waits and a dropped one frees its slots.
async fn judged_in_time(
    conn: &crate::local_peer::PeerConn,
    stream: &tokio::net::TcpStream,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        may = crate::local_peer::may_take_a_judged_slot(conn) => may,
        () = stopped(shutdown) => false,
        () = hung_up(stream) => false,
    }
}

const HANG_UP_CHECK: Duration = Duration::from_millis(20);

/// Nothing is read: the request stays where hyper reads it. A peer that half-closes after its request reads as hung up.
async fn hung_up(stream: &tokio::net::TcpStream) {
    loop {
        match stream.ready(tokio::io::Interest::READABLE).await {
            Ok(r) if !(r.is_read_closed() || r.is_error()) => {
                tokio::time::sleep(HANG_UP_CHECK).await
            }
            _ => return,
        }
    }
}

/// Hyper hands this IO to an upgrade, so an upgraded connection keeps counting until its handler drops the stream.
struct SlotHeld {
    io: tokio::net::TcpStream,
    _slots: Slots,
}

impl tokio::io::AsyncRead for SlotHeld {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for SlotHeld {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Constant time per connection; layering the router per connection rebuilds every route (about 95 µs). Why: #3658.
pub(crate) fn connection_service<C: Clone + Send + Sync + 'static>(
    app: Router,
    conn: C,
) -> impl hyper::service::Service<
    axum::http::Request<hyper::body::Incoming>,
    Response = axum::response::Response,
    Error = std::convert::Infallible,
    Future = impl std::future::Future<
        Output = Result<axum::response::Response, std::convert::Infallible>,
    > + Send,
> + Send {
    let router = hyper_util::service::TowerToHyperService::new(app);
    hyper::service::service_fn(move |mut req: axum::http::Request<hyper::body::Incoming>| {
        req.extensions_mut().insert(conn.clone());
        hyper::service::Service::call(&router, req)
    })
}

#[cfg(test)]
#[path = "bounded_serve_tests.rs"]
mod tests;
