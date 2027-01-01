//! Whose process a loopback peer is: the operator's, sandboxed work, a container's forwarder, or unknown; only the operator
//! is this machine. A second line, not the barrier: the sandbox's network profile is (#3640). Why: #3645, #3666.

use axum::extract::{ConnectInfo, Request};
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PeerProcess {
    Operator,
    SandboxedWork,
    ContainerForwarder(String),
    Unknown(&'static str),
}

impl PeerProcess {
    /// What could not be told is not, so a failed lookup never shuts the operator out.
    pub(crate) fn is_contained(&self) -> bool {
        matches!(
            self,
            PeerProcess::SandboxedWork | PeerProcess::ContainerForwarder(_)
        )
    }
}

/// Anything that cannot be read is [`PeerProcess::Unknown`], never the operator.
pub(crate) fn judge(
    platform: &dyn darkmux_platform::Platform,
    holders: &[u32],
    launchers: Option<&[u32]>,
) -> PeerProcess {
    if holders.is_empty() {
        return PeerProcess::Unknown(
            "no process this user can see holds the connection's other end",
        );
    }
    if let Some(kind) = holders.iter().find_map(|&pid| by_name(platform, pid)) {
        return kind;
    }
    match launchers {
        None => PeerProcess::Unknown("the host sandboxes' state could not be read"),
        Some([]) => PeerProcess::Operator,
        Some(leaders) => by_membership(platform, holders, leaders),
    }
}

/// `None` when its name says nothing.
fn by_name(platform: &dyn darkmux_platform::Platform, pid: u32) -> Option<PeerProcess> {
    match platform.process_name(pid) {
        None => Some(PeerProcess::Unknown(
            "a process holding the connection has no name to read",
        )),
        Some(name) if darkmux_platform::is_container_forwarder(&name) => {
            Some(PeerProcess::ContainerForwarder(name))
        }
        Some(_) => None,
    }
}

fn by_membership(
    platform: &dyn darkmux_platform::Platform,
    holders: &[u32],
    leaders: &[u32],
) -> PeerProcess {
    for &pid in holders {
        match platform.in_sandbox_of(pid, leaders) {
            None => return PeerProcess::Unknown("the process table could not be read"),
            Some(true) => return PeerProcess::SandboxedWork,
            Some(false) => {}
        }
    }
    PeerProcess::Operator
}

/// `[::ffff:127.0.0.1]` is the same peer however it is spelled.
fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

static OPERATOR_PEERS: LazyLock<Mutex<HashMap<SocketAddr, u32>>> = LazyLock::new(Default::default);

/// A peer no connection judged (a request no listener here accepted) is not.
pub(crate) fn is_operator(peer: SocketAddr) -> bool {
    OPERATOR_PEERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&canonical(peer))
        .is_some_and(|n| *n > 0)
}

fn hold(peer: SocketAddr) {
    *OPERATOR_PEERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(canonical(peer))
        .or_default() += 1;
}

fn release(peer: SocketAddr) {
    let mut peers = OPERATOR_PEERS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(n) = peers.get_mut(&canonical(peer)) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            peers.remove(&canonical(peer));
        }
    }
}

/// For a test that hands a router a peer address with no connection behind it.
#[cfg(test)]
pub(crate) fn state_operator(peer: SocketAddr) {
    if !is_operator(peer) {
        hold(peer);
    }
}

#[cfg(test)]
pub(crate) fn operator(peer: SocketAddr) -> SocketAddr {
    state_operator(peer);
    peer
}

/// Dropped with the connection, which is when its peer stops being the operator's.
struct Verdict {
    remote: SocketAddr,
    judged: tokio::sync::OnceCell<PeerProcess>,
}

impl Drop for Verdict {
    fn drop(&mut self) {
        if self.judged.get() == Some(&PeerProcess::Operator) {
            release(self.remote);
        }
    }
}

#[derive(Clone)]
pub(crate) struct PeerConn {
    remote: SocketAddr,
    local: Option<SocketAddr>,
    accepted: Instant,
    rounds: Arc<Rounds>,
    verdict: Arc<Verdict>,
}

