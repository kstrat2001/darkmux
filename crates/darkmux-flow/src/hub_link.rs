//! The link from this process to the fleet hub's flow stream: outage, recovery, backfill: #3023.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkPolicy {
    /// Why a CLI gives up on the hub: #3023.
    OneShot,
    LongLived,
}

impl SinkPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            SinkPolicy::OneShot => "one_shot",
            SinkPolicy::LongLived => "long_lived",
        }
    }
}

/// Whether this process can currently publish to the hub's flow stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HubLink {
    /// Configured, and no write has been attempted yet.
    Unverified,
    /// The last write reached the hub.
    Connected,
    /// Writes have been failing since the record stamped `since` (RFC 3339 UTC).
    /// `reason` is the root cause of the most recent failure.
    Unreachable { since: String, reason: String },
    /// (#3035) A value a newer darkmux wrote that this build does not know.
    /// Never written by this build; read, never treated as any known value.
    #[serde(other)]
    Unknown,
}

/// Why a doubling backoff: each probe costs a connect timeout on the writing thread (#3023).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProbeBackoff {
    pub min: Duration,
    pub max: Duration,
}

impl Default for ProbeBackoff {
    fn default() -> Self {
        Self { min: Duration::from_secs(2), max: Duration::from_secs(60) }
    }
}

pub(crate) struct LinkState {
    link: HubLink,
    interval: Duration,
    next_probe: Option<Instant>,
}

impl LinkState {
    pub(crate) fn new() -> Self {
        Self { link: HubLink::Unverified, interval: Duration::ZERO, next_probe: None }
    }

    pub(crate) fn link(&self) -> HubLink {
        self.link.clone()
    }

    pub(crate) fn outage_since(&self) -> Option<&str> {
        match &self.link {
            HubLink::Unreachable { since, .. } => Some(since),
            HubLink::Unverified | HubLink::Connected | HubLink::Unknown => None,
        }
    }

    pub(crate) fn record_failure(&mut self, record_ts: &str, reason: String) {
        let since = self.outage_since().map(str::to_string).unwrap_or_else(|| record_ts.to_string());
        self.link = HubLink::Unreachable { since, reason };
    }

    pub(crate) fn record_success(&mut self) {
        self.link = HubLink::Connected;
        self.interval = Duration::ZERO;
        self.next_probe = None;
    }

    pub(crate) fn schedule_probe(&mut self, now: Instant, bounds: ProbeBackoff) {
        self.interval = if self.interval.is_zero() {
            bounds.min
        } else {
            (self.interval * 2).min(bounds.max)
        };
        self.next_probe = Some(now + self.interval);
    }

    pub(crate) fn probe_due(&self, now: Instant) -> bool {
        self.next_probe.is_none_or(|t| now >= t)
    }
}

/// Why the window follows the outage start: #3073.
pub(crate) struct Backfill<'a> {
    pub dir: &'a Path,
    pub now_secs: i64,
    pub since: &'a str,
    pub own_uid: Option<&'a str>,
    pub skip_identity: &'a str,
    pub cap: Option<usize>,
}

