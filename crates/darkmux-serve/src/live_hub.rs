//! The live channel's receiver and SSE fan-out: a lagging viewer skips samples, since a live sample is worth nothing late. Why: #2928.
//! No persistence, by construction: no flow record, Redis, audit chain or history; only validated samples are re-serialized.

use axum::response::sse::Event;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::broadcast;

pub(crate) const HUB_CAPACITY: usize = 1024;

#[derive(Default)]
pub(crate) struct IngestStats {
    pub received: AtomicU64,
    pub rejected: AtomicU64,
    pub handle_ns: AtomicU64,
}

pub(crate) fn hub() -> &'static broadcast::Sender<Arc<str>> {
    static HUB: OnceLock<broadcast::Sender<Arc<str>>> = OnceLock::new();
    HUB.get_or_init(|| broadcast::channel(HUB_CAPACITY).0)
}

pub(crate) fn stats() -> &'static IngestStats {
    static STATS: OnceLock<IngestStats> = OnceLock::new();
    STATS.get_or_init(IngestStats::default)
}

/// The producer shares this clock (give or take a container's drift); further off is not live. Why: #2928.
pub(crate) const MAX_SKEW_MS: u64 = 5_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn accept(bytes: &[u8]) -> bool {
    accept_at(bytes, now_ms())
}

pub(crate) fn accept_at(bytes: &[u8], now_ms: u64) -> bool {
    let t0 = std::time::Instant::now();
    let st = stats();
    st.received.fetch_add(1, Ordering::Relaxed);
    let Some(sample) = darkmux_flow::live::LiveSample::from_datagram(bytes)
        .filter(|s| s.at_ms.abs_diff(now_ms) <= MAX_SKEW_MS)
    else {
        st.rejected.fetch_add(1, Ordering::Relaxed);
        return false;
    };
    let Ok(json) = serde_json::to_string(&sample) else {
        st.rejected.fetch_add(1, Ordering::Relaxed);
        return false;
    };
    // No subscribers is not an error: nobody is watching right now.
    let _ = hub().send(Arc::from(json));
    st.handle_ns
        .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    true
}

/// `/health` gets a fingerprint and the port, never the path. Why: #2928.
pub(crate) struct IngestState {
    path: PathBuf,
    port: u16,
    id: FileId,
    bound: AtomicBool,
}

impl IngestState {
    pub(crate) fn bound(&self) -> bool {
        self.bound.load(Ordering::Relaxed)
    }

    pub(crate) fn health(&self) -> crate::wire::LiveIngestHealth {
        crate::wire::LiveIngestHealth {
            socket_id: darkmux_flow::live::socket_fingerprint(&self.path),
            socket_port: self.port,
            bound: self.bound(),
        }
    }

    fn still_ours(&self) -> bool {
        std::fs::symlink_metadata(&self.path)
            .map(|m| FileId::of(&m) == self.id)
            .unwrap_or(false)
    }

    /// A second daemon that replaced it keeps its own.
    pub(crate) fn remove_socket_if_ours(&self) {
        if self.still_ours() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Device, inode AND change time: ext4 reuses an inode the moment a file is deleted. Why: #2928.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileId {
    pub(crate) fn of(m: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        FileId {
            dev: m.dev(),
            ino: m.ino(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }
}

pub(crate) const OWNERSHIP_CHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// Bound whatever `runtime.live_sample_ms` says; `None` (one stderr line) when it cannot be.
/// Nothing is registered process-wide, so a second ingest is never mistaken for the first.
pub(crate) fn spawn_ingest(
    path: PathBuf,
    port: u16,
    check_every: std::time::Duration,
) -> Option<(std::thread::JoinHandle<()>, Arc<IngestState>)> {
    let sock = match darkmux_flow::live::bind_ingest(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "darkmux serve: live channel off: could not bind its socket ({e}). Viewers \
                 fall back to 2 s heartbeats. (#2928)"
            );
            return None;
        }
    };
    let id = match std::fs::symlink_metadata(&path) {
        Ok(m) => FileId::of(&m),
        Err(e) => {
            eprintln!("darkmux serve: live channel off: could not read its socket ({e}). (#2928)");
            return None;
        }
    };
    let state = Arc::new(IngestState {
        path,
        port,
        id,
        bound: AtomicBool::new(true),
    });
    let _ = sock.set_read_timeout(Some(check_every));
    let st = Arc::clone(&state);
    let handle = std::thread::Builder::new()
        .name("darkmux-live-ingest".into())
        .spawn(move || {
            let mut buf = vec![0u8; darkmux_flow::live::MAX_LIVE_DATAGRAM + 1];
            loop {
                match sock.recv(&mut buf) {
                    Ok(n) => {
                        accept(&buf[..n]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                        // A second daemon on the same port and home replaces it: report rather than fight over the path.
                        if !st.still_ours() {
                            st.bound.store(false, Ordering::Relaxed);
                            eprintln!(
                                "darkmux serve: live channel lost: another process replaced this \
                                 daemon's socket (port {}); this daemon receives no live samples. \
                                 `darkmux doctor` names the socket in use. (#2928)",
                                st.port
                            );
                            return;
                        }
                    }
                    Err(e) => {
                        st.bound.store(false, Ordering::Relaxed);
                        eprintln!("darkmux serve: live channel stopped: {e}. Viewers fall back to 2 s heartbeats. (#2928)");
                        return;
                    }
                }
            }
        })
        .ok()?;
    Some((handle, state))
}

/// Tail-from-now, like the flow tail: nothing is replayed.
pub(crate) fn live_events(
    redaction: Option<std::sync::Arc<crate::redaction::Redaction>>,
) -> futures::stream::BoxStream<'static, Result<Event, std::convert::Infallible>> {
    let rx = hub().subscribe();
    Box::pin(futures::stream::unfold((rx, redaction), |(mut rx, redaction)| async move {
        loop {
            match rx.recv().await {
                Ok(s) => {
                    let Some(data) = crate::redaction::Redaction::for_reader_off_worker(redaction.clone(), s.to_string()).await else { continue };
                    return Some((Ok(Event::default().event("live").data(data)), (rx, redaction)));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #2928.
    #[test]
    fn a_reused_inode_with_a_new_change_time_is_not_ours() {
        let a = FileId {
            dev: 1,
            ino: 42,
            ctime: 100,
            ctime_nsec: 5,
        };
        assert_eq!(a, a);
        assert_ne!(a, FileId { ctime_nsec: 6, ..a });
        assert_ne!(a, FileId { ctime: 101, ..a });
        assert_ne!(a, FileId { dev: 2, ..a });
        // A chmod changes the inode's change time, as a socket replaced in place does.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x");
        std::fs::write(&f, b"").unwrap();
        let before = FileId::of(&std::fs::symlink_metadata(&f).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let after = FileId::of(&std::fs::symlink_metadata(&f).unwrap());
        assert_eq!(before.ino, after.ino);
        assert_ne!(
            before, after,
            "same inode, new change time: a different identity"
        );
        // Every field is read from the file, none defaulted.
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(&f).unwrap();
        assert_eq!(
            FileId::of(&m),
            FileId { dev: m.dev(), ino: m.ino(), ctime: m.ctime(), ctime_nsec: m.ctime_nsec() }
        );
    }
}