impl PeerConn {
    /// `local` `None`: a loopback peer then reads as unknown.
    pub(crate) fn new(remote: SocketAddr, local: Option<SocketAddr>, rounds: Arc<Rounds>) -> Self {
        let verdict = Arc::new(Verdict {
            remote,
            judged: tokio::sync::OnceCell::new(),
        });
        PeerConn {
            remote,
            local,
            accepted: Instant::now(),
            rounds,
            verdict,
        }
    }
}

#[cfg(test)]
impl PeerConn {
    /// A connection already judged.
    pub(crate) fn judged_as(remote: SocketAddr, process: PeerProcess) -> Self {
        if process == PeerProcess::Operator {
            hold(remote);
        }
        let judged = tokio::sync::OnceCell::new_with(Some(process));
        PeerConn { verdict: Arc::new(Verdict { remote, judged }), ..PeerConn::new(remote, None, this_machine()) }
    }
}

async fn verdict(conn: &PeerConn) -> &PeerProcess {
    conn.verdict.judged.get_or_init(|| verdict_of(conn)).await
}

/// A peer that could not be told may: a failed lookup must not shut out the operator or tailscaled. Why: #3666.
pub(crate) async fn may_take_a_judged_slot(conn: &PeerConn) -> bool {
    !verdict(conn).await.is_contained()
}

/// What forwarded a request here from this machine, for a handler that must know whether to believe it. It does not
/// keep the connection's record alive. Why: #3751.
#[derive(Clone)]
pub(crate) struct Forwarder {
    remote: SocketAddr,
    local: Option<SocketAddr>,
    accepted: Instant,
    rounds: Arc<Rounds>,
    verdict: std::sync::Weak<Verdict>,
}

impl Forwarder {
    fn of(conn: &PeerConn) -> Self {
        let PeerConn { remote, local, accepted, rounds, verdict } = conn.clone();
        Forwarder { remote, local, accepted, rounds, verdict: Arc::downgrade(&verdict) }
    }

    /// Looked up at most once a connection. Not for contained work, nor once the connection ended.
    pub(crate) async fn may_name_its_reader(self) -> bool {
        let Some(verdict) = self.verdict.upgrade() else { return false };
        let Forwarder { remote, local, accepted, rounds, .. } = self;
        may_take_a_judged_slot(&PeerConn { remote, local, accepted, rounds, verdict }).await
    }
}

/// Applied once to the app, not per connection.
pub(crate) fn judged(app: Router) -> Router {
    app.layer(axum::middleware::from_fn(judge_peer))
}

/// A proxied request costs no lookup unless its handler asks for one; the connection's record is taken off the request, so no handler outlives it.
async fn judge_peer(mut req: Request, next: Next) -> Response {
    if let Some(ConnectInfo(conn)) = req.extensions_mut().remove::<ConnectInfo<PeerConn>>() {
        req.extensions_mut().insert(ConnectInfo(conn.remote));
        if conn.remote.ip().to_canonical().is_loopback() {
            if crate::carries_proxy_header(req.headers()) {
                req.extensions_mut().insert(Forwarder::of(&conn));
            } else {
                verdict(&conn).await;
            }
        }
    }
    next.run(req).await
}

async fn verdict_of(conn: &PeerConn) -> PeerProcess {
    let kind = tokio::time::timeout(JUDGE_BOUND, looked_up(conn))
        .await
        .unwrap_or(PeerProcess::Unknown("the lookup did not finish in time"));
    if kind == PeerProcess::Operator {
        hold(conn.remote);
    }
    kind
}

async fn looked_up(conn: &PeerConn) -> PeerProcess {
    let Some(local) = conn.local else {
        return PeerProcess::Unknown("the connection's own address could not be read");
    };
    match conn.rounds.look(local, conn.remote, conn.accepted).await {
        None => PeerProcess::Unknown("this machine's connections could not be read"),
        Some(looked) => judged_now(looked).await,
    }
}

async fn judged_now(looked: Looked) -> PeerProcess {
    tokio::task::spawn_blocking(move || {
        judge(
            darkmux_platform::current(),
            &looked.holders,
            looked.launchers.as_deref(),
        )
    })
    .await
    .unwrap_or(PeerProcess::Unknown("the lookup did not finish"))
}

