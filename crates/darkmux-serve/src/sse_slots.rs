//! Who may hold the daemon's live streams. Why: #925, #3751.

use crate::bounded_serve::VIEWER;
use crate::fleet_listener::{KeySlot, KeySlots};
use crate::local_peer::Forwarder;
use axum::http::HeaderMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Why: #925.
const MAX: usize = 64;
/// The share of one address's connections the viewer keeps for the operator, kept of the streams. Why: #3751.
const REMOTE: usize = MAX - MAX * VIEWER.judged_share / VIEWER.per_ip;
/// The part of all the viewer's connections one address may hold, of the streams remote readers may. Why: #3751.
const PER_ADDRESS: usize = REMOTE * VIEWER.per_ip / VIEWER.max_conns;

pub(crate) struct SseSlots {
    all: Arc<Semaphore>,
    remote: Arc<Semaphore>,
    by_address: Arc<KeySlots<IpAddr>>,
}

/// Its place is free again once dropped.
pub(crate) struct SseSlot {
    _place: OwnedSemaphorePermit,
    _remote: Option<(OwnedSemaphorePermit, KeySlot<IpAddr>)>,
}

impl SseSlots {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(SseSlots {
            all: Arc::new(Semaphore::new(MAX)),
            remote: Arc::new(Semaphore::new(REMOTE)),
            by_address: Arc::new(KeySlots::new(PER_ADDRESS)),
        })
    }

    /// `remote` is the address of a reader that is not this machine's operator.
    pub(crate) fn take(&self, remote: Option<IpAddr>) -> Option<SseSlot> {
        let _remote = match remote {
            None => None,
            Some(from) => Some((self.remote.clone().try_acquire_owned().ok()?, self.by_address.try_take(from)?)),
        };
        Some(SseSlot { _place: self.all.clone().try_acquire_owned().ok()?, _remote })
    }
}

/// `None` for this machine's operator. `tailscale serve` reaches the loopback and names its reader; everything
/// else there is one address, whatever it names. Why: #3751.
pub(crate) async fn remote_reader(peer: Option<SocketAddr>, headers: &HeaderMap, forwarder: Option<Forwarder>) -> Option<IpAddr> {
    if crate::is_local_request(peer, headers) {
        return None;
    }
    let from = peer.map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |p| p.ip().to_canonical());
    if !from.is_loopback() {
        return Some(from);
    }
    let here = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let Some((named, forwarder)) = crate::client_tailnet::forwarded_for(headers).zip(forwarder) else { return Some(here) };
    Some(if forwarder.may_name_its_reader().await { named.to_canonical() } else { here })
}
