//! (#3559) No host sandbox can hold a listener to the loopback, so darkmux watches the sandbox's TCP listeners and
//! stops it on one beyond the loopback. It catches mistakes, not evasion; known gaps: #3559.

use darkmux_platform::{Platform, PortListener};
use darkmux_sandbox::{BackendKind, SandboxHandle};
use std::sync::mpsc;
use std::time::Duration;

/// (#3559) Also the most a listener beyond the loopback is reachable before the stop begins; a look costs about
/// 0.05% of one core per running sandbox.
pub const CHECK_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, PartialEq, Eq)]
pub enum Look {
    Clear,
    Exposed(String),
    Unread(String),
}

/// `way_back` comes from the run's one read of the setting: a look runs every second, and reads nothing.
pub fn look(platform: &dyn Platform, kind: BackendKind, what: &str, leader: u32, way_back: &str) -> Look {
    match platform.tcp_listeners_held_by(leader) {
        Some(held) => exposure_reason(kind, what, &held).map_or(Look::Clear, Look::Exposed),
        None => Look::Unread(format!(
            "darkmux cannot read what it listens on, and {what} in {} must be watched: its sandbox cannot hold a \
             listener to the loopback (#3559). {}",
            darkmux_sandbox::placed_in(kind),
            way_back,
        )),
    }
}

pub fn exposure_reason(kind: BackendKind, what: &str, held: &[(u16, PortListener)]) -> Option<String> {
    let mut named: Vec<(String, Vec<u32>)> = Vec::new();
    for (port, l) in held.iter().filter(|(_, l)| !l.on_loopback()) {
        let at = l.named_at(*port);
        match named.iter_mut().find(|(n, _)| *n == at) {
            Some((_, pids)) => pids.extend(l.pid),
            None => named.push((at, l.pid.into_iter().collect())),
        }
    }
    if named.is_empty() {
        return None;
    }
    let listed: Vec<String> = named
        .into_iter()
        .map(|(at, pids)| match pids.as_slice() {
            [] => at,
            [one] => format!("{at} (pid {one})"),
            many => format!("{at} (pids {})", many.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")),
        })
        .collect();
    Some(format!(
        "the program listened on {}, beyond this machine's loopback: a server in {what} must listen on 127.0.0.1 \
         (or localhost). {} in {} runs on this machine, whose sandbox cannot hold a listener to the loopback \
         (#3559), so darkmux stops one that listens past it",
        listed.join(", "),
        capitalized(what),
        darkmux_sandbox::placed_in(kind),
    ))
}

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// Dropping it ends the thread at once and joins it.
pub struct ListenerWatch {
    wake: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ListenerWatch {
    /// Calls `stop` at most once, on a listener beyond the loopback or two looks in a row that cannot read.
    pub fn start(every: Duration, mut look: impl FnMut() -> Look + Send + 'static, stop: impl FnOnce(String) + Send + 'static) -> Self {
        let (wake, asleep) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let mut missed = false;
            loop {
                match look() {
                    Look::Clear => missed = false,
                    Look::Exposed(why) => return stop(why),
                    Look::Unread(why) if missed => return stop(why),
                    Look::Unread(_) => missed = true,
                }
                // A send or a hang-up (the watch dropped) ends it; only the interval passing looks again.
                if asleep.recv_timeout(every) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });
        ListenerWatch { wake: Some(wake), thread: Some(thread) }
    }
}

impl Drop for ListenerWatch {
    fn drop(&mut self) {
        drop(self.wake.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// (#3559) `leader` is the process its backend's command started; `None` for a container: nothing to watch.
pub fn watch(
    handle: &SandboxHandle,
    leader: u32,
    what: &'static str,
    way_back: String,
    stop: impl FnOnce(String) + Send + 'static,
) -> Option<ListenerWatch> {
    let kind = handle.backend;
    kind.on_host().then(|| ListenerWatch::start(CHECK_EVERY, move || look(darkmux_platform::current(), kind, what, leader, &way_back), stop))
}

#[cfg(test)]
#[path = "sandbox_listeners_tests.rs"]
mod tests;
