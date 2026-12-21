//! A hub connection kept across reads, given back only after a read succeeded, so a late reply is never the next answer.
//! A dropped connection is reopened and the read retried; a hub that stopped answering is not. Why: #3432.

use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) static PRESENCE_READS: KeptHubConnection = KeptHubConnection::new();

/// Past this age a kept connection authenticates anew, so a revoked password stops the reads within it.
/// Five minutes: a reopen is one connect, and a rotation reaches the daemon in minutes. Why: #3603.
pub(crate) const ROTATED_PASSWORD_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// The hub is a digest: the URL can carry a password.
struct Kept {
    hub: [u8; 32],
    opened: Instant,
    conn: redis::Connection,
}

#[derive(Default)]
pub(crate) struct KeptHubConnection {
    slot: Mutex<Option<Kept>>,
}

impl KeptHubConnection {
    pub(crate) const fn new() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }

    /// The lock is held across the read, which is bounded. Blocking.
    pub(crate) fn read<T>(
        &self,
        url: &str,
        what: &str,
        read: impl FnMut(&mut redis::Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.read_at(url, what, Instant::now(), read)
    }

    pub(crate) fn read_at<T>(
        &self,
        url: &str,
        what: &str,
        now: Instant,
        mut read: impl FnMut(&mut redis::Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let hub = *blake3::hash(url.as_bytes()).as_bytes();
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kept = slot.take().filter(|k| still_good(k, hub, now));
        let reused = kept.is_some();
        let (mut opened, mut conn) = match kept {
            Some(k) => (k.opened, k.conn),
            None => (now, crate::bounded_redis_connection(url, what)?),
        };
        let mut result = read(&mut conn);
        if reused && result.as_ref().err().is_some_and(was_dropped) {
            (opened, conn) = (now, crate::bounded_redis_connection(url, what)?);
            result = read(&mut conn);
        }
        if result.is_ok() {
            *slot = Some(Kept { hub, opened, conn });
        }
        result
    }

    pub(crate) fn forget(&self) {
        *self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    #[cfg(test)]
    pub(crate) fn is_kept(&self) -> bool {
        self.slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
}

fn still_good(kept: &Kept, hub: [u8; 32], now: Instant) -> bool {
    kept.hub == hub && now.saturating_duration_since(kept.opened) < ROTATED_PASSWORD_LIFETIME
}

/// A hub turned off in config holds no connection.
pub(crate) fn url_or_forget(
    url: Option<darkmux_flow::RawRedisUrl>,
    kept: &KeptHubConnection,
) -> Option<darkmux_flow::RawRedisUrl> {
    if url.is_none() {
        kept.forget();
    }
    url
}

/// A broken pipe, reset, abort or mid-reply end; a read deadline is not one (the hub stopped answering).
/// `RedisError` hides its I/O error, so this asks its own classifiers; the test pins which kinds they mean.
fn was_dropped(e: &anyhow::Error) -> bool {
    e.chain()
        .find_map(|c| c.downcast_ref::<redis::RedisError>())
        .is_some_and(|r| {
            r.is_io_error() && r.is_unrecoverable_error() && !r.is_connection_refusal()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    fn io_failure(kind: std::io::ErrorKind) -> anyhow::Error {
        let e: redis::RedisResult<()> =
            Err(redis::RedisError::from(std::io::Error::new(kind, "x")));
        e.context("MGET presence keys").unwrap_err()
    }

    /// A read deadline (`WouldBlock` or `TimedOut`) is not a drop. Why: #3432.
    #[test]
    fn only_a_dropped_connection_is_retried() {
        use std::io::ErrorKind::*;
        for kind in [
            BrokenPipe,
            ConnectionReset,
            ConnectionAborted,
            NotConnected,
            UnexpectedEof,
        ] {
            assert!(was_dropped(&io_failure(kind)), "{kind:?}");
        }
        for kind in [WouldBlock, TimedOut, ConnectionRefused] {
            assert!(!was_dropped(&io_failure(kind)), "{kind:?}");
        }
        let refused: redis::RedisResult<()> =
            Err((redis::ErrorKind::TypeError, "wrong type").into());
        assert!(!was_dropped(&refused.context("MGET").unwrap_err()));
        let auth: redis::RedisResult<()> =
            Err((redis::ErrorKind::AuthenticationFailed, "WRONGPASS").into());
        assert!(!was_dropped(&auth.context("AUTH").unwrap_err()));
        assert!(!was_dropped(&anyhow::anyhow!("not a Redis error")));
    }

    #[test]
    fn a_failed_connect_keeps_nothing() {
        let kept = KeptHubConnection::new();
        // Port 1 on loopback: nothing listens, so the connect is refused.
        let r = kept.read("redis://127.0.0.1:1", "a probe", |_| Ok(()));
        assert!(r.is_err());
        assert!(!kept.is_kept());
    }
}