impl Backfill<'_> {
    pub(crate) fn lines(&self) -> Vec<String> {
        let mut kept: Vec<(String, String)> = Vec::new();
        for path in self.day_files() {
            crate::reader::for_each_utf8_line(&path, |l| {
                if let Some(pair) = self.keep(l) {
                    kept.push(pair);
                }
                std::ops::ControlFlow::Continue(())
            });
        }
        kept.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(cap) = self.cap {
            let drop = kept.len().saturating_sub(cap);
            kept.drain(..drop);
        }
        kept.into_iter().map(|(_, line)| line).collect()
    }

    pub(crate) fn day_files(&self) -> Vec<PathBuf> {
        let first = self.since.get(..10).unwrap_or_default();
        let last = crate::day_utc_at(self.now_secs);
        let Ok(entries) = std::fs::read_dir(self.dir) else { return Vec::new() };
        let mut days: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let day = name.strip_suffix(".jsonl")?.to_string();
                (day.as_str() >= first && day <= last).then(|| (day, e.path()))
            })
            .collect();
        days.sort();
        days.into_iter().map(|(_, path)| path).collect()
    }

    fn keep(&self, line: &str) -> Option<(String, String)> {
        let v = crate::reader::parse_value(line)?;
        let ts = v.get("ts")?.as_str()?;
        let uid = v.get("machine_uid").and_then(|u| u.as_str());
        let ours = uid.is_none() || uid == self.own_uid;
        // Work records only, by the live write's rule: #2101, #3210, #3074.
        let publishable = crate::hub_route::hub_stream_of_value(&v) == Some(crate::HubStream::Work);
        let wanted = ts >= self.since
            && ours
            && publishable
            && crate::flow_record_identity(&v) != self.skip_identity;
        wanted.then(|| (ts.to_string(), v.to_string()))
    }
}

/// Why a state file that outlives the process, and why `seq` never resets: #3895.
#[derive(Debug, Clone)]
pub(crate) struct OutageWatermark {
    path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    since: Option<String>,
    seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Marked {
    pub since: String,
    pub seq: u64,
}

impl OutageWatermark {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn lock_path(&self) -> PathBuf {
        let mut name = self.path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".lock");
        self.path.with_file_name(name)
    }

    pub(crate) fn signature(&self) -> Option<(std::time::SystemTime, u64)> {
        let meta = std::fs::metadata(&self.path).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    fn load_stored(&self) -> Option<Stored> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub(crate) fn load(&self) -> Option<Marked> {
        let stored = self.load_stored()?;
        Some(Marked { since: stored.since?, seq: stored.seq })
    }

    fn store(&self, stored: &Stored) -> Result<()> {
        let mut tmp_name = self.path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        tmp_name.push(format!(".tmp-{}", std::process::id()));
        let tmp = self.path.with_file_name(tmp_name);
        // Synced before the rename: a power cut must never leave an empty file that reads as no outage.
        let write = || -> std::io::Result<()> {
            use std::io::Write as _;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&serde_json::to_vec(stored)?)?;
            file.sync_all()
        };
        write().with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("replacing {}", self.path.display()))
    }

    pub(crate) fn record(&self, ts: &str) -> Result<()> {
        darkmux_types::flock::with_locked_file(&self.lock_path(), |_| {
            let old = self.load_stored();
            // Why never below the clock: #3895.
            let seq = old.as_ref().map_or(0, |o| o.seq + 1).max(now_nanos());
            let since = match old.and_then(|o| o.since) {
                Some(prev) => prev.min(ts.to_string()),
                None => ts.to_string(),
            };
            self.store(&Stored { since: Some(since), seq })
        })
    }

    pub(crate) fn clear_if(&self, seq: u64) -> Result<()> {
        darkmux_types::flock::with_locked_file(&self.lock_path(), |_| match self.load_stored() {
            Some(s) if s.seq == seq && s.since.is_some() => self.store(&Stored { since: None, seq }),
            _ => Ok(()),
        })
    }
}

fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) fn default_watermark_path() -> PathBuf {
    darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser)
        .root
        .join("state")
        .join("hub-outage.json")
}

/// Test builds never default onto the operator's real darkmux root.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn default_watermark_path() -> PathBuf {
    let resolved = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser);
    let real_user_root = dirs::home_dir().map(|h| h.join(".darkmux"));
    if real_user_root.as_ref() == Some(&resolved.root) {
        return darkmux_types::paths::test_isolated_dir("state").join("hub-outage.json");
    }
    resolved.root.join("state").join("hub-outage.json")
}

pub(crate) fn spawn_tick_thread(
    sink: std::sync::Arc<dyn crate::FlowSink>,
    interval: Duration,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("darkmux-hub-catch-up".to_string())
        .spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                sink.tick();
                std::thread::sleep(interval);
            }
        })
        .expect("spawning the hub catch-up thread")
}