fn pids_in(peers: &[(SocketAddr, u32)]) -> Vec<u32> {
    let mut pids: Vec<u32> = peers.iter().map(|(_, pid)| *pid).collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

pub(crate) fn forwarders_among(
    platform: &dyn darkmux_platform::Platform,
    holders: &[u32],
) -> Vec<(u32, String)> {
    holders
        .iter()
        .filter_map(|&pid| Some((pid, platform.process_name(pid)?)))
        .filter(|(_, name)| darkmux_platform::is_container_forwarder(name))
        .collect()
}

/// Bounds how many processes one refresh reads, not what each costs (that grows with its descriptors).
const KNOWN_FORWARDERS: usize = 8;

#[derive(Default)]
struct KnownForwarders {
    pids: Vec<(u32, String)>,
    ends: HashMap<SocketAddr, HashMap<SocketAddr, (u32, String)>>,
    reads: HashMap<SocketAddr, (Instant, std::time::Duration)>,
    held: HashMap<SocketAddr, std::collections::HashSet<SocketAddr>>,
}

/// So no read caches its end: the cache only holds ends of connections not accepted yet, each used once.
pub(crate) struct HeldEnd {
    rounds: Arc<Rounds>,
    peer: SocketAddr,
    local: SocketAddr,
}

impl Drop for HeldEnd {
    fn drop(&mut self) {
        let mut known = self
            .rounds
            .forwarders
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(held) = known.held.get_mut(&self.local) {
            held.remove(&self.peer);
            if held.is_empty() {
                known.held.remove(&self.local);
            }
        }
    }
}

const MIN_READ_GAP: std::time::Duration = std::time::Duration::from_millis(10);

/// No sooner than the last read took, so reading takes at most half of the accept loop's time. Why: #3666.
fn next_read_at(last: Option<(Instant, std::time::Duration)>) -> Option<Instant> {
    last.map(|(ended, took)| ended + took.max(MIN_READ_GAP))
}

fn still_runs(platform: &dyn darkmux_platform::Platform, pid: u32, name: &str) -> bool {
    platform.process_name(pid).as_deref() == Some(name)
}

fn read_forwarders(
    platform: &dyn darkmux_platform::Platform,
    known: &[(u32, String)],
    local: SocketAddr,
) -> (Vec<u32>, HashMap<SocketAddr, (u32, String)>) {
    let mut gone = Vec::new();
    let mut ends = HashMap::new();
    for (pid, name) in known {
        if !still_runs(platform, *pid, name) {
            gone.push(*pid);
            continue;
        }
        for end in platform.tcp_ends_held_by(*pid, local).unwrap_or_default() {
            ends.insert(canonical(end), (*pid, name.clone()));
        }
    }
    (gone, ends)
}

pub(crate) type PeersReader =
    Arc<dyn Fn(SocketAddr) -> Option<Vec<(SocketAddr, u32)>> + Send + Sync>;

pub(crate) type LaunchersReader = Arc<dyn Fn() -> Option<Vec<u32>> + Send + Sync>;

pub(crate) struct Looked {
    pub(crate) holders: Vec<u32>,
    pub(crate) launchers: Option<Vec<u32>>,
}

/// As long as one socket-table read may take (`lsof` and `netstat` are bounded at 5 s); no answer is remote.
const JUDGE_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

/// Launchers are read once per round, so a burst of connections shares one look.
struct Round {
    started: Instant,
    peers: Option<Vec<(SocketAddr, u32)>>,
    launchers: Option<Vec<u32>>,
}

struct ListenerRounds {
    latest: tokio::sync::watch::Sender<Option<Arc<Round>>>,
    running: Option<Instant>,
}

/// At most one read per listener, off the async workers and outside every lock. Why: #3645.
pub(crate) struct Rounds {
    read: PeersReader,
    launchers: LaunchersReader,
    bound: std::time::Duration,
    listeners: Mutex<HashMap<SocketAddr, ListenerRounds>>,
    forwarders: Mutex<KnownForwarders>,
}

enum Step {
    Ready(Arc<Round>),
    Wait(tokio::sync::watch::Receiver<Option<Arc<Round>>>),
}

impl Rounds {
    pub(crate) fn new(
        read: PeersReader,
        launchers: LaunchersReader,
        bound: std::time::Duration,
    ) -> Arc<Self> {
        Arc::new(Rounds {
            read,
            launchers,
            bound,
            listeners: Mutex::new(HashMap::new()),
            forwarders: Mutex::new(KnownForwarders::default()),
        })
    }

    pub(crate) fn remember(&self, found: Vec<(u32, String)>) {
        let mut known = self.forwarders.lock().unwrap_or_else(|p| p.into_inner());
        for f in found {
            known.pids.retain(|k| k.0 != f.0);
            known.pids.push(f);
        }
        let over = known.pids.len().saturating_sub(KNOWN_FORWARDERS);
        known.pids.drain(..over);
    }

    /// Each end is used once, so a later connection reusing its port never matches it.
    pub(crate) fn take_end(&self, peer: SocketAddr, local: SocketAddr) -> Option<(u32, String)> {
        let mut known = self.forwarders.lock().unwrap_or_else(|p| p.into_inner());
        known
            .ends
            .get_mut(&canonical(local))?
            .remove(&canonical(peer))
    }

    /// A miss reads every remembered forwarder once, answering every connection they hold then; reads take turns
    /// with the accept loop ([`next_read_at`]). Why: #3666.
    pub(crate) async fn held_by_a_known_forwarder(
        self: &Arc<Self>,
        platform: &'static dyn darkmux_platform::Platform,
        peer: SocketAddr,
        local: SocketAddr,
    ) -> bool {
        if let Some(hit) = self.take_end(peer, local) {
            return self.still_known(platform, hit);
        }
        let (known, wait) = self.before_reading(local);
        if known.is_empty() {
            return false;
        }
        if let Some(at) = wait {
            tokio::time::sleep_until(at.into()).await;
        }
        let began = Instant::now();
        let read = tokio::task::spawn_blocking(move || read_forwarders(platform, &known, local));
        let Ok((gone, ends)) = read.await else {
            return false;
        };
        self.store(&gone, local, ends, began);
        self.take_end(peer, local)
            .is_some_and(|hit| self.still_known(platform, hit))
    }

    fn before_reading(&self, local: SocketAddr) -> (Vec<(u32, String)>, Option<Instant>) {
        let known = self.forwarders.lock().unwrap_or_else(|p| p.into_inner());
        let wait = next_read_at(known.reads.get(&canonical(local)).copied());
        (known.pids.clone(), wait)
    }

    fn still_known(&self, platform: &dyn darkmux_platform::Platform, hit: (u32, String)) -> bool {
        if still_runs(platform, hit.0, &hit.1) {
            return true;
        }
        self.forget(&[hit.0]);
        false
    }

    fn forget(&self, gone: &[u32]) {
        let mut known = self.forwarders.lock().unwrap_or_else(|p| p.into_inner());
        known.pids.retain(|(pid, _)| !gone.contains(pid));
        for cached in known.ends.values_mut() {
            cached.retain(|_, (pid, _)| !gone.contains(pid));
        }
    }

    /// A read keeps no cached end for it.
    pub(crate) fn holding(self: &Arc<Self>, peer: SocketAddr, local: SocketAddr) -> HeldEnd {
        let (peer, local) = (canonical(peer), canonical(local));
        let mut known = self.forwarders.lock().unwrap_or_else(|p| p.into_inner());
        known.held.entry(local).or_default().insert(peer);
        HeldEnd {
            rounds: self.clone(),
            peer,
            local,
        }
    }

    fn store(
        &self,
        gone: &[u32],
        local: SocketAddr,
        ends: HashMap<SocketAddr, (u32, String)>,
        began: Instant,
    ) {
        self.forget(gone);
        let mut known = self.forwarders.lock().unwrap_or_else(|p| p.into_inner());
        let mut ends = ends;
        if let Some(held) = known.held.get(&canonical(local)) {
            ends.retain(|end, _| !held.contains(end));
        }
        known.ends.insert(canonical(local), ends);
        known
            .reads
            .insert(canonical(local), (Instant::now(), began.elapsed()));
    }

    /// From the first round that began after it was accepted, so the connection was in the table it read.
    pub(crate) async fn look(
        self: &Arc<Self>,
        local: SocketAddr,
        remote: SocketAddr,
        accepted: Instant,
    ) -> Option<Looked> {
        let round = tokio::time::timeout(self.bound, self.round_after(canonical(local), accepted))
            .await
            .ok()?;
        let holders = holders_in(round.peers.as_ref()?, remote);
        Some(Looked {
            holders,
            launchers: round.launchers.clone(),
        })
    }

    async fn round_after(self: &Arc<Self>, local: SocketAddr, accepted: Instant) -> Arc<Round> {
        loop {
            let mut finished = match self.next_step(local, accepted) {
                Step::Ready(round) => return round,
                Step::Wait(finished) => finished,
            };
            let _ = finished.changed().await;
        }
    }

    fn next_step(self: &Arc<Self>, local: SocketAddr, accepted: Instant) -> Step {
        let mut listeners = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
        let at = listeners.entry(local).or_insert_with(|| ListenerRounds {
            latest: tokio::sync::watch::channel(None).0,
            running: None,
        });
        if let Some(round) = at.latest.borrow().clone().filter(|r| r.started >= accepted) {
            return Step::Ready(round);
        }
        let finished = at.latest.subscribe();
        if at.running.is_none() {
            let started = Instant::now();
            at.running = Some(started);
            self.start_round(local, started);
        }
        Step::Wait(finished)
    }

    /// On a task of its own, so it frees the listener's next round whether or not anyone still waits.
    fn start_round(self: &Arc<Self>, local: SocketAddr, started: Instant) {
        let rounds = self.clone();
        tokio::spawn(async move {
            let (read, launchers) = (rounds.read.clone(), rounds.launchers.clone());
            let tables = tokio::task::spawn_blocking(move || {
                let peers = read(local);
                let launchers = peers.as_ref().and_then(|_| launchers());
                let forwarders = peers.as_deref().map_or(Vec::new(), |p| {
                    forwarders_among(darkmux_platform::current(), &pids_in(p))
                });
                (peers, launchers, forwarders)
            });
            let (peers, launchers, forwarders) = tables.await.unwrap_or((None, None, Vec::new()));
            rounds.remember(forwarders);
            let mut listeners = rounds.listeners.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(at) = listeners.get_mut(&local) {
                at.running = None;
                at.latest.send_replace(Some(Arc::new(Round {
                    started,
                    peers,
                    launchers,
                })));
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(read: PeersReader, bound: std::time::Duration) -> Arc<Self> {
        Rounds::new(read, Arc::new(|| Some(Vec::new())), bound)
    }

    #[cfg(test)]
    pub(crate) async fn holders_of(
        self: &Arc<Self>,
        local: SocketAddr,
        remote: SocketAddr,
        accepted: Instant,
    ) -> Option<Vec<u32>> {
        self.look(local, remote, accepted).await.map(|l| l.holders)
    }

    #[cfg(test)]
    pub(crate) fn knows_forwarder(&self, pid: u32) -> bool {
        let known = self.forwarders.lock().unwrap_or_else(|p| p.into_inner());
        known.pids.iter().any(|(known, _)| *known == pid)
    }

    #[cfg(test)]
    pub(crate) fn has_read(&self, local: SocketAddr) -> bool {
        let listeners = self.listeners.lock().unwrap_or_else(|p| p.into_inner());
        listeners
            .get(&canonical(local))
            .is_some_and(|at| at.running.is_some() || at.latest.borrow().is_some())
    }
}

pub(crate) fn this_machine() -> Arc<Rounds> {
    ROUNDS.clone()
}

static ROUNDS: LazyLock<Arc<Rounds>> = LazyLock::new(|| {
    Rounds::new(
        Arc::new(|local| darkmux_platform::current().tcp_peers_of(local)),
        Arc::new(darkmux_sandbox::host_sandbox_launchers),
        JUDGE_BOUND,
    )
});

fn holders_in(peers: &[(SocketAddr, u32)], remote: SocketAddr) -> Vec<u32> {
    let remote = canonical(remote);
    let mut pids: Vec<u32> = peers
        .iter()
        .filter(|(p, _)| canonical(*p) == remote)
        .map(|(_, pid)| *pid)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(test)]
#[path = "local_peer_tests.rs"]
mod tests;
